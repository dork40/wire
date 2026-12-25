"""End-to-end peer-to-peer tests: two in-process Wire clients, one local directory.

The directory is instrumented: every packet it receives is recorded, and the
tests assert that only presence/rendezvous/signaling traffic reached it — no
chat text, no attachment bytes, nothing that looks like a payload.
"""
import base64
import hashlib
import importlib.util
import os
import socket
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from aiortc import RTCConfiguration
from cryptography.fernet import Fernet
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ed25519, x25519

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import wire

SIGNALING_TYPES = {"hello", "prove", "open", "accept", "p2p_signal", "sync_fetch", "preferences",
                   "identity_backup", "sync_put_settings"}


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait_until(predicate, timeout=60.0, message="condition"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {message}")


class TwoClients(unittest.TestCase):
    """The directory and two clients with an open room; tests are in the subclasses."""

    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        root = Path(cls.temp.name)
        cls.port = free_port()
        env = {"WIRE_STATE": str(root / "server"), "WIRE_HOST": "127.0.0.1", "WIRE_PORT": str(cls.port)}
        with patch.dict(os.environ, env):
            spec = importlib.util.spec_from_file_location("wire_server_p2p", Path(__file__).parents[1] / "wire-server.py")
            cls.server = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(cls.server)
        cls.server.prepare_state() if hasattr(cls.server, "prepare_state") else None
        cls.received: list[dict] = []
        original_receive = cls.server.receive

        def recording_receive(sock):
            packet = original_receive(sock)
            cls.received.append(packet)
            return packet

        cls.server.receive = recording_receive
        cls.server.print = lambda *args, **kwargs: None
        def serve():
            with patch.object(sys, "argv", ["wire-server.py"]):
                cls.server.main()
        threading.Thread(target=serve, daemon=True).start()
        cls.lines: list[str] = []
        data = root / "client"
        cls.patches = [patch.object(wire, name, value) for name, value in {
            "DATA": data, "USERS": data / "users.json", "SERVER_CONFIG": data / "server.json",
            "HISTORY_DIR": data / "history", "CONTACTS_DIR": data / "contacts",
            "SETTINGS_FILE": data / "settings.json", "DIRECTORY_KEYS_FILE": data / "directory-keys.json",
            "DOWNLOADS_DIR": root / "downloads", "TRANSFER_TEMP_DIR": data / "transfer-temp",
            "DIAGNOSTIC_LOG": data / "diag.log",
            "say": cls.lines.append, "redraw_prompt": lambda: None, "toast": lambda text: None,
            "restart_blank_prompt_after_background_output": lambda *a, **k: None,
            "ice_configuration": lambda: RTCConfiguration(iceServers=[]),
            # A client that loses this directory looks for it here again, never on the public server.
            "load_directory_config": lambda: {"mode": "private", "host": "127.0.0.1", "port": cls.port},
        }.items()]
        for item in cls.patches:
            item.start()
        data.mkdir(parents=True)
        deadline = time.monotonic() + 10
        while True:
            try:
                connection, _ = wire.open_directory_socket("127.0.0.1", cls.port, 1)
                connection.close()
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.05)
        cls.alice, cls.bob = cls.make_app("alice"), cls.make_app("bob")
        cls.alice.connect_server("127.0.0.1", cls.port)
        cls.bob.connect_server("127.0.0.1", cls.port)
        cls.open_room()

    @classmethod
    def make_app(cls, name):
        app = wire.Wire()
        private, sign = x25519.X25519PrivateKey.generate(), ed25519.Ed25519PrivateKey.generate()
        app.name, app.private, app.sign_private = name, private, sign
        app.public = private.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
        app.sign_public = sign.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
        app.account_secret = os.urandom(32)
        app.history_key = base64.urlsafe_b64encode(app.account_secret)
        Fernet(app.history_key)
        return app

    @classmethod
    def open_room(cls):
        cls.bob.requests.clear()
        cls.alice.ask_room("bob", {"type": "open", "to": "bob"})
        wait_until(lambda: "alice" in cls.bob.requests, message="room request")
        cls.bob.ask_room("alice", {"type": "accept", "from": "alice"})
        try:
            wait_until(lambda: "bob" in cls.alice.peers and "alice" in cls.bob.peers, message="peer-to-peer room")
        except AssertionError:
            raise AssertionError("no room; client output:\n" + "\n".join(map(str, cls.lines[-30:])))

    @classmethod
    def tearDownClass(cls):
        cls.alice.close()
        cls.bob.close()
        for item in cls.patches:
            item.stop()
        cls.temp.cleanup()


