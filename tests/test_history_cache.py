import json
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import wire


def make_client(directory: Path) -> wire.Wire:
    client = wire.Wire.__new__(wire.Wire)
    client.received_ids = {}
    client.history_lock = threading.Lock()
    client.history_key = wire.Fernet.generate_key()
    client.name = "alice"
    client.require_login = lambda: None
    return client


class HistoryCacheTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        patcher = mock.patch.object(wire, "HISTORY_DIR", self.dir)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(self.tmp.cleanup)
        self.client = make_client(self.dir)

    def on_disk(self, client=None):
        client = client or self.client
        raw = client.history_path("bob").read_bytes()
        return json.loads(wire.Fernet(client.history_key).decrypt(raw))

    def test_file_matches_old_format_and_keeps_500(self):
        for i in range(520):
            self.client.record_history("bob", "bob", f"line {i} é")
        records = self.on_disk()
        self.assertEqual(len(records), 500)
        self.assertEqual(records[0]["text"], "line 20 é")
        self.assertEqual(records[-1]["text"], "line 519 é")
        plaintext = wire.Fernet(self.client.history_key).decrypt(self.client.history_path("bob").read_bytes())
        self.assertEqual(plaintext, json.dumps(records, separators=(",", ":")).encode("utf-8"))
        self.assertEqual(self.client.read_history("bob"), records)

    def test_external_change_is_picked_up(self):
        self.client.record_history("bob", "bob", "first")
        other = make_client(self.dir)
        other.history_key = self.client.history_key
        time.sleep(0.01)
        other.record_history("bob", "alice", "from another process")
        self.client.record_history("bob", "bob", "third")
        self.assertEqual([r["text"] for r in self.on_disk()], ["first", "from another process", "third"])

    def test_save_history_edit_then_record(self):
        self.client.record_history("bob", "bob", "hi")
        records = self.client.read_history("bob")
        records[0]["text"] = "edited"
        self.client.save_history("bob", records)
        self.client.record_history("bob", "bob", "again")
        self.assertEqual([r["text"] for r in self.on_disk()], ["edited", "again"])

    def test_mutating_read_result_does_not_touch_cache(self):
        self.client.record_history("bob", "bob", "hi")
        self.client.read_history("bob")[0]["text"] = "not saved"
        self.client.record_history("bob", "bob", "two")
        self.assertEqual([r["text"] for r in self.on_disk()], ["hi", "two"])

    def test_new_key_does_not_reuse_plaintext(self):
        self.client.record_history("bob", "bob", "secret")
        self.client.history_key = wire.Fernet.generate_key()
        self.assertEqual(self.client.read_history("bob"), [])

    def test_changed_record_reuses_parts_and_is_byte_identical(self):
        for i in range(50):
            self.client.record_history("bob", "alice", f"m{i} \u00e9")
        records = self.client.read_history("bob")
        target = records[10]
        target["delivered"] = True
        target["reactions"] = ["bob:\U0001f44d"]
        with mock.patch.object(wire.json, "dumps", wraps=wire.json.dumps) as dumps:
            self.client.save_history("bob", records, target)
        self.assertLessEqual(dumps.call_count, 2)  # one record (+ id probe), not 50
        plaintext = wire.Fernet(self.client.history_key).decrypt(self.client.history_path("bob").read_bytes())
        self.assertEqual(plaintext, json.dumps(records, separators=(",", ":")).encode("utf-8"))
        self.client.record_history("bob", "bob", "after")
        self.assertEqual(self.on_disk()[10]["reactions"], ["bob:\U0001f44d"])
        self.assertEqual(self.on_disk()[-1]["text"], "after")

    def test_changed_falls_back_when_cache_does_not_match(self):
        for i in range(5):
            self.client.record_history("bob", "alice", f"m{i}")
        records = self.client.read_history("bob")
        # another process appended in between: lengths differ -> full encode
        other = make_client(self.dir)
        other.history_key = self.client.history_key
        time.sleep(0.01)
        other.record_history("bob", "bob", "x")
        records[1]["text"] = "edited"
        self.client.save_history("bob", records, records[1])
        self.assertEqual(self.on_disk(), records)
        # a changed dict that is not in records -> full encode
        stray = dict(records[2], text="stray")
        self.client.save_history("bob", records, stray)
        self.assertEqual(self.on_disk(), records)


