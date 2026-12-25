"""Wire voice engine: Opus (FEC/DTX), adaptive jitter buffer, PLC, VAD, mixing.

Everything here is transport-agnostic so it can be unit tested without sound
hardware.  ``wire.py`` owns calls/peers and hands encrypted transport to us via
plain callables.

Opus comes from the libopus that PyAV (already required through aiortc) ships
inside its wheel, so no new dependency is needed.  If no libopus can be found
the engine falls back to the legacy raw 48 kHz PCM format.
"""
from __future__ import annotations

import ctypes
import ctypes.util
import glob
import math
import os
import queue
import struct
import sys
import threading
import time
from collections import deque
from typing import Callable, Optional

class _LazyNumpy:
    """numpy (~19 MB RSS) is only needed once voice/screen share runs."""
    __slots__ = ()

    def __getattr__(self, name):
        import numpy
        globals()["np"] = numpy
        return getattr(numpy, name)


np = _LazyNumpy()

RATE = 48000
FRAME = 960            # 20 ms
FRAME_MS = 20
LEGACY_PCM_BYTES = FRAME * 2
MAGIC = b"\xa5W2"
HEADER = struct.Struct(">HIB")   # seq, timestamp (frame index), flags
FLAG_SPEECH = 1
FLAG_END = 2                     # last packet of a talk spurt (no loss after it)
MIN_BITRATE, MAX_BITRATE = 32000, 64000


# --------------------------------------------------------------------- opus
def _find_libopus() -> Optional[str]:
    try:
        import av  # noqa: F401
        base = os.path.dirname(os.path.dirname(av.__file__))
        pattern = "*opus*.dll" if os.name == "nt" else ("*opus*.dylib" if sys.platform == "darwin" else "*opus*.so*")
        for folder in (os.path.join(base, "av.libs"), os.path.join(base, "av", ".dylibs"), os.path.dirname(av.__file__)):
            hits = sorted(glob.glob(os.path.join(folder, pattern)))
            if hits:
                return hits[0]
    except Exception:
        pass
    return ctypes.util.find_library("opus")


_OPUS = None
_OPUS_LOCK = threading.Lock()


def libopus():
    """Load libopus once; returns None when unavailable."""
    global _OPUS
    with _OPUS_LOCK:
        if _OPUS is None:
            _OPUS = False
            path = _find_libopus()
            if path:
                try:
                    lib = ctypes.CDLL(path)
                    lib.opus_encoder_create.restype = ctypes.c_void_p
                    lib.opus_encoder_create.argtypes = [ctypes.c_int32, ctypes.c_int, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
                    lib.opus_encode.restype = ctypes.c_int32
                    lib.opus_encode.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_int32]
                    lib.opus_decoder_create.restype = ctypes.c_void_p
                    lib.opus_decoder_create.argtypes = [ctypes.c_int32, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
                    lib.opus_decode.restype = ctypes.c_int
                    lib.opus_decode.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int32, ctypes.c_void_p, ctypes.c_int, ctypes.c_int]
                    lib.opus_encoder_destroy.argtypes = [ctypes.c_void_p]
                    lib.opus_decoder_destroy.argtypes = [ctypes.c_void_p]
                    lib.opus_get_version_string.restype = ctypes.c_char_p
                    _OPUS = lib
                except Exception:
                    _OPUS = False
        return _OPUS or None


def opus_version() -> str:
    lib = libopus()
    return lib.opus_get_version_string().decode() if lib else "unavailable"