class P2PEndToEndTests(TwoClients):
    def offer_file(self, size, tamper=None):
        source = Path(self.temp.name) / f"payload-{size}.bin"
        source.write_bytes(os.urandom(size))
        peer = self.alice.peers["bob"]
        if tamper:
            original = peer.send_file_frame
            peer.send_file_frame = lambda frame: original(tamper(frame))
        self.alice.send_file(peer, str(source))
        wait_until(lambda: self.bob.pending_files, message="file offer")
        code = next(iter(self.bob.pending_files))
        return source, code

    def test_1_chat_arrives_peer_to_peer(self):
        self.assertIsInstance(self.alice.peers["bob"].sock, wire.wire_p2p.DataChannelSocket)
        self.assertTrue(self.alice.peers["bob"].forward_secret)
        self.alice.send_message(self.alice.peers["bob"], "hello bob, secret-chat-marker")
        wait_until(lambda: any("secret-chat-marker" in line for line in self.lines), message="chat")
        self.assertTrue(any(r.get("text") == "hello bob, secret-chat-marker" for r in self.bob.read_history("alice")))

    def test_2_multi_megabyte_file_arrives_intact(self):
        source, code = self.offer_file(6 * 1024 * 1024 + 321)
        self.bob.answer_file_offer(code, True)
        wait_until(lambda: any("file received and verified" in line and source.name in line for line in self.lines),
                   timeout=120, message="file")
        received = wire.DOWNLOADS_DIR / "Files" / source.name
        self.assertEqual(hashlib.sha256(received.read_bytes()).digest(), hashlib.sha256(source.read_bytes()).digest())
        wait_until(lambda: any(f"file sent and verified: {source.name}" in line for line in self.lines), message="receipt")

    def test_3_tampered_chunk_is_rejected(self):
        def tamper(frame):
            if frame.get("kind") == "chunk" and frame.get("offset", 0) >= 256 * 1024:
                data = bytearray(base64.b64decode(frame["data"]))
                data[0] ^= 1
                frame = dict(frame, data=base64.b64encode(bytes(data)).decode("ascii"))
            return frame
        # JSON chunk path (peers without "file-bin"); test_8 covers binary.
        self.alice.peers["bob"].caps = frozenset({"voice-dc"})
        source, code = self.offer_file(1024 * 1024 + 7, tamper)
        try:
            self.bob.answer_file_offer(code, True)
            wait_until(lambda: any("file chunk failed verification" in line for line in self.lines), message="tamper")
            self.assertFalse((wire.DOWNLOADS_DIR / "Files" / source.name).exists())
        finally:
            self.alice.peers["bob"].__dict__.pop("send_file_frame", None)
            self.alice.peers["bob"].caps = frozenset(wire.PEER_CAPS)
            self.alice.outgoing_files.clear()

    def test_4_interrupted_file_resumes(self):
        source, code = self.offer_file(12 * 1024 * 1024 + 5)
        self.bob.answer_file_offer(code, True)
        wait_until(lambda: any(s.get("written", 0) > 2 * 1024 * 1024 for s in self.bob.incoming_files.values()),
                   message="partial download")
        self.bob.peers["alice"].sock.close()
        wait_until(lambda: code in self.bob.paused_files, message="paused download")
        wait_until(lambda: "bob" not in self.alice.peers, message="sender noticed")
        partial = self.bob.paused_files[code]["temp"].stat().st_size
        self.assertGreater(partial, 0)
        self.assertLess(partial, source.stat().st_size)
        self.open_room()
        self.bob.resume_file(code[:6])
        wait_until(lambda: any("file received and verified" in line and source.name in line for line in self.lines),
                   timeout=120, message="resumed file")
        received = wire.DOWNLOADS_DIR / "Files" / source.name
        self.assertEqual(received.read_bytes(), source.read_bytes())

    def test_5_voice_rides_the_unreliable_channel(self):
        alice_peer = self.alice.peers["bob"]
        bob_peer = self.bob.peers["alice"]
        self.assertIn("voice-dc", alice_peer.caps)
        wait_until(lambda: alice_peer.sock.voice_open and bob_peer.sock.voice_open, message="voice channel")
        channel = alice_peer.sock.voice
        self.assertFalse(channel.ordered)
        self.assertEqual(channel.maxRetransmits, 0)
        got = []
        original = self.bob.handle_authenticated_message
        self.bob.handle_authenticated_message = lambda peer, packet: got.append(packet) if packet.get("type") == "audio" else original(peer, packet)
        try:
            stream_before = alice_peer.sock.channel.bufferedAmount, alice_peer.sock.bytes_sent
            for _ in range(20):
                alice_peer.send_audio(b"opus" * 20)
            wait_until(lambda: len(got) >= 18, message="voice datagrams")  # loopback: all arrive
            dgram_bytes = alice_peer.sock.bytes_sent - stream_before[1]
            self.assertGreater(dgram_bytes, 0)
            # Replays on the datagram path are still refused.
            count = len(got)
            raw = wire.json.dumps(got[0]).encode()
            self.bob.handle_datagram(bob_peer, raw)
            self.assertEqual(len(got), count)
            # Non-audio packets are ignored on the voice channel.
            self.bob.handle_datagram(bob_peer, b'{"type":"msg","nonce":"x","data":"y"}')
            self.bob.handle_datagram(bob_peer, b"not json")
            self.assertEqual(len(got), count)
            # A peer without the capability gets audio on the reliable stream.
            alice_peer.caps = frozenset()
            sent = []
            original_send = alice_peer._send_packet
            alice_peer._send_packet = lambda packet: sent.append(packet)
            alice_peer.send_audio(b"opus")
            self.assertEqual(sent[0]["type"], "audio")
        finally:
            alice_peer.caps = frozenset(wire.PEER_CAPS)
            alice_peer.__dict__.pop("_send_packet", None)
            self.bob.__dict__.pop("handle_authenticated_message", None)

    def test_6_file_chunks_use_binary_frames(self):
        peer = self.alice.peers["bob"]
        self.assertTrue(peer.binary_files)
        frames = []
        original = wire.send_binary_frame
        def counting(sock, body):
            frames.append(len(body))
            original(sock, body)
        with patch.object(wire, "send_binary_frame", counting):
            source, code = self.offer_file(3 * 1024 * 1024 + 11)
            self.bob.answer_file_offer(code, True)
            wait_until(lambda: any("file received and verified" in line and source.name in line for line in self.lines),
                       timeout=120, message="binary file")
        self.assertEqual((wire.DOWNLOADS_DIR / "Files" / source.name).read_bytes(), source.read_bytes())
        self.assertTrue(frames)
        # Ciphertext + small header only: no base64 expansion.
        self.assertLess(sum(frames), source.stat().st_size * 1.01 + 400 * len(frames))

    def test_7_tampered_binary_chunk_is_dropped_and_old_peers_get_json(self):
        peer = self.alice.peers["bob"]
        bob_peer = self.bob.peers["alice"]
        nonce = os.urandom(12)
        sealed = bytearray(bob_peer.aead.encrypt(nonce, b"\0\2{}x", wire.FILE_BIN_AD))
        sealed[-1] ^= 1
        self.bob.handle_message(bob_peer, {"type": "file_bin", "nonce": wire.b64(nonce), "blob": bytes(sealed)})
        # Authenticated garbage (header length past the end) is dropped too.
        nonce = os.urandom(12)
        self.bob.handle_message(bob_peer, {"type": "file_bin", "nonce": wire.b64(nonce),
                                           "blob": bob_peer.aead.encrypt(nonce, b"\xff", wire.FILE_BIN_AD)})
        self.assertIn("alice", self.bob.peers)
        peer.caps = frozenset({"voice-dc"})
        sent = []
        peer.send_file_frame = sent.append
        try:
            peer.send_file_chunk("f" * 32, 0, b"abc")
            self.assertEqual(sent[0]["data"], wire.b64(b"abc"))
        finally:
            peer.caps = frozenset(wire.PEER_CAPS)
            peer.__dict__.pop("send_file_frame", None)

    def test_8_tampered_binary_chunk_fails_verification(self):
        peer = self.alice.peers["bob"]
        original = peer.send_file_chunk
        def tamper(file_id, offset, chunk):
            if offset >= 256 * 1024:
                # Bad data under the sender's own (honest) digest of the original.
                digest = wire.hashlib.sha256(chunk).hexdigest()
                chunk = bytes([chunk[0] ^ 1]) + chunk[1:]
                header = wire.json.dumps({"kind": "chunk", "id": file_id, "offset": offset, "sha256": digest}).encode()
                nonce = os.urandom(12)
                body = nonce + peer.aead.encrypt(nonce, wire.struct.pack("!H", len(header)) + header + chunk, wire.FILE_BIN_AD)
                with peer.send_lock:
                    wire.send_binary_frame(peer.sock, body)
                return
            original(file_id, offset, chunk)
        peer.send_file_chunk = tamper
        try:
            source, code = self.offer_file(1024 * 1024 + 9)
            self.bob.answer_file_offer(code, True)
            wait_until(lambda: sum("file chunk failed verification" in line for line in self.lines) >= 2, message="binary tamper")
            self.assertFalse((wire.DOWNLOADS_DIR / "Files" / source.name).exists())
        finally:
            peer.__dict__.pop("send_file_chunk", None)
            self.alice.outgoing_files.clear()

    def test_9_directory_never_saw_a_payload(self):
        types = {packet.get("type") for packet in self.received}
        self.assertTrue(types <= SIGNALING_TYPES, types - SIGNALING_TYPES)
        signal_bytes = sum(len(str(packet)) for packet in self.received)
        self.assertLess(signal_bytes, 256 * 1024)
        blob = "".join(str(packet) for packet in self.received)
        self.assertNotIn("secret-chat-marker", blob)
        self.assertNotIn("payload-", blob)  # not even the file names
        for packet in self.received:
            if packet.get("type") == "p2p_signal":
                self.assertEqual(set(packet) - {"type", "to", "id", "kind", "sdp"}, set())


if __name__ == "__main__":
    unittest.main()
