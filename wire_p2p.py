"""Peer-to-peer transport for Wire: WebRTC data channels between two people.

The directory server only carries the signaling for these connections: one SDP
offer and one SDP answer (aiortc gathers every ICE candidate before it creates
them, so there is no separate candidate trickle). Chat, attachments and
control frames then travel over an SCTP data channel inside DTLS, directly
between the two computers. STUN finds public UDP mappings; a TURN server is
used only when ICE cannot find a direct path, and even then it relays DTLS
records it cannot decrypt.

Wire's own end-to-end encryption (the signed v3 handshake and AES-GCM frames)
runs unchanged *on top* of the channel: :class:`DataChannelSocket` behaves like
a connected stream socket, so the existing length-prefixed frame code is used
as-is.
"""
from __future__ import annotations

import asyncio
import concurrent.futures
import re
import socket
import threading
import uuid
from typing import Callable, Optional

from aiortc import RTCPeerConnection, RTCSessionDescription

# SCTP messages above 64 KiB are not portable between WebRTC stacks; 16 KiB is
# the size every implementation interoperates with.
PIECE_BYTES = 16 * 1024
# Backpressure: stop queueing once this much is waiting in the SCTP send
# buffer, resume when it drains below the low-water mark.
HIGH_WATER_BYTES = 1024 * 1024
LOW_WATER_BYTES = 256 * 1024
CONNECT_TIMEOUT = 30.0
MAX_SDP_BYTES = 64 * 1024
SIGNAL_KINDS = ("offer", "answer", "ring")
# Voice rides a second, unreliable + unordered channel so a lost packet is
# just a lost 20 ms frame (Opus FEC/PLC covers it) instead of stalling every
# frame behind it.  Only opened when the peer's hello advertises VOICE_CAP;
# older answerers bind the first channel they see, so it is opened only after
# the main channel is up and the handshake has confirmed support.
VOICE_LABEL = "wire-voice"
VOICE_CAP = "voice-dc"
MAX_DATAGRAM_BYTES = 8 * 1024
VOICE_QUEUE_LIMIT = 64 * 1024
_SESSION_ID = re.compile(r"[0-9a-f]{32}")


# aiortc acknowledges every received SCTP packet; at ~1.2 KB per packet the
# SACK round trip (build, DTLS-encrypt, send, parse) is about a third of the
# CPU of a file transfer.  RFC 9260 section 6.2 allows one SACK per two
# packets (with a 200 ms cap); gaps and duplicates still SACK immediately.
SACK_EVERY = 2
SACK_DELAY = 0.02
_ORIGINAL_SEND_SACK = None


def _delay_sacks() -> None:
    from aiortc.rtcsctptransport import RTCSctpTransport
    if getattr(RTCSctpTransport, "_wire_delayed_sack", False):
        return
    global _ORIGINAL_SEND_SACK
    _ORIGINAL_SEND_SACK = RTCSctpTransport._send_sack

    def send_sack(self):
        return _ORIGINAL_SEND_SACK(self)

    async def flush(self) -> None:
        self._wire_sack_timer = None
        if self._sack_needed:
            self._wire_sack_count = 0
            try:
                await send_sack(self)
            except ConnectionError:
                pass  # association closed while the delayed SACK waited

    async def delayed_send_sack(self) -> None:
        if not getattr(self, "_wire_in_data", False) or self._sack_misordered or self._sack_duplicates:
            self._wire_sack_count = 0
            await send_sack(self)
            return
        self._wire_sack_count = getattr(self, "_wire_sack_count", 0) + 1
        if self._wire_sack_count >= SACK_EVERY:
            self._wire_sack_count = 0
            await send_sack(self)
        elif getattr(self, "_wire_sack_timer", None) is None:
            self._wire_sack_timer = self._loop.call_later(
                SACK_DELAY, lambda: asyncio.ensure_future(flush(self)))

    handle_data = RTCSctpTransport._handle_data

    async def counted_handle_data(self, data: bytes) -> None:
        self._wire_in_data = True
        try:
            await handle_data(self, data)
        finally:
            self._wire_in_data = False

    RTCSctpTransport._send_sack = delayed_send_sack
    RTCSctpTransport._handle_data = counted_handle_data
    RTCSctpTransport._wire_delayed_sack = True


_delay_sacks()