class OpusEncoder:
    VOIP, SET_BITRATE, SET_COMPLEXITY, SET_FEC, SET_LOSS, SET_DTX, SET_SIGNAL = 2048, 4002, 4010, 4012, 4014, 4016, 4024

    def __init__(self, bitrate: int = 48000, complexity: int = 5) -> None:
        self.lib = libopus()
        if not self.lib:
            raise RuntimeError("libopus not available")
        err = ctypes.c_int()
        self.state = self.lib.opus_encoder_create(RATE, 1, self.VOIP, ctypes.byref(err))
        if err.value != 0 or not self.state:
            raise RuntimeError(f"opus_encoder_create failed ({err.value})")
        # Complexity 5 keeps encode near 0.1 ms per frame so a game stays smooth.
        self._ctl(self.SET_COMPLEXITY, complexity)
        self._ctl(self.SET_SIGNAL, 3001)  # OPUS_SIGNAL_VOICE
        self._ctl(self.SET_FEC, 1)
        self._ctl(self.SET_DTX, 1)
        self.loss_percent = 0
        self.set_loss(5)
        self.bitrate = 0
        self.set_bitrate(bitrate)
        self.buffer = ctypes.create_string_buffer(1500)

    def _ctl(self, request: int, value: int) -> None:
        self.lib.opus_encoder_ctl(ctypes.c_void_p(self.state), ctypes.c_int(request), ctypes.c_int(int(value)))

    def set_bitrate(self, bitrate: int) -> None:
        bitrate = max(MIN_BITRATE, min(MAX_BITRATE, int(bitrate)))
        if bitrate != self.bitrate:
            self.bitrate = bitrate
            self._ctl(self.SET_BITRATE, bitrate)

    def set_loss(self, percent: int) -> None:
        # Opus only adds in-band FEC when it expects loss; keep a floor of 5 %.
        percent = max(5, min(30, int(percent)))
        if percent != self.loss_percent:
            self.loss_percent = percent
            self._ctl(self.SET_LOSS, percent)

    def encode(self, pcm: np.ndarray) -> bytes:
        pcm = np.ascontiguousarray(pcm, dtype=np.int16)
        size = self.lib.opus_encode(self.state, pcm.ctypes.data, FRAME, self.buffer, len(self.buffer))
        if size < 0:
            raise RuntimeError(f"opus_encode failed ({size})")
        return self.buffer.raw[:size]

    def __del__(self) -> None:
        if getattr(self, "state", None):
            self.lib.opus_encoder_destroy(self.state)
            self.state = None


class OpusDecoder:
    def __init__(self) -> None:
        self.lib = libopus()
        if not self.lib:
            raise RuntimeError("libopus not available")
        err = ctypes.c_int()
        self.state = self.lib.opus_decoder_create(RATE, 1, ctypes.byref(err))
        if err.value != 0 or not self.state:
            raise RuntimeError(f"opus_decoder_create failed ({err.value})")
        self.out = np.zeros(FRAME, dtype=np.int16)

    def _run(self, data: Optional[bytes], fec: int) -> np.ndarray:
        n = self.lib.opus_decode(self.state, data, len(data) if data else 0, self.out.ctypes.data, FRAME, fec)
        if n < 0:
            self.out[:] = 0
        return self.out.copy()

    def decode(self, data: bytes) -> np.ndarray:
        return self._run(data, 0)

    def decode_fec(self, next_packet: bytes) -> np.ndarray:
        """Recover the missing frame from the LBRR data in the following packet."""
        return self._run(next_packet, 1)

    def conceal(self) -> np.ndarray:
        """Opus packet-loss concealment (no data)."""
        return self._run(None, 0)

    def __del__(self) -> None:
        if getattr(self, "state", None):
            self.lib.opus_decoder_destroy(self.state)
            self.state = None


class PcmConcealer:
    """PLC for the legacy PCM path: repeat the last frame with a fade out."""
    def __init__(self) -> None:
        self.last = np.zeros(FRAME, dtype=np.int16)
        self.misses = 0

    def good(self, frame: np.ndarray) -> np.ndarray:
        self.last, self.misses = frame, 0
        return frame

    def conceal(self) -> np.ndarray:
        self.misses += 1
        start = max(0.0, 1.0 - 0.35 * (self.misses - 1))
        ramp = np.linspace(start, max(0.0, start - 0.35), FRAME)
        return (self.last.astype(np.float32) * ramp).astype(np.int16)


# ------------------------------------------------------------------- packets
def pack(seq: int, ts: int, flags: int, payload: bytes) -> bytes:
    return MAGIC + HEADER.pack(seq & 0xFFFF, ts & 0xFFFFFFFF, flags) + payload


def unpack(data: bytes) -> Optional[tuple[int, int, int, bytes]]:
    if len(data) != LEGACY_PCM_BYTES and data[:3] == MAGIC and len(data) >= 3 + HEADER.size:
        seq, ts, flags = HEADER.unpack_from(data, 3)
        return seq, ts, flags, data[3 + HEADER.size:]
    return None


