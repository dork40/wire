"""A contacts, history or settings file Wire cannot read must never be overwritten."""
import json
import os
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

# Test the checkout, not a wire installed in site-packages.
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import wire

KEY_A, KEY_B, KEY_C = b"a" * 32, b"b" * 32, b"c" * 32
GARBAGE = b"\x00\x00 half a file from a full disk"


class UnreadableDataTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.said = []
        for name, value in (("DATA", self.root), ("HISTORY_DIR", self.root / "history"),
                            ("CONTACTS_DIR", self.root / "contacts"), ("USERS", self.root / "users.json"),
                            ("SETTINGS_FILE", self.root / "settings.json"),
                            ("DIRECTORY_KEYS_FILE", self.root / "directory-keys.json"),
                            ("say", lambda text="": self.said.append(str(text)))):
            patcher = mock.patch.object(wire, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.key = wire.Fernet.generate_key()
        self.app = self.client()

    def client(self):
        app = wire.Wire()
        app.name, app.history_key = "alice", self.key
        app.require_login = lambda: None
        self.addCleanup(app.closing.set)
        return app

    def output(self):
        return "\n".join(self.said)

    def copies(self, path):
        return [item.read_bytes() for item in path.parent.glob(path.name + ".unreadable-*")]

    def history_on_disk(self, peer="bob"):
        raw = self.app.history_path(peer).read_bytes()
        return [record["text"] for record in json.loads(wire.Fernet(self.key).decrypt(raw))]

    def damage(self, path, data=GARBAGE):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return data

    # -- contacts -----------------------------------------------------------
    def test_missing_contacts_are_normal(self):
        self.assertEqual(self.app.contacts(), {"friends": [], "blocked": [], "identities": {}})
        self.app.verify_peer_identity("bob", KEY_A, KEY_B)
        self.assertIn("bob", self.app.contacts()["identities"])
        self.assertNotIn("cannot read", self.output())

    def test_changed_key_is_not_trusted_after_contacts_are_damaged(self):
        self.app.verify_peer_identity("bob", KEY_A, KEY_B)
        path = self.app.contacts_path()
        damaged = self.damage(path, path.read_bytes()[:-20])
        for app in (self.app, self.client()):
            with self.assertRaisesRegex(ValueError, "contacts"):
                app.verify_peer_identity("bob", KEY_C, KEY_B)
        self.assertEqual(path.read_bytes(), damaged)
        self.assertEqual(self.copies(path), [damaged])
        self.assertIn("cannot read your contacts file", self.output())
        self.assertIn(str(path), self.output())

    def test_every_contacts_writer_leaves_a_damaged_file_alone(self):
        path = self.app.contacts_path()
        damaged = self.damage(path)
        for write in (lambda: self.app.edit_contact("blocked", "mallory", add=True),
                      lambda: self.app.edit_contact("blocked", "mallory", add=False),
                      lambda: self.app.save_contacts({"friends": [], "blocked": [], "identities": {}})):
            with self.assertRaises(ValueError):
                write()
            self.assertEqual(path.read_bytes(), damaged)

    def test_contacts_with_the_wrong_shape_count_as_unreadable(self):
        for value in ([], {"identities": []}, {"identities": {"bob": "x"}}, {"blocked": "bob"}):
            with self.subTest(value=value):
                path = self.app.contacts_path()
                data = self.damage(path, wire.Fernet(self.key).encrypt(json.dumps(value).encode()))
                with self.assertRaises(ValueError):
                    self.app.verify_peer_identity("bob", KEY_A, KEY_B)
                self.assertEqual(path.read_bytes(), data)

    def test_contacts_without_permission_are_not_replaced(self):
        self.app.verify_peer_identity("bob", KEY_A, KEY_B)
        path = self.app.contacts_path()
        before = path.read_bytes()
        with mock.patch.object(Path, "read_bytes", side_effect=PermissionError(13, "Permission denied")):
            with self.assertRaises(ValueError):
                self.app.verify_peer_identity("bob", KEY_C, KEY_B)
        self.assertEqual(path.read_bytes(), before)

    def test_unknown_block_list_blocks_everyone(self):
        self.damage(self.app.contacts_path())
        self.app.p2p_expected["bob"] = {}
        self.assertTrue(self.app.is_blocked("bob"))
        self.assertFalse(self.app.p2p_allowed("bob"))

    def test_warning_is_said_once(self):
        self.damage(self.app.contacts_path())
        for _ in range(5):
            self.app.is_blocked("bob")
        self.assertEqual(self.output().count("cannot read your contacts file"), 1)

    def test_contacts_reset_keeps_the_old_file(self):
        path = self.app.contacts_path()
        damaged = self.damage(path)
        self.app.reset_contacts()
        self.assertEqual(self.copies(path), [damaged])
        self.app.verify_peer_identity("bob", KEY_A, KEY_B)
        with self.assertRaisesRegex(ValueError, "SAFETY WARNING"):
            self.app.verify_peer_identity("bob", KEY_C, KEY_B)
        good = path.read_bytes()
        with self.assertRaisesRegex(ValueError, "nothing to reset"):
            self.app.reset_contacts()
        self.assertEqual(path.read_bytes(), good)

    def test_room_request_does_not_drop_the_directory(self):
        self.damage(self.app.contacts_path())
        packets = [{"type": "request", "from": "bob", "public": "", "sign_public": "", "identity_signature": ""},
                   {"type": "waiting", "to": "carol"}]

        def recv(_sock):
            if packets:
                return packets.pop(0)
            self.app.closing.set()
            return {"type": "none"}
        self.app.verify_directory_peer = lambda name, *_: self.app.verify_peer_identity(name, KEY_A, KEY_B)
        with mock.patch.object(wire, "recv_frame", recv):
            self.app.server_loop(object())
        self.assertIn("waiting for carol", self.output())
        self.assertNotIn("bob", self.app.requests)

    def test_two_threads_do_not_lose_identities(self):
        names = [f"user{i}" for i in range(24)]
        threads = [threading.Thread(target=self.app.verify_peer_identity, args=(name, KEY_A, KEY_B)) for name in names]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        self.assertEqual(sorted(self.app.contacts()["identities"]), sorted(names))

    # -- history ------------------------------------------------------------
    def test_new_message_keeps_the_damaged_history(self):
        self.app.record_history("bob", "bob", "old")
        path = self.app.history_path("bob")
        damaged = self.damage(path, path.read_bytes()[:-20])
        self.app.record_history("bob", "bob", "new")
        self.assertEqual(self.copies(path), [damaged])
        self.assertEqual(self.history_on_disk(), ["new"])
        self.app.record_history("bob", "bob", "newer")
        self.assertEqual(self.history_on_disk(), ["new", "newer"])
        self.assertIn("cannot read your saved messages with bob", self.output())

    def test_readable_but_malformed_history_is_kept(self):
        path = self.app.history_path("bob")
        data = self.damage(path, wire.Fernet(self.key).encrypt(b'{"not": "a list"}'))
        self.app.show_history("bob")
        self.app.record_history("bob", "bob", "new")
        self.assertEqual(self.copies(path), [data])

    def test_looking_at_damaged_history_changes_nothing(self):
        path = self.app.history_path("bob")
        damaged = self.damage(path)
        self.app.show_history("bob")
        self.app.search_history("anything")
        self.assertFalse(self.app.update_history_record("bob", "0" * 32, lambda record: True))
        self.assertEqual(path.read_bytes(), damaged)
        self.assertEqual(self.copies(path), [damaged])

    def test_edit_after_the_file_was_damaged_keeps_it(self):
        self.app.record_history("bob", "alice", "old")
        records = self.app.read_history("bob")
        path = self.app.history_path("bob")
        damaged = self.damage(path)
        records[0]["text"] = "edited"
        self.app.save_history("bob", records, records[0])
        self.assertEqual(self.copies(path), [damaged])
        self.assertEqual(self.history_on_disk(), ["edited"])

    def test_synced_message_keeps_the_damaged_history(self):
        path = self.app.history_path("bob")
        damaged = self.damage(path)
        message_id = "1" * 32
        value = {"peer": "bob", "record": {"id": message_id, "from": "bob", "text": "synced"}}
        blob = wire.Fernet(self.key).encrypt(json.dumps(value).encode()).decode()
        self.app.apply_sync_state({"messages": [[message_id, blob]]})
        self.assertEqual(self.copies(path), [damaged])
        self.assertEqual(self.history_on_disk(), ["synced"])

    def test_history_without_permission_is_left_in_place(self):
        self.app.record_history("bob", "bob", "old")
        path = self.app.history_path("bob")
        app = self.client()
        with mock.patch.object(Path, "read_bytes", side_effect=PermissionError(13, "Permission denied")):
            self.assertTrue(app.record_history("bob", "bob", "new"))
        self.assertEqual(self.history_on_disk(), ["old"])
        self.assertIn("not being saved", self.output())

    # -- settings -----------------------------------------------------------
    def settings_on_disk(self):
        return json.loads(wire.SETTINGS_FILE.read_bytes())

    def remote_settings(self, **changes):
        settings = {**self.app.settings, **changes}
        payload = json.dumps({"updated": wire.time.time_ns(), "settings": settings}).encode()
        return {"settings": wire.Fernet(self.key).encrypt(payload).decode()}

    def test_missing_settings_are_normal(self):
        app = self.client()
        app.set_setting("notifications", "off")
        self.assertFalse(self.client().settings["notifications"])
        self.assertEqual(self.copies(wire.SETTINGS_FILE), [])
        self.assertNotIn("cannot read", self.output())

    def test_changing_a_setting_keeps_the_damaged_file(self):
        self.app.set_setting("notifications", "off")
        whole = wire.SETTINGS_FILE.read_bytes()
        for data in (whole[:-20], GARBAGE, b"", b"[]", b'{"stream_fps": "fast"}'):
            with self.subTest(data=data[:20]):
                for old in self.root.glob("settings.json.unreadable-*"):
                    old.unlink()
                self.said.clear()
                self.damage(wire.SETTINGS_FILE, data)
                app = self.client()
                self.assertEqual(wire.SETTINGS_FILE.read_bytes(), data)
                self.assertIn("cannot read your settings", self.output())
                self.assertIn(str(wire.SETTINGS_FILE), self.output())
                app.set_voice_mode("open")
                self.assertEqual(self.copies(wire.SETTINGS_FILE), [data])
                self.assertEqual(self.settings_on_disk()["voice_mode"], "open")
                self.assertEqual(self.output().count("cannot read your settings"), 1)

    def test_settings_damaged_while_wire_runs_are_kept(self):
        self.app.set_setting("notifications", "off")
        damaged = self.damage(wire.SETTINGS_FILE)
        self.app.set_voice_mode("open")
        self.assertEqual(self.copies(wire.SETTINGS_FILE), [damaged])
        self.assertFalse(self.settings_on_disk()["notifications"])

    def test_signing_in_keeps_the_damaged_settings(self):
        damaged = self.damage(wire.SETTINGS_FILE)
        app = self.client()
        app.server, app.server_send = object(), lambda packet: None
        app.apply_sync_state({"done": True, "messages": []})
        self.assertEqual(self.copies(wire.SETTINGS_FILE), [damaged])

    def test_synced_settings_keep_the_damaged_file(self):
        damaged = self.damage(wire.SETTINGS_FILE)
        self.app.apply_sync_state(self.remote_settings(voice_mode="open"))
        self.assertEqual(self.copies(wire.SETTINGS_FILE), [damaged])
        self.assertEqual(self.app.settings["voice_mode"], "open")
        self.assertEqual(self.settings_on_disk()["voice_mode"], "open")

    def test_malformed_synced_settings_do_not_replace_good_ones(self):
        self.app.set_setting("notifications", "off")
        before = wire.SETTINGS_FILE.read_bytes()
        self.app.apply_sync_state(self.remote_settings(stream_fps="fast"))
        self.assertEqual(wire.SETTINGS_FILE.read_bytes(), before)
        self.assertFalse(self.app.settings["notifications"])

    def test_settings_without_permission_are_left_in_place(self):
        self.app.set_setting("notifications", "off")
        before = wire.SETTINGS_FILE.read_bytes()
        denied = PermissionError(13, "Permission denied")
        sent = []
        with mock.patch.object(Path, "read_bytes", side_effect=denied), \
                mock.patch.object(Path, "read_text", side_effect=denied):
            app = self.client()
            app.server, app.server_send = object(), sent.append
            app.set_voice_mode("open")
        self.assertEqual(wire.SETTINGS_FILE.read_bytes(), before)
        self.assertEqual(app.settings["voice_mode"], "open")
        self.assertIn("not being saved", self.output())
        # Defaults must not reach the user's other devices either.
        self.assertEqual([packet for packet in sent if packet["type"] == "sync_put_settings"], [])
        # It opens again: these settings started from defaults, so keep the real ones.
        app.set_voice_mode("open")
        self.assertEqual(self.copies(wire.SETTINGS_FILE), [before])

    def test_settings_are_not_replaced_when_no_copy_can_be_kept(self):
        damaged = self.damage(wire.SETTINGS_FILE)
        app = self.client()
        for old in self.root.glob("settings.json.unreadable-*"):
            old.unlink()
        with mock.patch.object(wire, "copy_unreadable", return_value=None):
            app.set_voice_mode("open")
        self.assertEqual(wire.SETTINGS_FILE.read_bytes(), damaged)
        self.assertIn("not being saved", self.output())

    def test_settings_saved_by_notepad_are_read(self):
        self.damage(wire.SETTINGS_FILE, b"\xef\xbb\xbf" + b'{"voice_mode": "open"}')
        self.assertEqual(self.client().settings["voice_mode"], "open")
        self.assertNotIn("cannot read", self.output())

    # -- pinned servers -----------------------------------------------------
    def test_damaged_server_pins_are_not_forgotten(self):
        wire.pin_directory_public("example.net", 1, KEY_A)
        damaged = self.damage(wire.DIRECTORY_KEYS_FILE, wire.DIRECTORY_KEYS_FILE.read_bytes()[:-9])
        with self.assertRaisesRegex(ConnectionError, "cannot read"):
            wire.pin_directory_public("example.net", 1, KEY_B)
        self.assertEqual(wire.DIRECTORY_KEYS_FILE.read_bytes(), damaged)


if __name__ == "__main__":
    unittest.main()
