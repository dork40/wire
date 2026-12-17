"""Receiving binary file chunks: one cached append handle per download."""
import hashlib
import json
import os
import struct
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import wire


def seal_chunk(peer, file_id, offset, chunk):
    header = json.dumps({"kind": "chunk", "id": file_id, "offset": offset,
                         "sha256": hashlib.sha256(chunk).hexdigest()}).encode()
    nonce = os.urandom(12)
    blob = peer.aead.encrypt(nonce, struct.pack("!H", len(header)) + header + chunk, wire.FILE_BIN_AD)
    return {"nonce": wire.b64(nonce), "blob": blob}


class FileReceiveTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(dir=os.environ.get("TMPDIR")))
        self.peer = wire.Peer(name="bob", sock=None, key=os.urandom(32), public_key=b"p")
        self.peer.send_control = mock.Mock()
        self.app = object.__new__(wire.Wire)
        self.app.incoming_files, self.app.paused_files = {}, {}
        self.app.transfer_status = mock.Mock()
        self.app.closing = mock.Mock(is_set=lambda: True)
        for name in ("say", "toast", "restart_blank_prompt_after_background_output"):
            patcher = mock.patch.object(wire, name)
            patcher.start()
            self.addCleanup(patcher.stop)

    def start(self, data, file_id="a" * 32):
        offer = {"name": "f.bin", "size": len(data), "sha256": hashlib.sha256(data).hexdigest()}
        self.app.incoming_files[file_id] = {
            "peer": self.peer, "offer": offer, "path": self.tmp / "f.bin", "temp": self.tmp / ".f.part",
            "written": 0, "hasher": hashlib.sha256(), "started": 0.0, "last_status": 0.0, "p2p": True}
        self.app.handle_file_relay(self.peer, {}, {"kind": "start", "id": file_id, "offset": 0, **offer})
        return file_id

    def test_chunks_reuse_one_handle_and_file_verifies(self):
        data = os.urandom(3 * wire.P2P_FILE_CHUNK_BYTES + 7)
        file_id = self.start(data)
        real_open, opens = Path.open, []

        def counting_open(path, *args, **kwargs):
            opens.append(path)
            return real_open(path, *args, **kwargs)

        with mock.patch.object(Path, "open", counting_open):
            for offset in range(0, len(data), wire.P2P_FILE_CHUNK_BYTES):
                chunk = data[offset:offset + wire.P2P_FILE_CHUNK_BYTES]
                self.app.handle_file_bin(self.peer, seal_chunk(self.peer, file_id, offset, chunk))
        self.assertEqual(len(opens), 1)
        handle = self.app.incoming_files[file_id]["handle"]
        self.app.handle_file_relay(self.peer, {}, {"kind": "end", "id": file_id, "size": len(data)})
        self.assertTrue(handle.closed)
        self.assertEqual((self.tmp / "f.bin").read_bytes(), data)
        self.assertNotIn(file_id, self.app.incoming_files)

    def test_bad_chunk_closes_handle_and_discards_partial(self):
        data = os.urandom(2 * wire.P2P_FILE_CHUNK_BYTES)
        file_id = self.start(data)
        self.app.handle_file_bin(self.peer, seal_chunk(self.peer, file_id, 0, data[:wire.P2P_FILE_CHUNK_BYTES]))
        state = self.app.incoming_files[file_id]
        handle = state["handle"]
        bad = seal_chunk(self.peer, file_id, 999, data[wire.P2P_FILE_CHUNK_BYTES:])
        self.app.handle_file_bin(self.peer, bad)
        self.assertTrue(handle.closed)
        self.assertFalse(state["temp"].exists())

    def test_pause_closes_handle_and_keeps_partial(self):
        data = os.urandom(2 * wire.P2P_FILE_CHUNK_BYTES)
        file_id = self.start(data)
        self.app.handle_file_bin(self.peer, seal_chunk(self.peer, file_id, 0, data[:wire.P2P_FILE_CHUNK_BYTES]))
        handle = self.app.incoming_files[file_id]["handle"]
        self.app.pause_peer_files(self.peer)
        self.assertTrue(handle.closed)
        self.assertEqual((self.tmp / ".f.part").read_bytes(), data[:wire.P2P_FILE_CHUNK_BYTES])
        self.assertIn(file_id, self.app.paused_files)


if __name__ == "__main__":
    unittest.main()