# ---------------------------------------------------------------- jitter buf
class JitterBuffer:
    """Adaptive playout buffer indexed by 20 ms frame timestamp.

    Target depth follows the 95th percentile of recent arrival-delay spread so
    a clean LAN plays with one frame (20 ms) of buffering, while a jittery path
    grows the buffer instead of chopping audio.  Missing frames are recovered
    with Opus FEC from the next packet when available, otherwise concealed.
    """
    MAX_FRAMES = 12

    def __init__(self, min_frames: int = 1, max_frames: int = 10) -> None:
        self.min_frames, self.max_frames = min_frames, max_frames
        self.packets: dict[int, tuple[bytes, int]] = {}
        self.lock = threading.Lock()
        self.next_ts: Optional[int] = None
        self.playing = False
        self.misses = 0
        self.excess = 0
        self.waiting = 0
        self.in_dtx = False
        self.transits: deque[tuple[float, float]] = deque(maxlen=400)
        self.jitter = 0.0          # RFC 3550 interarrival jitter, ms
        self.last_transit: Optional[float] = None
        self.target = min_frames
        self.received = self.lost = self.late = self.recovered = self.concealed = self.dropped = self.underruns = 0
        self.highest_seq: Optional[int] = None
        self.ended = False
        self.speaking_until = 0.0

    def push(self, seq: int, ts: int, flags: int, payload: bytes, now: Optional[float] = None) -> None:
        now = time.monotonic() if now is None else now
        with self.lock:
            self.received += 1
            if self.highest_seq is not None:
                gap = (seq - self.highest_seq) & 0xFFFF
                if gap == 0:
                    self.received -= 1   # duplicate
                    return
                if 1 < gap < 0x8000:
                    self.lost += gap - 1
                elif gap >= 0x8000:
                    self.lost = max(0, self.lost - 1)   # reordered: was charged as lost
            if self.highest_seq is None or 0 < ((seq - self.highest_seq) & 0xFFFF) < 0x8000:
                self.highest_seq = seq
            transit = now * 1000.0 - ts * FRAME_MS
            if self.last_transit is not None:
                self.jitter += (abs(transit - self.last_transit) - self.jitter) / 16.0
            self.last_transit = transit
            # Judge jitter over the last few seconds only: sound-card clocks
            # drift against ours, so an old minimum would inflate the spread.
            self.transits.append((now, transit))
            while self.transits and now - self.transits[0][0] > 4.0:
                self.transits.popleft()
            if flags & FLAG_SPEECH:
                self.speaking_until = now + 0.3
            if flags & FLAG_END:
                self.ended = True
                if not payload:
                    return
            else:
                self.ended = False
            if not payload:
                return
            if self.playing and self.in_dtx and ts != self.next_ts:
                # First packet after a DTX pause: our clock ran on through the
                # silence and the sender's frame counter jumped, so start a
                # fresh talk spurt here instead of walking the gap with PLC.
                self.playing = False
                for old in [t for t in self.packets if t < ts]:
                    del self.packets[old]
            elif self.next_ts is not None and self.playing and ts < self.next_ts:
                self.late += 1
                return
            self.packets[ts] = (payload, flags)
            if len(self.packets) > self.MAX_FRAMES * 2:
                for old in sorted(self.packets)[: len(self.packets) - self.MAX_FRAMES]:
                    del self.packets[old]
                    self.dropped += 1
            self._update_target()

    def _update_target(self) -> None:
        if len(self.transits) < 5:
            return
        values = sorted(t for _, t in self.transits)
        spread = values[int(0.97 * (len(values) - 1))] - values[0]
        # Late packets are worse than 20 ms of extra delay: once the path is
        # visibly jittery, keep one spare frame on top of the 97th percentile.
        margin = 1 if spread > 15.0 else 0
        self.target = max(self.min_frames, min(self.max_frames, 1 + margin + math.ceil(max(0.0, spread - 4.0) / FRAME_MS)))

    def depth(self) -> int:
        with self.lock:
            return len(self.packets)

    def delay_ms(self) -> float:
        return self.target * FRAME_MS

    def pop(self) -> tuple[str, Optional[bytes]]:
        """Called every 20 ms. Returns (kind, payload) with kind in
        'audio', 'fec', 'plc', 'silence'."""
        with self.lock:
            if not self.playing:
                if not self.packets:
                    self.waiting = 0
                    return "silence", None
                first = min(self.packets)
                newest = max(self.packets)
                # Start once `target` frames are buffered OR the first packet
                # has waited that long (short spurts, e.g. one word, still play).
                self.waiting += 1
                if newest - first + self.waiting < self.target:
                    return "silence", None
                self.waiting = 0
                self.next_ts, self.playing, self.misses = first, True, 0
            # Too much backlog (clock drift, burst after a stall): drop one
            # frame per tick so latency shrinks back without a big jump.
            # Slow trim: if the buffer has stayed deeper than the target for
            # 0.5 s (after an underrun slip or a jitter spike), drop a frame.
            self.excess = self.excess + 1 if len(self.packets) > self.target else 0
            if len(self.packets) > self.target + 4 or self.excess >= 25:
                self.excess = 0
                oldest = min(self.packets)
                del self.packets[oldest]
                self.dropped += 1
                self.next_ts = max(self.next_ts, oldest + 1)
            ts = self.next_ts
            item = self.packets.pop(ts, None)
            if item:
                self.next_ts += 1
                self.misses = 0
                self.in_dtx = len(item[0]) <= 2
                return "audio", item[0]
            if not self.packets and self.ended:
                self.playing = False
                return "silence", None
            self.misses += 1
            if self.misses > 10 and not self.packets:
                # Long silence (DTX or a stall): re-buffer on the next packet.
                self.playing = False
                return "silence", None
            if not self.packets and self.in_dtx:
                # Sender is in Opus DTX (sends 1 packet / 400 ms): gaps are
                # expected; keep the clock running and let Opus make comfort noise.
                self.next_ts += 1
                return "plc", None
            if not self.packets:
                # Underrun: nothing newer has arrived, so the packet is late,
                # not (yet) lost. Conceal without advancing: the playout point
                # slips one frame later, growing the buffer (NetEQ "expand").
                self.concealed += 1
                self.underruns += 1
                return "plc", None
            self.next_ts += 1
            following = self.packets.get(ts + 1)
            if following:
                self.recovered += 1
                return "fec", following[0]
            self.concealed += 1
            return "plc", None

    def loss_percent(self) -> float:
        with self.lock:
            expected = self.received + self.lost
            return 100.0 * self.lost / expected if expected else 0.0