if __name__ == "__main__":
    unittest.main()


class FakePeer:
    name = "bob"


class RecordUpdateTests(HistoryCacheTests):
    def control(self, **c):
        with mock.patch.object(wire, "say"), mock.patch.object(wire, "redraw_prompt"):
            self.client.apply_message_control(FakePeer(), c)

    def test_receipt_and_edit_update_one_record_byte_identical(self):
        mine = self.client.record_history("bob", "alice", "mine")
        theirs = self.client.record_history("bob", "bob", "theirs")
        self.control(kind="message_read", id=mine)
        self.control(kind="message_edit", id=theirs, text="new")
        self.control(kind="message_react", id=mine, reaction="+1")
        records = self.on_disk()
        self.assertEqual(records[0]["read"], True)
        self.assertEqual(records[0]["delivered"], True)
        self.assertEqual(records[0]["reactions"], ["bob:+1"])
        self.assertEqual((records[1]["text"], records[1]["edited"]), ("new", True))
        plaintext = wire.Fernet(self.client.history_key).decrypt(self.client.history_path("bob").read_bytes())
        self.assertEqual(plaintext, json.dumps(records, separators=(",", ":")).encode("utf-8"))

    def test_duplicate_or_late_receipt_does_not_rewrite(self):
        mine = self.client.record_history("bob", "alice", "mine")
        self.control(kind="message_read", id=mine)
        with mock.patch.object(wire, "replace_private_bytes") as write:
            self.control(kind="message_read", id=mine)
            self.control(kind="message_delivered", id=mine)
            self.control(kind="message_read", id="0" * 32)
            write.assert_not_called()

    def test_cold_cache_and_forbidden_edit(self):
        theirs = self.client.record_history("bob", "bob", "theirs")
        self.client._history_plain.clear()
        self.control(kind="message_delivered", id=theirs)  # not ours: ignored
        self.control(kind="message_delete", id=theirs)
        self.assertEqual(self.on_disk()[0]["deleted"], True)
        self.assertNotIn("delivered", self.on_disk()[0])


class SingleReadReceiptTests(unittest.TestCase):
    setUp = HistoryCacheTests.setUp
    on_disk = HistoryCacheTests.on_disk

    def test_incoming_message_sends_one_read_receipt(self):
        peer = FakePeer()
        peer.aead = wire.AESGCM(wire.AESGCM.generate_key(bit_length=256))
        sent = []
        peer.send_control = sent.append
        nonce = wire.os.urandom(12)
        data = peer.aead.encrypt(nonce, "hi".encode("utf-8"), b"wire-v1-message")
        packet = {"type": "msg", "id": "a" * 32, "nonce": wire.b64(nonce), "data": wire.b64(data)}
        self.client.notifications_allowed = lambda: False
        with mock.patch.object(wire, "say"), mock.patch.object(wire, "redraw_prompt"):
            self.client.handle_authenticated_message(peer, packet)
        self.assertEqual(sent, [{"kind": "message_read", "id": "a" * 32}])

    def test_read_alone_marks_delivered_with_one_write(self):
        mine = self.client.record_history("bob", "alice", "mine")
        with mock.patch.object(wire, "replace_private_bytes", wraps=wire.replace_private_bytes) as write:
            with mock.patch.object(wire, "say"), mock.patch.object(wire, "redraw_prompt"):
                self.client.apply_message_control(FakePeer(), {"kind": "message_read", "id": mine})
            self.assertEqual(write.call_count, 1)
        record = self.on_disk()[0]
        self.assertEqual((record["delivered"], record["read"]), (True, True))


class ImportsCheckoutTests(unittest.TestCase):
    def test_wire_comes_from_this_checkout(self):
        checkout = Path(__file__).resolve().parent.parent
        self.assertEqual(Path(wire.__file__).resolve().parent, checkout)
