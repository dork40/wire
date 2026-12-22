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

    # Volumes go out a moment later, several quick changes together.

    def signed_in(self, delay=0.05):
        patcher = mock.patch.object(wire, "SYNC_SOON_SECONDS", delay, create=True)
        patcher.start()
        self.addCleanup(patcher.stop)
        app = self.used_device()
        self.sign_in(app)
        self.fetch(app)
        return app

    def wait_for(self, condition):
        end = time.monotonic() + 5
        while not condition() and time.monotonic() < end:
            time.sleep(0.01)
        self.assertTrue(condition())

    def test_volume_reaches_the_other_devices(self):
        app = self.signed_in()
        app.voice_command("volume bob 40", None)
        self.wait_for(lambda: self.synced()["settings"]["voice_volumes"] == {"bob": 40})
        app.voice_command("volume carol 70", None)  # and again after the first one went out
        self.wait_for(lambda: self.synced()["settings"]["voice_volumes"] == {"bob": 40, "carol": 70})

    def test_quick_volume_steps_are_sent_together(self):
        app = self.signed_in(0.5)
        for percent in range(100, 160):
            app.voice_command(f"volume bob {percent}", None)
        self.assertEqual(self.on_disk()["voice_volumes"], {"bob": 159})  # saved at once
        self.wait_for(lambda: self.puts(app))
        time.sleep(0.7)
        self.assertEqual(self.synced()["settings"]["voice_volumes"], {"bob": 159})
        self.assertLess(len(self.puts(app)), 5)

    def test_volume_goes_along_with_another_change(self):
        app = self.signed_in(0.2)
        app.voice_command("volume bob 40", None)
        app.set_setting("notifications", "off")
        self.assertEqual(self.synced()["settings"]["voice_volumes"], {"bob": 40})
        time.sleep(0.5)
        self.assertEqual(len(self.puts(app)), 1)

    def test_volume_changed_just_before_leaving(self):
        app = self.signed_in(30)
        app.voice_command("volume bob 40", None)
        app.server = mock.Mock()
        app.close()
        self.assertEqual(self.synced()["settings"]["voice_volumes"], {"bob": 40})
        self.assertEqual(len(self.puts(app)), 1)

    def test_volume_is_not_sent_to_the_next_account(self):
        app = self.signed_in(0.1)
        app.voice_command("volume bob 40", None)
        app.name = "bob"
        before = self.stored
        time.sleep(0.4)
        self.assertEqual((self.stored, self.puts(app)), (before, []))
        app = self.start()
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual(self.synced()["settings"]["voice_volumes"], {"bob": 40})

    # A change in the same instant as the synced copy.

    def during_save(self, app, action):
        """Run `action` on another thread between a change and its save."""
        save, threads = wire.save_settings, []

        def slow_save(*args):
            if not threads:
                threads.append(threading.Thread(target=action))
                threads[0].start()
                threads[0].join(0.3)  # it may have to wait for this change
            return save(*args)

        patcher = mock.patch.object(wire, "save_settings", slow_save)
        patcher.start()
        self.addCleanup(patcher.stop)
        return lambda: (threads[0].join(5), self.assertFalse(threads[0].is_alive()))

    def racing_changes(self):
        def menu(app):
            app.voice_devices, app.share_windows, app.monitor_count = lambda _direction: [], lambda: [], lambda: 1
            with mock.patch.object(wire, "read_menu_key", side_effect=["right", "escape"]), mock.patch("builtins.print"):
                app.settings_menu()

        def microphone(app):
            sound = mock.Mock()
            sound.query_devices.return_value = {"name": "My mic", "max_input_channels": 1}
            with mock.patch.object(wire, "_sd", return_value=sound):
                app.set_voice_device("input", "3")

        return (("notifications", False, lambda app: app.set_setting("notifications", "off")),
                ("notifications", False, menu),
                ("voice_mode", "ptt", lambda app: app.set_voice_mode("ptt")),
                ("voice_noise", 0, lambda app: app.set_voice_effects("off")),
                ("voice_ptt_key", "f9", lambda app: app.voice_command("ptt f9", None)),
                ("voice_volumes", {"carol": 30, "bob": 40}, lambda app: app.voice_command("volume bob 40", None)),
                ("voice_input", 3, microphone))

    def test_change_while_the_synced_copy_is_merged(self):
        for signed_in_before in (False, True):
            for key, value, change in self.racing_changes():
                with self.subTest(key=key, signed_in_before=signed_in_before):
                    wire.SETTINGS_FILE.unlink(missing_ok=True)
                    app = self.used_device() if signed_in_before else self.start()
                    self.store(600, voice_mode="open", stream_fps=1, do_not_disturb=True, voice_volumes={"carol": 30})
                    self.sign_in(app)
                    done = self.during_save(app, lambda: self.fetch(app))
                    change(app)
                    done()
                    places = [app.settings, self.on_disk()]
                    if key != "voice_input":  # stays on this machine
                        self.wait_for(lambda: self.synced()["settings"][key] == value)
                        places.append(self.synced()["settings"])
                    for settings in places:
                        self.assertEqual(settings[key], value)
                        self.assertEqual((settings["stream_fps"], settings["do_not_disturb"]), (1, True))

    def test_nothing_is_sent_while_the_settings_are_locked(self):
        """A slow connection must not hold up the next change."""
        app = self.used_device()
        app.set_setting("notifications", "off")
        self.sign_in(app)
        free = []

        def send(packet):
            def attempt():
                free.append(wire.SETTINGS_LOCK.acquire(timeout=0.3))
                if free[-1]:
                    wire.SETTINGS_LOCK.release()
            worker = threading.Thread(target=attempt)
            worker.start()
            worker.join()
            self.server_send(app, packet)

        app.server_send = send
        self.fetch(app)
        app.set_voice_mode("open")
        self.assertEqual({packet["type"] for packet in app.sent}, {"sync_put_settings", "preferences"})
        self.assertEqual(set(free), {True})

    def test_an_older_copy_is_never_sent_last(self):
        app = self.signed_in()
        workers = []

        def send(packet):
            if not workers:  # the first copy is held up while the next change is made
                workers.append(threading.Thread(target=app.set_voice_mode, args=("ptt",)))
                workers[0].start()
                workers[0].join(0.3)
            self.server_send(app, packet)

        app.server_send = send
        app.set_setting("notifications", "off")
        workers[0].join(5)
        self.assertEqual(self.synced()["settings"]["voice_mode"], "ptt")
        self.assertEqual(self.synced()["updated"], app.settings["_sync_updated"])

    def test_a_running_call_sees_the_synced_settings(self):
        """The voice engine keeps the settings object it was started with."""
        app = self.used_device()
        in_call = app.settings
        self.store(600, voice_mode="ptt")
        self.sign_in(app)
        self.fetch(app)
        self.assertEqual(in_call["voice_mode"], "ptt")
        app.set_voice_mode("open")
        self.assertEqual(in_call["voice_mode"], "open")

    # The settings menu: a held arrow key changes a setting many times a second.

    def menu(self, app, *keys):
        self.menu_from(app, iter(keys))

    def test_held_arrow_key_in_the_menu_is_sent_together(self):
        app = self.signed_in(30)
        app.sent.clear()
        self.menu(app, "down", *["right"] * 301, "escape")
        self.assertTrue(self.on_disk()["do_not_disturb"])
        self.assertTrue(self.synced()["settings"]["do_not_disturb"])  # closing the menu does not wait
        self.assertEqual([packet["type"] for packet in app.sent], ["sync_put_settings", "preferences"])
        self.assertTrue(app.sent[-1]["dnd"])

    def test_menu_changes_go_out_while_it_stays_open(self):
        app = self.signed_in()
        app.sent.clear()

        def keys():
            yield from ("down", "right")
            self.wait_for(lambda: len(app.sent) == 2)
            self.assertTrue(self.synced()["settings"]["do_not_disturb"] and app.sent[-1]["dnd"])
            yield "escape"

        self.menu_from(app, keys())
        self.assertEqual(len(app.sent), 2)

    def menu_from(self, app, keys):
        app.voice_devices, app.share_windows, app.monitor_count = lambda _direction: [], lambda: [], lambda: 1
        with mock.patch.object(wire, "read_menu_key", lambda: next(keys)), mock.patch("builtins.print"):
            app.settings_menu()

    def test_menu_without_a_change_sends_nothing(self):
        app = self.signed_in()
        before = self.on_disk()
        app.sent.clear()
        self.menu(app, "up", "right", "left", "enter")  # "Back" has nothing to change
        self.assertEqual((app.sent, self.on_disk()), ([], before))

    def test_do_not_disturb_is_told_even_if_the_settings_went_along_earlier(self):
        app = self.signed_in(0.3)
        app.sent.clear()

        def keys():
            yield from ("down", "right")
            app.set_voice_mode("ptt")  # sends the settings at once
            self.wait_for(lambda: len(app.sent) == 2)
            yield "escape"

        self.menu_from(app, keys())
        self.assertEqual([packet["type"] for packet in app.sent], ["sync_put_settings", "preferences"])
        self.assertTrue(app.sent[-1]["dnd"])

    def test_lost_connection_while_the_menu_is_open(self):
        app = self.signed_in(30)
        app.server_send = mock.Mock(side_effect=ConnectionError("gone"))
        self.menu(app, "down", "right", "escape")
        self.assertTrue(self.on_disk()["do_not_disturb"])

    # Voice settings from another device during a call.

    def stand_ins(self):
        """For a real hub and engine without a keyboard, sound and echo canceller."""
        built = []

        def factory(settings):
            def make():
                built.append((settings["voice_noise"], settings["voice_echo"], settings["voice_gain"]))
                return mock.Mock(stream_delay_ms=40)
            return make

        class Keys:
            f9, f12 = "F9", "F12"

        engine = wire.wire_voice.VoiceEngine
        for patcher in (
                mock.patch.object(wire, "_sd", lambda: object()),
                mock.patch.object(wire, "_keyboard", lambda: mock.Mock(Key=Keys, Listener=mock.Mock)),
                mock.patch.object(wire, "voice_processor_factory", factory),
                mock.patch.object(wire.wire_voice, "VoiceEngine", lambda *args, sd, **more: engine(*args, sd=None, **more)),
                mock.patch.dict(_sys.modules, pywebrtc_audio=mock.Mock())):
            patcher.start()
            self.addCleanup(patcher.stop)
        return built

    def in_call(self, app):
        built = self.stand_ins()
        hub = app.voice_hub = wire.VoiceHub(app.settings, None)
        self.addCleanup(hub.close)
        for name in ("bob", "carol"):
            peer = mock.Mock()
            peer.name = name
            app.calls[name] = wire.VoiceCall(peer, hub, False)
        return hub, built

    def call_with(self, **synced):
        app = self.used_device(voice_volumes={"carol": 30})
        self.sign_in(app)
        hub, built = self.in_call(app)
        built.clear()
        self.store(600, **synced)
        self.fetch(app)
        return app, hub, built

    def test_synced_noise_removal_and_echo_reach_a_running_call(self):
        _app, _hub, built = self.call_with(voice_noise=0, voice_echo=False)
        self.assertEqual(built, [(0, False, True)])  # once, not once per person

    def test_synced_volumes_reach_a_running_call(self):
        _app, hub, built = self.call_with(voice_volumes={"bob": 40})
        self.assertEqual({name: remote.volume for name, remote in hub.engine.remotes.items()}, {"bob": 0.4, "carol": 1.0})
        self.assertEqual(built, [])  # the echo canceller keeps what it has learned

    def test_synced_push_to_talk_key_reaches_a_running_call(self):
        app = self.used_device()
        self.sign_in(app)
        hub, _built = self.in_call(app)
        hub.press("F12")
        self.store(600, voice_mode="ptt", voice_ptt_key="f9")
        self.fetch(app)
        self.assertFalse(hub.engine.transmitting())  # F12 was down and no longer counts
        hub.release("F12")
        hub.press("F12")
        self.assertFalse(hub.engine.transmitting())
        hub.press("F9")
        self.assertTrue(hub.engine.transmitting())

    def test_new_push_to_talk_key_while_the_old_one_is_held(self):
        app = self.used_device()
        self.sign_in(app)
        hub, _built = self.in_call(app)
        hub.press("F12")
        app.voice_command("ptt f9", None)
        hub.release("F12")
        self.assertFalse(hub.engine.transmitting())

    def test_synced_key_this_keyboard_does_not_have(self):
        app, hub, _built = self.call_with(voice_mode="ptt", voice_ptt_key="f77", voice_volumes={"bob": 40})
        hub.press("F12")
        self.assertTrue(hub.engine.transmitting())
        self.assertEqual(hub.engine.remotes["bob"].volume, 0.4)
        self.assertEqual(app.sent[-1]["type"], "preferences")  # the rest went on as usual

    def said(self, action):
        with mock.patch.object(wire, "say") as say:
            action()
        return "\n".join(str(call.args[0]) for call in say.call_args_list)

    def menu_text(self, app, *keys):
        app.voice_devices, app.share_windows, app.monitor_count = lambda _direction: [], lambda: [], lambda: 1
        with mock.patch.object(wire, "read_menu_key", side_effect=[*keys, "escape"]), mock.patch("builtins.print") as shown:
            app.settings_menu()
        return "\n".join(str(call.args[0]) for call in shown.call_args_list if call.args)

    def test_call_starts_with_a_synced_key_this_keyboard_does_not_have(self):
        app = self.signed_in()
        self.store(600, voice_mode="ptt", voice_ptt_key="f21")
        self.fetch(app)
        self.stand_ins()
        app.sent.clear()
        bob = mock.Mock()
        bob.name, bob.gone = "bob", False
        app.call_requests, app.opus_peers = {"bob": time.monotonic()}, set()
        text = self.said(lambda: app.accept_call(bob))
        self.addCleanup(app.voice_hub.close)
        self.assertIn("hold F12 to talk (F21 does not work here)", text)
        bob.send_voice_frame.assert_any_call({"kind": "accept", "codecs": ["opus"]})
        app.voice_hub.press("F12")
        self.assertTrue(app.voice_hub.engine.transmitting())
        app.voice_hub.release("F12")
        self.assertFalse(app.voice_hub.engine.transmitting())
        self.assertEqual((app.settings["voice_ptt_key"], self.on_disk()["voice_ptt_key"], app.sent), ("f21", "f21", []))

    def test_missing_key_during_a_call_means_f12_like_in_the_next_call(self):
        app = self.signed_in()
        hub, _built = self.in_call(app)
        app.voice_command("ptt f9", None)
        hub.press("F9")
        self.store(wire.time.time_ns(), voice_mode="ptt", voice_ptt_key="f21")
        self.assertIn("hold F12 to talk (F21 does not work here)", self.said(lambda: self.fetch(app)))
        self.assertFalse(hub.engine.transmitting())  # F9 was down and no longer counts
        hub.press("F12")
        self.assertTrue(hub.engine.transmitting())

    def test_settings_name_the_push_to_talk_key(self):
        app = self.signed_in()
        self.stand_ins()
        app.settings.update(voice_mode="ptt")
        for key, wanted in (("f9", "F9"), ("f12", "F12"), ("", "F12"), ("f21", "F12, F21 does not work here")):
            app.settings["voice_ptt_key"] = key
            with self.subTest(key=key):
                self.assertIn(f"Voice activation: Push-to-talk ({wanted})\n", self.menu_text(app))
                self.assertIn(f"push-to-talk sends while you hold {wanted[:3].rstrip(',')}.", self.menu_text(app, "down", "down", "down"))
        app.settings["voice_ptt_key"] = "f9"
        self.assertIn("voice activation: hold F9 to talk", self.said(app.show_settings))
        app.settings["voice_ptt_key"] = "f21"
        self.assertIn("voice activation: hold F12 to talk (F21 does not work here)", self.said(app.show_settings))
        self.assertIn("push-to-talk: hold F12 to talk (F21 does not work here)", self.said(lambda: app.set_voice_mode("ptt")))
        self.assertEqual(self.on_disk()["voice_ptt_key"], "f21")

    def test_typing_a_key_that_does_not_exist_is_still_refused(self):
        app = self.signed_in()
        self.stand_ins()
        with self.assertRaisesRegex(ValueError, "unknown key"):
            app.voice_command("ptt f21", None)
        self.assertEqual(self.on_disk()["voice_ptt_key"], "f12")

    def test_other_settings_leave_the_echo_canceller_alone(self):
        app = self.signed_in()
        _hub, built = self.in_call(app)
        built.clear()
        self.menu(app, "down", "right", "escape")
        self.assertEqual(built, [])
        self.menu(app, *["down"] * 5, "right", "escape")
        self.assertEqual(len(built), 1)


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

    def test_volume_reaches_the_second_device(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        first, second = Path(tmp.name) / "first", Path(tmp.name) / "second"
        first.mkdir()
        self.server = harness.Server(state_dir=tmp.name).start()
        self.addCleanup(self.server.stop)
        one = self.device(first)
        one.signup()
        one.cmd("/voice open", "voice is always on")
        one.cmd("/friends", "FRIENDS")
        one.stop()
        shutil.copytree(first, second)

        one = self.sign_in(first)
        for percent in range(41, 61):
            one.send(f"/voice volume bob {percent}")
        one.wait("60%")
        time.sleep(2)
        one.proc.kill()  # nothing is sent on the way out
        one.proc.wait(5)
        two = self.sign_in(second)
        self.assertEqual(self.saved(second)["voice_volumes"], {"bob": 60})
        two.cmd("/voice volume bob 90", "90%")
        two.stop()  # leaving at once still sends it
        self.sign_in(first).stop()
        self.assertEqual(self.saved(first)["voice_volumes"], {"bob": 90})

    def test_held_arrow_key_does_not_lose_the_connection(self):
        """The directory hangs up after 500 commands in 10 seconds."""
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name) / "first"
        home.mkdir()
        self.server = harness.Server(state_dir=tmp.name).start()
        self.addCleanup(self.server.stop)
        one = self.device(home)
        one.signup()
        one.stop()
        keys = ("import wire; keys = iter(['down'] + ['right'] * 301 + ['escape']); "
                "wire.read_menu_key = lambda: next(keys)\n")
        with mock.patch.object(self, "SLOW", self.SLOW.replace("import wire; ", keys, 1)):
            one = self.sign_in(home)
        mark = one.mark()
        one.send("/settings")
        one.cmd("/friends", "FRIENDS", 60)  # answered by the directory
        self.assertNotIn("directory disconnected", "\n".join(one.lines[mark:]))
        self.assertTrue(self.saved(home)["do_not_disturb"])


if __name__ == "__main__":
    unittest.main()