# ----------------------------------------------------------------------- vad
class Vad:
    """Speech detector: WebRTC APM's RNN speech probability when available,
    gated with an adaptive-noise-floor energy test and a 300 ms hangover."""
    def __init__(self, hangover_frames: int = 15, margin_db: float = 9.0) -> None:
        self.floor = -60.0
        self.hang = 0
        self.hangover_frames = hangover_frames
        self.margin_db = margin_db
        self.active = False

    @staticmethod
    def level_db(frame: np.ndarray) -> float:
        rms = float(np.sqrt(np.mean(np.square(frame.astype(np.float32))))) if len(frame) else 0.0
        return 20 * math.log10(max(rms, 1.0) / 32768.0)

    def update(self, frame: np.ndarray, probability: Optional[float] = None) -> bool:
        level = self.level_db(frame)
        # Noise floor: fall fast, rise slowly (follows steady background).
        self.floor = level if level < self.floor else self.floor + 0.05 * (level - self.floor) * (0.2 if self.active else 1.0)
        self.floor = max(self.floor, -90.0)
        energetic = level > self.floor + self.margin_db and level > -55.0
        speech = energetic and (probability is None or probability >= 0.4 or level > -30.0)
        if speech:
            self.hang = self.hangover_frames
        elif self.hang:
            self.hang -= 1
        self.active = speech or self.hang > 0
        return self.active


# --------------------------------------------------------------------- mixer
def mix(frames: list[np.ndarray], gains: Optional[list[float]] = None) -> np.ndarray:
    """Sum int16 frames with per-user gain and a soft limiter (no wrap/clip)."""
    if not frames:
        return np.zeros(FRAME, dtype=np.int16)
    gains = gains or [1.0] * len(frames)
    total = np.zeros(len(frames[0]), dtype=np.float32)
    for frame, gain in zip(frames, gains):
        if gain:
            total += frame.astype(np.float32) * gain
    peak = float(np.max(np.abs(total))) if len(total) else 0.0
    if peak > 24000.0:
        knee = 24000.0
        over = np.abs(total) > knee
        excess = np.abs(total[over]) - knee
        total[over] = np.sign(total[over]) * (knee + 8767.0 * np.tanh(excess / 8767.0))
    return np.clip(total, -32768, 32767).astype(np.int16)


