"""What Wire 1.x gets when it updates to Wire 2, once that is there for Windows."""
import base64
import hashlib
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from cryptography.hazmat.primitives.asymmetric import ed25519

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
import wire_moved  # noqa: E402


class MovedTests(unittest.TestCase):
    def setUp(self):
        key = ed25519.Ed25519PrivateKey.generate()
        self.key = base64.b64encode(key.public_key().public_bytes_raw()).decode()
        self.program = b"#!/bin/sh\necho wire 2.0.0\n"
        self.sums = f"wire 2.0.0\n{hashlib.sha256(self.program).hexdigest()}  {wire_moved.PROGRAM}\n".encode()
        self.signature = base64.b64encode(key.sign(b"wire-files-v1\0" + self.sums))

    def test_only_signed_files_of_the_right_version_are_taken(self):
        wire_moved.check(self.sums, self.signature, "2.0.0", self.program, self.key)
        for sums, version, program, key in (
                (self.sums, "2.0.1", self.program, self.key), (self.sums, "2.0.0", b"another", self.key),
                (self.sums.replace(b"2.0.0", b"2.0.1"), "2.0.1", self.program, self.key),
                (self.sums, "2.0.0", self.program, wire_moved.RELEASE_KEY)):
            with self.assertRaises(ValueError):
                wire_moved.check(sums, self.signature, version, program, key)

    @unittest.skipIf(os.name == "nt", "the installer for Windows has tests of its own")
    def test_the_whole_way(self):
        with tempfile.TemporaryDirectory() as home:
            packed = Path(home, "site")
            (packed / "wire_installers").mkdir(parents=True)
            (packed / "wire_installers/install-wire.sh").write_bytes((ROOT / "install-wire.sh").read_bytes())
            answers = {"release-manifest-2.json": b'{"version": "2.0.0"}', "SHA256SUMS": self.sums,
                       "SHA256SUMS.sig": self.signature, wire_moved.PROGRAM: self.program}
            get = lambda address, _: answers[address.split("?")[0].split("/")[-1]]
            real = subprocess.call
            quiet = lambda command: real(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            with mock.patch.object(wire_moved, "get", get), mock.patch.object(wire_moved, "__file__", str(packed / "x.py")), \
                    mock.patch.object(wire_moved, "check", lambda *parts: None), mock.patch("builtins.print"), \
                    mock.patch.object(subprocess, "call", quiet), \
                    mock.patch.dict(os.environ, {"HOME": home, "WIRE_RELEASE_KEY": self.key}):
                self.assertEqual(wire_moved.main(), 0)
            self.assertEqual(Path(home, ".local/bin/wire").read_bytes(), self.program)


if __name__ == "__main__":
    unittest.main()