# aiortc drains OpenSSL's memory BIO with bio_read(1500) until it raises
# WantRead: one Python exception (plus pyOpenSSL's error-queue walk) after
# every SCTP packet sent AND every one received, since the receive path
# flushes too.  Reading the BIO through the same cffi binding returns <= 0
# when empty instead of raising.  Records and datagram packing are unchanged;
# falls back to aiortc's code if pyOpenSSL's internals ever move.
def _fast_dtls_flush() -> None:
    try:
        from aiortc import rtcdtlstransport as dt
        from OpenSSL._util import ffi, lib
        read = lib.BIO_read
    except Exception:
        return
    cls = dt.RTCDtlsTransport
    if getattr(cls, "_wire_fast_flush", False):
        return
    original = cls._write_ssl
    size = 65536
    buf = ffi.new("char[]", size)
    view = ffi.buffer
    pack = dt.pack_dtls_records

    async def write_ssl(self) -> None:
        bio = getattr(self._ssl, "_from_ssl", None)
        if bio is None:
            return await original(self)
        n = read(bio, buf, size)
        if n <= 0:
            return
        data = view(buf, n)[:]
        while n == size:
            n = read(bio, buf, size)
            if n > 0:
                data += view(buf, n)[:]
        for datagram in pack(data):
            await self.transport._send(datagram)
            self._RTCDtlsTransport__tx_bytes += len(datagram)
            self._RTCDtlsTransport__tx_packets += 1

    cls._write_ssl = write_ssl
    cls._wire_fast_flush = True


_fast_dtls_flush()


def valid_signal(packet: object) -> bool:
    """Shape check shared by the client and the directory."""
    if not isinstance(packet, dict) or packet.get("kind") not in SIGNAL_KINDS:
        return False
    if not isinstance(packet.get("id"), str) or not _SESSION_ID.fullmatch(packet["id"]):
        return False
    if packet["kind"] == "ring":
        return packet.get("sdp") in (None, "")
    sdp = packet.get("sdp")
    return isinstance(sdp, str) and sdp.startswith("v=0") and len(sdp.encode("utf-8")) <= MAX_SDP_BYTES


class _Runtime:
    """One asyncio loop thread shared by every peer connection."""

    def __init__(self) -> None:
        self.loop = asyncio.new_event_loop()
        self.thread = threading.Thread(target=self.loop.run_forever, name="wire-p2p", daemon=True)
        self.thread.start()

    def submit(self, coroutine) -> concurrent.futures.Future:
        return asyncio.run_coroutine_threadsafe(coroutine, self.loop)


_RUNTIME: Optional[_Runtime] = None
_RUNTIME_LOCK = threading.Lock()


def runtime() -> _Runtime:
    global _RUNTIME
    with _RUNTIME_LOCK:
        if _RUNTIME is None:
            _RUNTIME = _Runtime()
        return _RUNTIME