# ----------------------------------------------------------------- utilities
def lower_thread_priority() -> None:
    """Make the calling (non-real-time) audio thread yield to the game."""
    try:
        if os.name == "nt":
            k32 = ctypes.windll.kernel32
            k32.SetThreadPriority(k32.GetCurrentThread(), -1)  # BELOW_NORMAL
        elif hasattr(os, "setpriority"):
            os.setpriority(os.PRIO_PROCESS, threading.get_native_id(), 10)
    except Exception:
        pass


def choose_bitrate(loss: float, jitter_ms: float, rtt_ms: float) -> int:
    if loss >= 8 or rtt_ms > 400:
        return 32000
    if loss >= 2 or jitter_ms > 30:
        return 40000
    if loss >= 0.5 or jitter_ms > 10:
        return 48000
    return 64000


class Remote:
    """Receive state for one call participant."""
    def __init__(self, name: str, opus: bool) -> None:
        self.name = name
        self.opus = opus and libopus() is not None
        self.jb = JitterBuffer()
        self.decoder = OpusDecoder() if self.opus else None
        self.pcm = PcmConcealer()
        self.volume = 1.0
        self.rtt_ms: Optional[float] = None
        self.remote_loss = 0.0
        self.remote_jitter = 0.0
        self.legacy_seq = 0
        self.legacy_ts: Optional[int] = None
        self.rx_bytes = deque(maxlen=100)
        self.level = 0.0

    def push(self, data: bytes, now: Optional[float] = None) -> None:
        now = time.monotonic() if now is None else now
        self.rx_bytes.append((now, len(data)))
        parsed = unpack(data)
        if parsed:
            self.jb.push(*parsed, now=now)
            return
        if len(data) == LEGACY_PCM_BYTES:  # old Wire client: raw PCM, no sequence numbers
            if self.legacy_ts is None:
                self.legacy_ts = 0
            self.legacy_ts += 1
            self.legacy_seq += 1
            self.jb.push(self.legacy_seq, self.legacy_ts, FLAG_SPEECH, b"P" + data, now=now)

    def render(self) -> np.ndarray:
        kind, payload = self.jb.pop()
        if kind == "silence":
            return np.zeros(FRAME, dtype=np.int16)
        if payload is not None and payload[:1] == b"P" and len(payload) == LEGACY_PCM_BYTES + 1:
            frame = np.frombuffer(payload[1:], dtype=np.int16)
            return self.pcm.good(frame) if kind == "audio" else self.pcm.conceal()
        if self.decoder is None:
            return self.pcm.conceal() if kind != "audio" else np.zeros(FRAME, dtype=np.int16)
        if kind == "audio":
            return self.decoder.decode(payload)
        if kind == "fec":
            return self.decoder.decode_fec(payload)
        return self.decoder.conceal()

    def rx_kbps(self, now: Optional[float] = None) -> float:
        return window_kbps(self.rx_bytes, time.monotonic() if now is None else now)


# --------------------------------------------------------------------- engine
RATE_WINDOW_SECONDS = 2.0


def window_kbps(samples, now: float, window: float = RATE_WINDOW_SECONDS) -> float:
    """kbit/s over the last `window` seconds.  Silence (mute, PTT released, DTX)
    must read as ~0 instead of repeating the last talk spurt's rate forever."""
    recent = [(t, n) for t, n in list(samples) if now - t <= window]
    if not recent:
        return 0.0
    span = max(now - recent[0][0], 0.02 * len(recent), 0.02)
    return sum(n for _, n in recent) * 8 / span / 1000


def resolve_device(sd, settings: dict, direction: str) -> Optional[int]:
    """Saved device -> current index.  Prefer the saved name: PortAudio numbers
    shift when JACK/PipeWire clients appear, so index 9 can become another device."""
    index = settings.get(f"voice_{direction}")
    name = settings.get(f"voice_{direction}_name") or ""
    if not name:
        return index
    key = "max_input_channels" if direction == "input" else "max_output_channels"
    try:
        devices = list(sd.query_devices())
    except Exception:
        return index
    if isinstance(index, int) and 0 <= index < len(devices) and devices[index]["name"] == name and devices[index][key]:
        return index
    for number, device in enumerate(devices):
        if device["name"] == name and device[key]:
            return number
    return None  # saved device is gone: use the system default


