import base64
import importlib.util
import json
import shutil
import socket
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

from cryptography.fernet import Fernet
from cryptography.hazmat.primitives.asymmetric import ed25519

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.dirname(__file__))
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import harness
import wire


def load_server_module():
    path = Path(__file__).parents[1] / "wire-server.py"
    spec = importlib.util.spec_from_file_location("wire_server_sync_test", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class EncryptedSyncTests(unittest.TestCase):
    @staticmethod
    def authenticated_connection(server, name, public, signing):
        """Authenticate a real server handler over a socket pair."""
        client, service = socket.socketpair()
        worker = threading.Thread(target=server.handle, args=(service, ("127.0.0.1", 1)))
        worker.start()
        signing_public = base64.b64encode(signing.public_key().public_bytes_raw()).decode("ascii")
        server.send(client, {"type": "hello", "version": "1.6.0", "name": name, "public": public,
                             "sign_public": signing_public})
        challenge = server.receive(client)
        nonce = base64.b64decode(challenge["nonce"])
        proof = signing.sign(server.login_proof_bytes(name, nonce))
        server.send(client, {"type": "prove", "signature": base64.b64encode(proof).decode("ascii")})
        assert server.receive(client)["type"] == "ready"
        return client, worker

    def test_server_persists_only_opaque_sync_blobs(self):
        server = load_server_module()
        with tempfile.TemporaryDirectory() as folder:
            server.SYNC_FILE = Path(folder) / "encrypted-sync.json"
            value = {"alice": {"settings": "opaque-ciphertext", "messages": {"a" * 32: "opaque-message"}}}
            server.save_sync(value)
            self.assertEqual(server.load_sync(), value)
            self.assertNotIn("plaintext message", server.SYNC_FILE.read_text(encoding="utf-8"))

    def test_client_decrypts_and_merges_settings_and_history(self):
        with tempfile.TemporaryDirectory() as folder:
            original_settings = wire.SETTINGS_FILE
            try:
                wire.SETTINGS_FILE = Path(folder) / "settings.json"
                app = wire.Wire.__new__(wire.Wire)
                app.history_key = Fernet.generate_key()
                app.history_lock = threading.Lock()
                app.settings = wire.load_settings()
                app.server = None
                app.history_path = lambda peer: Path(folder) / f"{peer}.wire"
                remote_settings = dict(app.settings); remote_settings["notifications"] = False
                settings_blob = Fernet(app.history_key).encrypt(json.dumps({"updated": 1, "settings": remote_settings}).encode()).decode()
                record = {"id": "b" * 32, "at": "now", "from": "bob", "text": "encrypted sync works", "reactions": []}
                message_blob = Fernet(app.history_key).encrypt(json.dumps({"peer": "bob", "record": record}).encode()).decode()
                app.apply_sync_state({"settings": settings_blob, "messages": [[record["id"], message_blob]], "done": True})
                self.assertFalse(app.settings["notifications"])
                self.assertEqual(app.read_history("bob")[0]["text"], "encrypted sync works")
            finally:
                wire.SETTINGS_FILE = original_settings

    def test_older_remote_settings_do_not_roll_back_this_device(self):
        with tempfile.TemporaryDirectory() as folder:
            original_settings = wire.SETTINGS_FILE
            try:
                wire.SETTINGS_FILE = Path(folder) / "settings.json"
                app = wire.Wire.__new__(wire.Wire)
                app.history_key = Fernet.generate_key()
                app.history_lock = threading.Lock()
                app.server = None
                app.settings = wire.load_settings()
                app.settings["notifications"] = False
                app.settings["_sync_updated"] = 200
                wire.replace_private_bytes(wire.SETTINGS_FILE, json.dumps(app.settings).encode())
                app.history_path = lambda peer: Path(folder) / f"{peer}.wire"
                stale = dict(app.settings)
                stale["notifications"] = True
                stale["_sync_updated"] = 100
                blob = Fernet(app.history_key).encrypt(
                    json.dumps({"updated": 100, "settings": stale}).encode()
                ).decode()

                app.apply_sync_state({"settings": blob, "messages": [], "done": True})

                self.assertFalse(app.settings["notifications"])
                self.assertEqual(app.settings["_sync_updated"], 200)
            finally:
                wire.SETTINGS_FILE = original_settings

    def test_second_device_fetches_and_decrypts_first_device_sync(self):
        """Exercise login, encrypted upload, persistence, reconnect, fetch, and merge."""
        server = load_server_module()
        original_paths = (server.STATE, server.USERS_FILE, server.GROUPS_FILE,
                          server.SYNC_FILE, server.BACKUPS_FILE)
        original_settings = wire.SETTINGS_FILE
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            try:
                server.STATE = root / "server"
                server.STATE.mkdir()
                server.USERS_FILE = server.STATE / "users.json"
                server.GROUPS_FILE = server.STATE / "groups.json"
                server.SYNC_FILE = server.STATE / "encrypted-sync.json"
                server.BACKUPS_FILE = server.STATE / "identity-backups.json"
                server.ONLINE.clear()

                signing = ed25519.Ed25519PrivateKey.generate()
                public = base64.b64encode(b"i" * 32).decode("ascii")
                sign_public = base64.b64encode(signing.public_key().public_bytes_raw()).decode("ascii")
                server.save_users({"alice": {"name": "alice", "public": public,
                                               "sign_public": sign_public}})

                history_key = Fernet.generate_key()
                remote_settings = wire.load_settings()
                remote_settings["notifications"] = False
                remote_settings["_sync_updated"] = 500
                settings_blob = Fernet(history_key).encrypt(json.dumps({
                    "updated": 500, "settings": remote_settings
                }, separators=(",", ":")).encode()).decode("ascii")
                record = {"id": "c" * 32, "at": "now", "from": "bob",
                          "text": "arrived on device two", "reactions": []}
                message_blob = Fernet(history_key).encrypt(json.dumps({
                    "peer": "bob", "record": record
                }, separators=(",", ":")).encode()).decode("ascii")

                first, first_worker = self.authenticated_connection(server, "alice", public, signing)
                server.send(first, {"type": "sync_put_settings", "blob": settings_blob})
                self.assertEqual(server.receive(first), {"type": "sync_saved", "kind": "settings"})
                server.send(first, {"type": "sync_put_message", "id": record["id"], "blob": message_blob})
                self.assertEqual(server.receive(first)["message"], "unknown request")  # no message store
                first.close(); first_worker.join(timeout=5)
                self.assertFalse(first_worker.is_alive())

                second, second_worker = self.authenticated_connection(server, "alice", public, signing)
                server.send(second, {"type": "sync_fetch"})
                fetched = server.receive(second)
                self.assertEqual(fetched["type"], "sync_state")
                self.assertTrue(fetched["done"])

                wire.SETTINGS_FILE = root / "device-two" / "settings.json"
                app = wire.Wire.__new__(wire.Wire)
                app.history_key = history_key
                app.history_lock = threading.Lock()
                app.settings = wire.load_settings()
                app.server = None
                app.history_path = lambda peer: root / "device-two" / f"{peer}.wire"
                app.apply_sync_state(fetched)
                self.assertFalse(app.settings["notifications"])
                self.assertEqual(fetched["messages"], [])

                second.close(); second_worker.join(timeout=5)
                self.assertFalse(second_worker.is_alive())
                stored = server.SYNC_FILE.read_text(encoding="utf-8")
                self.assertNotIn("arrived on device two", stored)
            finally:
                server.ONLINE.clear()
                (server.STATE, server.USERS_FILE, server.GROUPS_FILE,
                 server.SYNC_FILE, server.BACKUPS_FILE) = original_paths
                wire.SETTINGS_FILE = original_settings


class FirstSyncTests(unittest.TestCase):
    """Settings that began as defaults must not win over the account's synced copy."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.key = Fernet.generate_key()
        self.stored = None  # the blob the directory keeps
        for name, value in (("DATA", self.root), ("SETTINGS_FILE", self.root / "settings.json"),
                            ("say", lambda _text="": None)):
            patcher = mock.patch.object(wire, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def start(self):
        app = wire.Wire()
        app.sent = []
        self.addCleanup(app.closing.set)
        return app

    def server_send(self, app, packet):
        app.sent.append(packet)
        if packet["type"] == "sync_put_settings":
            self.stored = packet["blob"]

    def sign_in(self, app):
        app.name, app.history_key, app.server = "alice", self.key, object()
        app.server_send = lambda packet: self.server_send(app, packet)

    def fetch(self, app):
        app.apply_sync_state({"settings": self.stored, "messages": [], "done": True})

    def synced(self):
        return json.loads(Fernet(self.key).decrypt(self.stored))

    def store(self, updated=500, **changes):
        settings = {**wire.parse_settings({}), "_sync_updated": updated, **changes}
        payload = json.dumps({"updated": updated, "settings": settings}).encode()
        self.stored = Fernet(self.key).encrypt(payload).decode()
        return self.stored

    def on_disk(self):
        return json.loads(wire.SETTINGS_FILE.read_bytes())

    def check_merged(self, app):
        """notifications was changed here; everything else is the synced copy's."""
        for settings in (app.settings, self.on_disk(), self.synced()["settings"]):
            self.assertFalse(settings["notifications"])
            self.assertEqual((settings["voice_mode"], settings["stream_fps"]), ("open", 1))
        self.assertGreater(self.synced()["updated"], 500)
        self.assertEqual(app.settings["_sync_updated"], self.synced()["updated"])

    def test_change_before_signing_in_on_a_new_install(self):
        self.store(voice_mode="open", stream_fps=1)
        app = self.start()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_change_before_signing_in_with_a_damaged_file(self):
        self.store(voice_mode="open", stream_fps=1)
        wire.SETTINGS_FILE.write_bytes(b"\x00 half a file")
        app = self.start()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_change_is_remembered_until_a_later_start(self):
        self.store(voice_mode="open", stream_fps=1)
        self.start().set_setting("notifications", "off")
        app = self.start()
        self.assertFalse(app.settings["notifications"])
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_change_between_signing_in_and_the_synced_copy_arriving(self):
        before = self.store(voice_mode="open", stream_fps=1)
        app = self.start()
        self.sign_in(app)
        app.set_setting("notifications", "off")
        self.assertEqual(self.stored, before)  # not replaced by defaults
        self.fetch(app)
        self.check_merged(app)

    def test_choosing_the_default_value_is_a_change_too(self):
        self.store(voice_mode="open", notifications=False)
        app = self.start()
        app.set_voice_mode("ptt")
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual(self.synced()["settings"]["voice_mode"], "ptt")
        self.assertFalse(app.settings["notifications"])

    def test_change_in_the_menu(self):
        self.store(voice_mode="open", stream_fps=1)
        app = self.start()
        app.voice_devices, app.share_windows, app.monitor_count = lambda _direction: [], lambda: [], lambda: 1
        with mock.patch.object(wire, "read_menu_key", side_effect=["right", "escape"]), mock.patch("builtins.print"):
            app.settings_menu()
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_push_to_talk_key_and_volumes(self):
        self.store(voice_mode="open", stream_fps=1, voice_volumes={"carol": 30, "bob": 10})
        app = self.start()
        app.voice_command("ptt f9", None)
        app.voice_command("volume bob 50", None)
        self.sign_in(app)
        self.fetch(app)
        settings = self.synced()["settings"]
        self.assertEqual((settings["voice_ptt_key"], settings["voice_mode"], settings["stream_fps"]), ("f9", "ptt", 1))
        self.assertEqual(settings["voice_volumes"], {"carol": 30, "bob": 50})

    def test_nothing_changed_takes_the_synced_copy_and_sends_nothing(self):
        before = self.store(do_not_disturb=True)
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual(self.stored, before)
        self.assertTrue(app.settings["do_not_disturb"])
        self.assertEqual(app.settings["_sync_updated"], 500)
        # Signing in told the directory the default; it needs the real choice.
        self.assertEqual(app.sent, [{"type": "preferences", "dnd": True, "allow_group_invites": True}])

    def test_this_machines_devices_stay_and_are_not_a_reason_to_send(self):
        before = self.store(voice_mode="open", voice_input=7, voice_input_name="Other mic")
        app = self.start()
        sound = mock.Mock()
        sound.query_devices.return_value = {"name": "My mic", "max_input_channels": 1}
        with mock.patch.object(wire, "_sd", return_value=sound):
            app.set_voice_device("input", "3")
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual((app.settings["voice_input"], app.settings["voice_input_name"]), (3, "My mic"))
        self.assertEqual(app.settings["voice_mode"], "open")
        self.assertEqual(self.stored, before)

    def test_new_account_without_a_synced_copy_sends_its_settings(self):
        app = self.start()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        self.assertFalse(self.synced()["settings"]["notifications"])
        self.assertNotIn("_sync_changed", self.synced()["settings"])
        self.assertNotIn("_sync_changed", self.on_disk())
        app.set_voice_mode("open")  # from now on every change goes out at once
        self.assertEqual(self.synced()["settings"]["voice_mode"], "open")

    def test_unreadable_synced_copy_is_not_replaced_by_defaults(self):
        app = self.start()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        for blob in (Fernet(Fernet.generate_key()).encrypt(b"{}").decode(), self.store(stream_fps="fast")):
            self.stored = blob
            self.fetch(app)
            app.set_voice_mode("open")
            self.assertEqual(self.stored, blob)
            self.assertFalse(app.settings["notifications"])

    def test_synced_copy_from_a_clock_that_runs_ahead(self):
        ahead = wire.time.time_ns() + 10 ** 15
        self.store(ahead, voice_mode="open", stream_fps=1)
        app = self.start()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)
        self.assertGreater(self.synced()["updated"], ahead)
        merged = self.synced()["updated"]
        app.set_voice_mode("ptt")
        self.assertGreater(self.synced()["updated"], merged)

    def test_saved_list_of_changes_can_be_nonsense(self):
        for value in (5, "notifications", [["x"], {}, "unknown", "_sync_updated"], None):
            settings = wire.parse_settings({"notifications": False, "_sync_changed": value})
            self.assertFalse(settings["notifications"])
            self.assertNotIn("_sync_changed", settings)

    # A device that has synced before.

    def used_device(self, **changes):
        """Signed in once with the copy from date 500, then signed out."""
        self.store(voice_mode="open", stream_fps=1, **changes)
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        return self.start()  # the next start, not signed in yet

    def saved(self, app):
        app.settings_saved()  # what "sync_saved" does

    def test_change_while_signed_out_goes_out_at_the_next_sign_in(self):
        app = self.used_device()
        app.set_setting("notifications", "off")
        self.assertEqual(self.synced()["updated"], 500)
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_it_goes_out_after_another_start_and_only_once(self):
        self.used_device().set_setting("notifications", "off")
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)
        self.saved(app)
        sent = self.stored
        for again in (app, self.start()):
            self.sign_in(again)
            self.fetch(again)
        self.assertEqual(self.stored, sent)

    def test_other_devices_changes_from_before_are_kept(self):
        app = self.used_device()
        self.store(600, voice_mode="open", stream_fps=1, do_not_disturb=True)
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)
        self.assertTrue(self.synced()["settings"]["do_not_disturb"])
        self.assertEqual(app.sent[-1], {"type": "preferences", "dnd": True, "allow_group_invites": True})

    def test_newer_synced_copy_still_wins(self):
        app = self.used_device()
        app.set_setting("notifications", "off")
        newer = self.store(wire.time.time_ns() + 10 ** 12, voice_mode="open")
        self.sign_in(app)
        self.fetch(app)
        self.assertTrue(app.settings["notifications"])
        self.assertEqual(self.stored, newer)

    def test_change_the_directory_never_confirmed_is_sent_again(self):
        app = self.used_device()
        self.sign_in(app)
        self.fetch(app)
        before = self.stored
        app.set_setting("notifications", "off")
        self.stored = before  # the connection broke before it arrived
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_only_the_last_copy_sent_confirms_the_settings(self):
        app = self.used_device()
        self.sign_in(app)
        self.fetch(app)
        app.set_setting("notifications", "off")
        app.set_voice_mode("ptt")
        self.saved(app)
        self.assertEqual(self.on_disk()["_sync_base"]["changed"], ["notifications", "voice_mode"])
        self.saved(app)
        self.assertEqual(self.on_disk()["_sync_base"],
                         {"name": "alice", "updated": self.synced()["updated"], "changed": []})

    def test_microphone_chosen_while_signed_out_sends_nothing(self):
        app = self.used_device()
        sound = mock.Mock()
        sound.query_devices.return_value = {"name": "My mic", "max_input_channels": 1}
        with mock.patch.object(wire, "_sd", return_value=sound):
            app.set_voice_device("input", "3")
        before = self.store(600, voice_mode="ptt")
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual((app.settings["voice_input"], app.settings["voice_mode"]), (3, "ptt"))
        self.assertEqual(self.stored, before)

    def test_signing_in_to_another_account_sends_nothing(self):
        app = self.used_device()
        app.set_setting("notifications", "off")
        self.key = Fernet.generate_key()
        before = self.store(400, voice_mode="ptt")
        self.sign_in(app)
        app.name = "bob"
        self.fetch(app)
        self.assertEqual(self.stored, before)
        self.assertFalse(app.settings["notifications"])

    def test_settings_saved_by_an_older_wire(self):
        saved = {**wire.parse_settings({}), "_sync_updated": 700, "voice_mode": "open", "stream_fps": 1}
        wire.SETTINGS_FILE.write_text(json.dumps(saved), encoding="utf-8")
        before = self.store(voice_mode="ptt")
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual(self.stored, before)  # may be another account's; nothing was changed
        app = self.start()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)

    def test_directory_restored_from_an_old_backup_gets_the_settings_back(self):
        app = self.used_device()
        self.store(400, voice_mode="ptt")
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual((self.synced()["updated"], self.synced()["settings"]["voice_mode"]), (500, "open"))

    def test_the_sync_marks_stay_on_this_device(self):
        app = self.used_device()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        self.fetch(app)
        app.set_voice_mode("ptt")
        self.assertEqual(set(self.synced()), {"updated", "settings"})
        self.assertEqual(set(self.synced()["settings"]), set(wire.parse_settings({})))

    def test_saved_sync_base_can_be_nonsense(self):
        for value in (5, [], {}, {"name": 1, "updated": 1, "changed": []}, {"name": "a", "updated": "1", "changed": []},
                      {"name": "a", "updated": 1, "changed": 7}):
            self.assertNotIn("_sync_base", wire.parse_settings({"_sync_updated": 5, "_sync_base": value}))

    # Signed in, but the synced copy has not arrived yet.

    def puts(self, app):
        return [packet for packet in app.sent if packet["type"] == "sync_put_settings"]

    def test_change_before_the_synced_copy_arrives_does_not_replace_it(self):
        app = self.used_device()
        before = self.store(600, voice_mode="open", stream_fps=1, do_not_disturb=True)
        self.sign_in(app)
        app.set_setting("notifications", "off")
        self.assertEqual(self.stored, before)
        self.fetch(app)
        self.check_merged(app)
        self.assertTrue(self.synced()["settings"]["do_not_disturb"])
        self.assertEqual(len(self.puts(app)), 1)

    def test_newer_copy_stays_in_the_directory(self):
        app = self.used_device()
        newer = self.store(wire.time.time_ns() + 10 ** 15, voice_mode="open")
        self.sign_in(app)
        app.set_setting("notifications", "off")
        self.fetch(app)
        self.assertEqual((self.stored, self.puts(app)), (newer, []))
        self.assertTrue(app.settings["notifications"])
        app.set_setting("notifications", "off")  # from now on it goes out at once
        self.assertFalse(self.synced()["settings"]["notifications"])

    def test_connection_lost_before_the_synced_copy_arrives(self):
        app = self.used_device()
        before = self.store(600, voice_mode="open", stream_fps=1, do_not_disturb=True)
        self.sign_in(app)
        app.set_setting("notifications", "off")
        self.assertEqual(self.stored, before)
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        self.check_merged(app)
        self.assertTrue(self.synced()["settings"]["do_not_disturb"])

    def test_every_connection_waits_for_the_synced_copy_again(self):
        app = self.used_device()
        self.sign_in(app)
        self.fetch(app)
        app.require_login = lambda: None
        app.server = None
        with mock.patch.object(wire, "open_directory_socket", side_effect=ConnectionRefusedError):
            with self.assertRaises(ConnectionRefusedError):
                app.connect_server("example.org", 1)
        before = self.store(600, voice_mode="open", stream_fps=1)
        self.sign_in(app)
        app.set_setting("notifications", "off")
        self.assertEqual(self.stored, before)
        self.fetch(app)
        self.check_merged(app)

    def test_waiting_change_goes_out_when_the_copy_changes_nothing(self):
        """Settings from another account, or a synced copy that cannot be read."""
        for unreadable in (False, True):
            with self.subTest(unreadable=unreadable):
                app = self.used_device()
                self.store(400, voice_mode="ptt")
                if unreadable:
                    self.stored = Fernet(Fernet.generate_key()).encrypt(b"{}").decode()
                before = self.stored
                self.sign_in(app)
                app.name = "bob"
                app.set_setting("notifications", "off")
                self.assertEqual(self.stored, before)
                self.fetch(app)
                self.assertFalse(self.synced()["settings"]["notifications"])
                self.assertEqual(len(self.puts(app)), 1)
                self.fetch(app)
                self.assertEqual(len(self.puts(app)), 1)
                wire.SETTINGS_FILE.unlink()

    def test_waiting_change_is_not_sent_to_the_next_account(self):
        app = self.used_device()
        self.sign_in(app)
        app.set_setting("notifications", "off")
        before = self.store(400, voice_mode="ptt")
        app.name = "bob"
        self.fetch(app)
        self.assertEqual((self.stored, self.puts(app)), (before, []))

    def test_microphone_chosen_before_the_synced_copy_arrives(self):
        app = self.used_device()
        before = self.store(600, voice_mode="ptt")
        sound = mock.Mock()
        sound.query_devices.return_value = {"name": "My mic", "max_input_channels": 1}
        self.sign_in(app)
        with mock.patch.object(wire, "_sd", return_value=sound):
            app.set_voice_device("input", "3")
        self.fetch(app)
        self.assertEqual((app.settings["voice_input"], app.settings["voice_mode"]), (3, "ptt"))
        self.assertEqual((self.stored, self.puts(app)), (before, []))