class DataChannelSocket:
    """A reliable, ordered data channel presented as a blocking stream socket.

    Only the calls Wire's frame code uses are provided: sendall, recv,
    settimeout, close and shutdown. sendall blocks while the channel's
    bufferedAmount is above the high-water mark, which is what keeps a large
    upload from queueing the whole file in memory.
    """

    def __init__(self, pc: RTCPeerConnection, channel, loop: asyncio.AbstractEventLoop) -> None:
        self.pc, self.channel, self.loop = pc, channel, loop
        self._buffer = bytearray()
        self._condition = threading.Condition()
        self._closed = False
        self._timeout: Optional[float] = None
        self._send_lock = threading.Lock()
        self._low = asyncio.Event()  # created on the loop thread (see _bind callers)
        self.bytes_sent = 0
        self.bytes_received = 0
        self.offerer = False
        self.voice = None
        self.on_datagram: Optional[Callable[[bytes], None]] = None
        channel.bufferedAmountLowThreshold = LOW_WATER_BYTES
        channel.on("message", self._on_message)
        channel.on("close", self._on_close)
        channel.on("bufferedamountlow", self._low.set)

        @pc.on("connectionstatechange")
        def _state() -> None:
            if pc.connectionState in ("failed", "closed"):
                self._on_close()

    # -- loop-thread callbacks -------------------------------------------
    def _on_message(self, data) -> None:
        if isinstance(data, str):
            data = data.encode("utf-8")
        with self._condition:
            self._buffer.extend(data)
            self.bytes_received += len(data)
            self._condition.notify_all()

    def _on_close(self) -> None:
        with self._condition:
            self._closed = True
            self._condition.notify_all()
        self._low.set()

    def bind_voice(self, channel) -> None:
        """Attach the unreliable voice channel (loop thread)."""
        def _message(data) -> None:
            if isinstance(data, str):
                data = data.encode("utf-8")
            handler = self.on_datagram
            if handler and len(data) <= MAX_DATAGRAM_BYTES:
                try:
                    handler(data)
                except Exception:
                    pass  # one bad voice datagram must not hurt the loop
        channel.on("message", _message)
        self.voice = channel

    # -- unreliable voice ----------------------------------------------------
    def open_voice(self) -> None:
        """Offerer side: open the unordered, no-retransmit voice channel."""
        if not self.offerer or self.voice is not None or self._closed:
            return

        def _open() -> None:
            if self.voice is None and not self._closed:
                self.bind_voice(self.pc.createDataChannel(VOICE_LABEL, ordered=False, maxRetransmits=0))
        self.loop.call_soon_threadsafe(_open)

    @property
    def voice_open(self) -> bool:
        return self.voice is not None and self.voice.readyState == "open" and not self._closed

    def send_datagram(self, data: bytes) -> bool:
        """Queue one voice message; False means use the reliable stream."""
        if not self.voice_open or len(data) > MAX_DATAGRAM_BYTES:
            return False
        channel = self.voice

        def _send() -> None:
            # Real-time audio: drop instead of queueing behind a full buffer.
            if channel.readyState == "open" and channel.bufferedAmount < VOICE_QUEUE_LIMIT:
                try:
                    channel.send(data)
                except Exception:
                    pass
        self.loop.call_soon_threadsafe(_send)
        self.bytes_sent += len(data)
        return True

    # -- socket API ---------------------------------------------------------
    def settimeout(self, value: Optional[float]) -> None:
        self._timeout = value

    def recv(self, size: int) -> bytes:
        with self._condition:
            if not self._condition.wait_for(lambda: self._buffer or self._closed, timeout=self._timeout):
                raise socket.timeout("timed out")
            if not self._buffer:
                return b""
            data = bytes(self._buffer[:size])
            del self._buffer[:size]
            return data

    async def _send(self, data: bytes) -> None:
        view = memoryview(data)
        for start in range(0, len(view), PIECE_BYTES):
            if self._closed or self.channel.readyState != "open":
                raise ConnectionError("peer disconnected")
            self.channel.send(bytes(view[start:start + PIECE_BYTES]))
            while self.channel.bufferedAmount > HIGH_WATER_BYTES and not self._closed:
                self._low.clear()
                if self.channel.bufferedAmount <= HIGH_WATER_BYTES:
                    break
                try:
                    await asyncio.wait_for(self._low.wait(), 1.0)
                except asyncio.TimeoutError:
                    pass

    def sendall(self, data: bytes) -> None:
        with self._send_lock:
            if self._closed:
                raise ConnectionError("peer disconnected")
            future = asyncio.run_coroutine_threadsafe(self._send(bytes(data)), self.loop)
            try:
                future.result()
            except (ConnectionError, OSError):
                raise
            except Exception as exc:  # aiortc raises InvalidStateError on a closing channel
                raise ConnectionError("peer disconnected") from exc
            self.bytes_sent += len(data)

    def close(self) -> None:
        with self._condition:
            already = self._closed
            self._closed = True
            self._condition.notify_all()
        if not already or self.pc.connectionState != "closed":
            try:
                asyncio.run_coroutine_threadsafe(self.pc.close(), self.loop)
            except RuntimeError:
                pass

    def shutdown(self, _how: int = 2) -> None:
        self.close()

    @property
    def closed(self) -> bool:
        return self._closed

    @property
    def relayed(self) -> bool:
        """True when ICE selected a TURN relay candidate on either side."""
        try:
            connection = self.pc.sctp.transport.transport._connection
            pairs = list(getattr(connection, "_nominated", {}).values())
        except AttributeError:
            return False
        return any(getattr(pair.local_candidate, "type", "") == "relay"
                   or getattr(pair.remote_candidate, "type", "") == "relay" for pair in pairs)