class VoiceEngine:
    """One microphone + one speaker shared by every call (mesh group voice).

    The PortAudio callbacks are the only real-time code: capture just queues a
    frame; playback pops/decodes/mixes 20 ms.  APM (AEC/NS/AGC), VAD, Opus
    encoding and network sends run on a below-normal-priority worker.
    """
    def __init__(self, settings: dict, processor_factory: Callable[[], object], sd=None,
                 notify: Callable[[str], None] = print, on_speaking: Optional[Callable[[], None]] = None) -> None:
        self.settings = settings
        self.sd = sd
        self.notify = notify
        self.on_speaking = on_speaking
        self.processor_factory = processor_factory
        self.processor = processor_factory()
        self.stream_delay_ms: Optional[int] = None  # measured when the devices open
        self.processor_lock = threading.Lock()
        self.remotes: dict[str, Remote] = {}
        self.senders: dict[str, Callable[[bytes], None]] = {}
        self.remotes_lock = threading.Lock()
        self.encoder = OpusEncoder() if libopus() else None
        self.vad = Vad()
        self.seq = 0
        self.ts = 0
        self.was_sending = False
        self.dtx_frames = 0
        self.talking = threading.Event()       # push-to-talk key held
        self.muted = False
        self.deafened = False
        self.local_speaking = False
        self.far_ring: deque[np.ndarray] = deque(maxlen=8)
        self.capture_queue: "queue.Queue[bytes]" = queue.Queue(maxsize=8)
        self.tx_bytes: deque[tuple[float, int]] = deque(maxlen=100)
        self.sent_frames = 0
        self.received_frames = 0
        self.input = self.output = None
        self.input_latency = self.output_latency = 0.0
        self.last_in_cb = self.last_out_cb = time.monotonic()
        self.stop = threading.Event()
        self.stream_lock = threading.Lock()
        self.errors: set[str] = set()
        self.worker = threading.Thread(target=self._work, name="wire-voice-dsp", daemon=True)
        self.worker.start()
        if sd is not None:
            try:
                self.open_streams()
            except Exception:
                self.close()  # the microphone may be open already
                raise
            self.watchdog = threading.Thread(target=self._watch, name="wire-voice-watch", daemon=True)
            self.watchdog.start()

    # -- participants
    def add(self, name: str, send: Callable[[bytes], None], opus: bool) -> None:
        with self.remotes_lock:
            self.remotes[name] = Remote(name, opus)
            self.remotes[name].volume = self.saved_volume(name)
            self.senders[name] = send

    def saved_volume(self, name: str) -> float:
        volume = (self.settings.get("voice_volumes") or {}).get(name)
        return 1.0 if volume is None else max(0.0, min(2.0, float(volume) / 100.0))

    def apply_volumes(self) -> None:
        with self.remotes_lock:
            for name, remote in self.remotes.items():
                remote.volume = self.saved_volume(name)

    def remove(self, name: str) -> None:
        with self.remotes_lock:
            self.remotes.pop(name, None)
            self.senders.pop(name, None)

    def receive(self, name: str, data: bytes) -> None:
        remote = self.remotes.get(name)
        if remote:
            remote.push(data)
            self.received_frames += 1

    # -- devices
    def default_device(self, direction: str) -> Optional[int]:
        """On Windows prefer WASAPI: the MME default delivers audio in ~100 ms
        bursts, which costs a 100+ ms jitter buffer on the far side."""
        if os.name != "nt":
            return None
        try:
            for api in self.sd.query_hostapis():
                if "WASAPI" in api["name"]:
                    index = api[f"default_{direction}_device"]
                    return index if index >= 0 else None
        except Exception:
            pass
        return None

    def open_streams(self) -> None:
        sd = self.sd
        with self.stream_lock:
            self._close_streams()
            for direction in ("input", "output"):
                device = resolve_device(sd, self.settings, direction)
                if device is None:
                    device = self.default_device(direction)
                kind = sd.RawInputStream if direction == "input" else sd.RawOutputStream
                callback = self._capture if direction == "input" else self._playback
                stream = None
                for candidate in ([device, None] if device is not None else [None]):
                    try:
                        stream = self._start_stream(kind, candidate, callback)
                        break
                    except Exception as exc:
                        if candidate is None:
                            raise
                        if self.settings.get(f"voice_{direction}") is not None:
                            self.notify(f"voice {direction} device {candidate} unavailable ({exc}); using the default device")
                setattr(self, direction, stream)
            self.input_latency = float(getattr(self.input, "latency", 0.0) or 0.0)
            self.output_latency = float(getattr(self.output, "latency", 0.0) or 0.0)
            self.last_in_cb = self.last_out_cb = time.monotonic()
            with self.processor_lock:
                self.stream_delay_ms = int((self.input_latency + self.output_latency) * 1000) + FRAME_MS
                self._set_delay(self.processor)

    def _set_delay(self, processor) -> None:
        if self.stream_delay_ms is not None:
            try:
                processor.stream_delay_ms = self.stream_delay_ms
            except Exception:
                pass

    def _start_stream(self, kind, device, callback):
        extra = None
        try:
            if device is not None and "WASAPI" in self.sd.query_hostapis(self.sd.query_devices(device)["hostapi"])["name"]:
                # Shared-mode WASAPI only runs at the mixer rate (often 44.1/96 kHz).
                extra = self.sd.WasapiSettings(auto_convert=True)
        except Exception:
            extra = None
        stream = kind(samplerate=RATE, channels=1, dtype="int16", blocksize=FRAME, latency="low",
                      device=device, callback=callback, extra_settings=extra)
        try:
            stream.start()
        except Exception:
            stream.close()
            raise
        return stream

    def _close_streams(self) -> None:
        for name in ("input", "output"):
            stream = getattr(self, name)
            setattr(self, name, None)
            if stream is not None:
                try:
                    stream.abort()
                    stream.close()
                except Exception:
                    pass

    def _watch(self) -> None:
        """Hot-plug: reopen when a device vanishes or its callback stalls."""
        lower_thread_priority()
        while not self.stop.wait(1.0):
            now = time.monotonic()
            stalled = now - self.last_in_cb > 2.0 or now - self.last_out_cb > 2.0
            dead = any(s is None or not getattr(s, "active", True) for s in (self.input, self.output))
            if not (stalled or dead):
                continue
            try:
                with self.stream_lock:
                    self._close_streams()
                    try:   # refresh PortAudio's device list (headset unplugged / plugged)
                        self.sd._terminate()
                        self.sd._initialize()
                    except Exception:
                        pass
                self.open_streams()
                self.notify("voice: audio device changed; reconnected microphone and speaker")
            except Exception as exc:
                if "reopen" not in self.errors:
                    self.errors.add("reopen")
                    self.notify(f"voice: waiting for an audio device ({exc})")

    # -- real-time callbacks
    def _capture(self, indata, frames, timing, status) -> None:
        self.last_in_cb = time.monotonic()
        try:
            self.capture_queue.put_nowait(bytes(indata))
        except queue.Full:
            try:
                self.capture_queue.get_nowait()
                self.capture_queue.put_nowait(bytes(indata))
            except Exception:
                pass

    def _playback(self, outdata, frames, timing, status) -> None:
        self.last_out_cb = time.monotonic()
        frame = self.render()
        if frames != FRAME:
            frame = np.resize(frame, frames)
        outdata[:] = frame.tobytes()

    def render(self) -> np.ndarray:
        with self.remotes_lock:
            remotes = list(self.remotes.values())
        frames, gains = [], []
        for remote in remotes:
            try:
                frame = remote.render()
            except Exception:
                frame = np.zeros(FRAME, dtype=np.int16)
            remote.level = Vad.level_db(frame)
            frames.append(frame)
            gains.append(0.0 if self.deafened else remote.volume)
        out = mix(frames, gains) if frames else np.zeros(FRAME, dtype=np.int16)
        self.far_ring.append(out)
        return out

    # -- DSP / send worker
    def _work(self) -> None:
        lower_thread_priority()
        while not self.stop.is_set():
            try:
                data = self.capture_queue.get(timeout=0.2)
            except queue.Empty:
                continue
            try:
                self.process_capture(np.frombuffer(data, dtype=np.int16))
            except Exception as exc:
                if "dsp" not in self.errors:
                    self.errors.add("dsp")
                    self.notify(f"voice microphone error: {exc}")

    def transmitting(self) -> bool:
        if self.muted:
            return False
        return self.settings.get("voice_mode") == "open" or self.talking.is_set()

    def process_capture(self, near: np.ndarray) -> Optional[bytes]:
        self.ts += 1
        far = self.far_ring[0] if self.far_ring else np.zeros(FRAME, dtype=np.int16)
        with self.processor_lock:
            processor = self.processor
            clean = np.asarray(processor.process(near, far), dtype=np.int16)
            try:
                probability = float(processor.speech_probability)
            except Exception:
                probability = None
        speech = self.vad.update(clean, probability)
        open_mode = self.settings.get("voice_mode") == "open"
        send = self.transmitting() and (speech or not open_mode)
        was = self.local_speaking
        self.local_speaking = send and speech
        if was != self.local_speaking and self.on_speaking:
            self.on_speaking()
        if not send:
            if self.was_sending and self.encoder:
                self.seq += 1
                self._send(pack(self.seq, self.ts, FLAG_END, b""), legacy=None)
            self.was_sending = False
            return None
        self.was_sending = True
        packet = None
        if self.encoder:
            payload = self.encoder.encode(clean)
            if len(payload) <= 2:
                # Opus DTX: comfort-noise update; Opus only needs one per 400 ms.
                self.dtx_frames += 1
                if self.dtx_frames % 20 != 1:
                    return None
            else:
                self.dtx_frames = 0
            self.seq += 1
            packet = pack(self.seq, self.ts, FLAG_SPEECH if speech else 0, payload)
        self._send(packet, legacy=clean.tobytes())
        self.sent_frames += 1
        return packet

    def _send(self, packet: Optional[bytes], legacy: Optional[bytes]) -> None:
        with self.remotes_lock:
            targets = [(self.senders[n], r.opus) for n, r in self.remotes.items() if n in self.senders]
        for send, opus in targets:
            data = packet if (opus and packet is not None) else legacy
            if data is None:
                continue
            try:
                send(data)
                self.tx_bytes.append((time.monotonic(), len(data)))
            except Exception:
                pass

    # -- adaptation & stats
    def adapt(self) -> None:
        if not self.encoder:
            return
        with self.remotes_lock:
            remotes = list(self.remotes.values())
        if not remotes:
            return
        loss = max(r.remote_loss for r in remotes)
        jitter = max(r.remote_jitter for r in remotes)
        rtt = max((r.rtt_ms or 0.0) for r in remotes)
        self.encoder.set_loss(math.ceil(loss) + 2)
        self.encoder.set_bitrate(choose_bitrate(loss, jitter, rtt))

    def tx_kbps(self) -> float:
        return window_kbps(self.tx_bytes, time.monotonic()) / max(1, len(self.remotes))

    def mouth_to_ear_ms(self, remote: Remote) -> float:
        """Estimate: capture block + Opus lookahead + one-way network + jitter
        buffer + device latencies (assumes the far side's devices match ours)."""
        one_way = (remote.rtt_ms or 0.0) / 2
        return (self.input_latency + self.output_latency) * 1000 + FRAME_MS + 6.5 + one_way + remote.jb.delay_ms() + FRAME_MS / 2

    def stats_lines(self) -> list[str]:
        lines = []
        codec = f"opus {RATE // 1000} kHz {self.encoder.bitrate // 1000} kbps FEC+DTX" if self.encoder else "pcm 48 kHz (no libopus)"
        state = "muted" if self.muted else ("talking" if self.local_speaking else "idle")
        lines.append(f"voice: {codec}, send {self.tx_kbps():.0f} kbps, {state}{', deafened' if self.deafened else ''}")
        for remote in list(self.remotes.values()):
            jb = remote.jb
            rtt = f"{remote.rtt_ms:.0f} ms" if remote.rtt_ms is not None else "?"
            lines.append(
                f"  {remote.name}: {'opus' if remote.opus else 'pcm'} recv {remote.rx_kbps():.0f} kbps, loss {jb.loss_percent():.1f}% "
                f"(fec {jb.recovered}, plc {jb.concealed}), jitter {jb.jitter:.1f} ms, rtt {rtt}, "
                f"buffer {jb.delay_ms():.0f} ms, latency ~{self.mouth_to_ear_ms(remote):.0f} ms, volume {remote.volume * 100:.0f}%")
        return lines

    def speaking_names(self) -> list[str]:
        now = time.monotonic()
        return [r.name for r in list(self.remotes.values()) if r.jb.speaking_until > now or (r.jb.playing and r.level > -50)]

    def apply_settings(self) -> None:
        processor = self.processor_factory()
        with self.processor_lock:
            self._set_delay(processor)
            self.processor = processor

    def close(self) -> None:
        self.stop.set()
        self.talking.clear()
        with self.stream_lock:
            self._close_streams()
        if threading.current_thread() is not self.worker:
            self.worker.join(timeout=0.5)