@unittest.skipIf(_os.name == "nt", "passwords cannot be typed through a pipe on Windows")
class TwoDevicesTests(unittest.TestCase):
    """One account on two devices, with a real server and real clients."""

    # The synced copy is on its way for as long as the file "hold" exists.
    SLOW = ("import os, sys, time; sys.path.insert(0, {root!r}); import wire; apply = wire.Wire.apply_sync_state\n"
            "def slow(self, packet):\n"
            "    while os.path.exists({hold!r}): time.sleep(0.05)\n"
            "    apply(self, packet)\n"
            "wire.Wire.apply_sync_state = slow; sys.argv = ['wire']; wire.main()")

    def device(self, home):
        one = harness.Client("syncann", self.server, home=home)
        one.command = [harness.PY, "-c", self.SLOW.format(root=str(harness.ROOT), hold=str(home / "hold"))]
        self.addCleanup(one.stop)
        return one.start()

    def sign_in(self, home):
        one = self.device(home)
        one.private()
        one.login()
        return one

    def saved(self, home):
        return json.loads((home / "data" / "wire" / "settings.json").read_bytes())

    def test_change_from_another_device_survives_a_lost_connection(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        first, second = Path(tmp.name) / "first", Path(tmp.name) / "second"
        first.mkdir()
        self.server = harness.Server(state_dir=tmp.name).start()
        self.addCleanup(self.server.stop)
        one = self.device(first)
        one.signup()
        one.cmd("/voice open", "voice is always on")
        one.cmd("/friends", "FRIENDS")  # the directory has it
        one.stop()
        shutil.copytree(first, second)

        one = self.sign_in(first)
        one.cmd("/voice volume bob 40", "40%")
        one.cmd("/voice open", "voice is always on")
        one.cmd("/friends", "FRIENDS")
        one.stop()

        (second / "hold").touch()
        two = self.device(second)
        two.private()
        two.send("login syncann")
        two.send(two.password)
        two.wait("directory online")
        two.cmd("/voice ptt f9", "push-to-talk")
        time.sleep(0.5)
        two.proc.kill()
        two.proc.wait(5)
        (second / "hold").unlink()

        one = self.sign_in(first)  # used to take the older copy from the second device
        self.assertEqual(self.saved(first)["voice_volumes"], {"bob": 40})
        one.stop()
        self.sign_in(second).stop()
        self.sign_in(first).stop()
        for home in (first, second):
            settings = self.saved(home)
            self.assertEqual((settings["voice_volumes"], settings["voice_ptt_key"], settings["voice_mode"]),
                             ({"bob": 40}, "f9", "ptt"))


if __name__ == "__main__":
    unittest.main()