class P2PConnector:
    """Create authenticated-later data channels using directory signaling.

    send_signal(packet) must deliver {"type": "p2p_signal", "to", "id", "kind",
    "sdp"} through the directory. allow(name) decides whether an offer from that
    person is answered at all. on_incoming(name, sock) is called on a worker
    thread for each channel the other side opened.

    To avoid two offers crossing, only the alphabetically lower username
    offers; the other side sends a "ring" asking to be called.
    """

    def __init__(self, me: str, send_signal: Callable[[dict], None], allow: Callable[[str], bool],
                 on_incoming: Callable[[str, DataChannelSocket], None],
                 ice_configuration: Callable[[], object]) -> None:
        self.me = me
        self.send_signal = send_signal
        self.allow = allow
        self.on_incoming = on_incoming
        self.ice_configuration = ice_configuration
        self.runtime = runtime()
        self.lock = threading.Lock()
        self.answers: dict[str, tuple[str, asyncio.Future]] = {}
        self.connecting: dict[str, concurrent.futures.Future] = {}
        self.closed = False

    def offers_to(self, other: str) -> bool:
        return self.me.lower() < other.lower()

    async def _signal(self, packet: dict) -> None:
        await asyncio.get_running_loop().run_in_executor(None, self.send_signal, packet)

    def ring(self, other: str) -> None:
        """Ask the lower-named side to call us."""
        self.send_signal({"type": "p2p_signal", "to": other, "id": uuid.uuid4().hex, "kind": "ring", "sdp": ""})

    def connect(self, other: str, timeout: float = CONNECT_TIMEOUT, again: bool = False) -> DataChannelSocket:
        """Call them. `again` replaces a call that has not been answered yet."""
        key = other.lower()
        with self.lock:
            running = self.connecting.get(key)
            if running and not (again and (running.cancel() or running.exception())):
                raise ConnectionError("a connection to that person is already starting")
            call = self.connecting[key] = self.runtime.submit(self._offer(other, timeout))
        try:
            return call.result(timeout + 10)
        except concurrent.futures.CancelledError as exc:
            raise ConnectionError("replaced by a newer connection") from exc
        except concurrent.futures.TimeoutError as exc:
            raise ConnectionError("peer-to-peer connection timed out") from exc
        finally:
            with self.lock:
                if self.connecting.get(key) is call:
                    del self.connecting[key]

    async def _offer(self, other: str, timeout: float) -> DataChannelSocket:
        loop = asyncio.get_running_loop()
        session = uuid.uuid4().hex
        pc = RTCPeerConnection(self.ice_configuration())
        channel = pc.createDataChannel("wire", ordered=True)
        sock = DataChannelSocket(pc, channel, loop)
        sock.offerer = True
        opened = asyncio.Event()
        channel.on("open", opened.set)
        answer_future = loop.create_future()
        with self.lock:
            self.answers[session] = (other.lower(), answer_future)
        try:
            await pc.setLocalDescription(await pc.createOffer())
            await self._signal({"type": "p2p_signal", "to": other, "id": session, "kind": "offer",
                                "sdp": pc.localDescription.sdp})
            answer = await asyncio.wait_for(answer_future, timeout)
            await pc.setRemoteDescription(RTCSessionDescription(sdp=answer, type="answer"))
            await asyncio.wait_for(opened.wait(), timeout)
            return sock
        except BaseException as exc:
            await pc.close()
            if isinstance(exc, asyncio.TimeoutError):
                raise ConnectionError("peer-to-peer connection timed out") from exc
            if isinstance(exc, (ConnectionError, OSError, asyncio.CancelledError)):
                raise
            raise ConnectionError(f"peer-to-peer connection failed: {exc}") from exc
        finally:
            with self.lock:
                self.answers.pop(session, None)

    def handle_signal(self, sender: str, packet: dict) -> None:
        """Called from the directory reader thread for each p2p_signal."""
        if self.closed or not isinstance(sender, str) or not valid_signal(packet):
            return
        kind, session = packet["kind"], packet["id"]
        if kind == "answer":
            with self.lock:
                waiting = self.answers.get(session)
            if waiting and waiting[0] == sender.lower():
                self.runtime.loop.call_soon_threadsafe(
                    lambda: waiting[1].done() or waiting[1].set_result(packet["sdp"]))
            return
        if not self.allow(sender):
            return
        if kind == "offer":
            self.runtime.submit(self._answer(sender, session, packet["sdp"]))
        elif kind == "ring" and self.offers_to(sender):
            threading.Thread(target=self._ring_answer, args=(sender,), daemon=True).start()

    def _ring_answer(self, sender: str) -> None:
        try:
            sock = self.connect(sender)
        except ConnectionError:
            return
        self.on_incoming(sender, sock)

    async def _answer(self, sender: str, session: str, sdp: str) -> None:
        loop = asyncio.get_running_loop()
        pc = RTCPeerConnection(self.ice_configuration())
        ready: asyncio.Future = loop.create_future()
        bound: list = []

        @pc.on("datachannel")
        def _channel(channel) -> None:
            if channel.label == VOICE_LABEL:
                if bound:
                    bound[0].bind_voice(channel)
                return
            if bound:
                return
            # Bind the receive buffer immediately: the caller's handshake
            # frame can arrive right behind the channel-open message.
            sock = DataChannelSocket(pc, channel, loop)
            bound.append(sock)
            if channel.readyState == "open":
                ready.done() or ready.set_result(sock)
            else:
                channel.on("open", lambda: ready.done() or ready.set_result(sock))

        try:
            await pc.setRemoteDescription(RTCSessionDescription(sdp=sdp, type="offer"))
            await pc.setLocalDescription(await pc.createAnswer())
            await self._signal({"type": "p2p_signal", "to": sender, "id": session, "kind": "answer",
                                "sdp": pc.localDescription.sdp})
            sock = await asyncio.wait_for(ready, CONNECT_TIMEOUT)
        except Exception:
            await pc.close()
            return
        threading.Thread(target=self.on_incoming, args=(sender, sock), daemon=True).start()

    def close(self) -> None:
        self.closed = True
