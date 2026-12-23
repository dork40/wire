"""Regression tests for bugs found by the laptop full test (job 7)."""
import json
import tempfile
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from cryptography.fernet import Fernet

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import wire
import wire_voice


class VoiceRateTests(unittest.TestCase):
    def test_rate_drops_to_zero_after_silence(self):
        # Mute / PTT release used to keep showing the last talk spurt's kbps.
        samples = [(10.0 + i * 0.02, 160) for i in range(100)]
        self.assertGreater(wire_voice.window_kbps(samples, 12.0), 40)
        self.assertEqual(wire_voice.window_kbps(samples, 20.0), 0.0)

    def test_remote_rx_kbps_uses_clock(self):
        remote = SimpleNamespace(rx_bytes=[(1.0, 100), (1.02, 100)])
        self.assertEqual(wire_voice.Remote.rx_kbps(remote, now=60.0), 0.0)


class VoiceDeviceTests(unittest.TestCase):
    DEVICES = [
        {"name": "HDMI", "max_input_channels": 0, "max_output_channels": 8},
        {"name": "jack", "max_input_channels": 2, "max_output_channels": 2},
        {"name": "pulse", "max_input_channels": 32, "max_output_channels": 32},
    ]

    def fake_sd(self, devices):
        return SimpleNamespace(query_devices=lambda *args: devices if not args else devices[args[0]])

    def test_saved_name_survives_index_shift(self):
        settings = {"voice_input": 2, "voice_input_name": "pulse"}
        shifted = [{"name": "new JACK client", "max_input_channels": 2, "max_output_channels": 2}] + self.DEVICES
        self.assertEqual(wire_voice.resolve_device(self.fake_sd(shifted), settings, "input"), 3)

    def test_missing_named_device_falls_back_to_default(self):
        settings = {"voice_output": 2, "voice_output_name": "USB headset"}
        self.assertIsNone(wire_voice.resolve_device(self.fake_sd(self.DEVICES), settings, "output"))

    def test_old_settings_without_name_keep_index(self):
        self.assertEqual(wire_voice.resolve_device(self.fake_sd(self.DEVICES), {"voice_input": 1}, "input"), 1)

    def test_set_device_by_name_stores_name(self):
        app = wire.Wire.__new__(wire.Wire)
        app.settings = {"voice_input": None}
        app.sync_settings = lambda: None
        with mock.patch.object(wire, "_sd", lambda: self.fake_sd(self.DEVICES)), mock.patch.object(wire, "save_settings"):
            app.set_voice_device("input", "pulse")
        self.assertEqual((app.settings["voice_input"], app.settings["voice_input_name"]), (2, "pulse"))


class SyncKeepsDeviceSettingsTests(unittest.TestCase):
    def test_remote_sync_does_not_replace_this_machines_devices(self):
        with tempfile.TemporaryDirectory() as folder:
            original = wire.SETTINGS_FILE
            try:
                wire.SETTINGS_FILE = Path(folder) / "settings.json"
                app = wire.Wire.__new__(wire.Wire)
                app.history_key = Fernet.generate_key()
                app.history_lock = threading.Lock()
                app.server = None
                app.history_path = lambda peer: Path(folder) / f"{peer}.wire"
                app.settings = wire.load_settings()
                app.settings.update(voice_input=4, voice_input_name="pulse", _sync_updated=1)
                remote = dict(app.settings, voice_input=9, voice_input_name="PC mic", notifications=False)
                blob = Fernet(app.history_key).encrypt(json.dumps({"updated": 5, "settings": remote}).encode()).decode()
                app.apply_sync_state({"settings": blob, "messages": [], "done": True})
                self.assertFalse(app.settings["notifications"])  # shared preference synced
                self.assertEqual((app.settings["voice_input"], app.settings["voice_input_name"]), (4, "pulse"))
            finally:
                wire.SETTINGS_FILE = original


class HelpAndCommandTests(unittest.TestCase):
    def test_help_lists_slash_forms_that_work_inside_a_room(self):
        text = wire.render_help()
        for command in ("/open <name>", "/friends", "/discover", "/friend add", "/block", "/logout"):
            self.assertIn(command, text)

    def test_ptt_message_names_the_configured_key(self):
        self.assertEqual(wire.ptt_key_label("f9"), "F9")
        self.assertEqual(wire.ptt_key_label(None), "F12")
        self.assertEqual(wire.ptt_key_label("ctrl_r"), "ctrl_r")

    def test_one_gigabyte_files_are_allowed(self):
        self.assertGreaterEqual(wire.MAX_FILE_BYTES, 1024 ** 3)


class WorkerErrorTests(unittest.TestCase):
    def test_worker_value_error_is_a_message_not_a_traceback(self):
        app = wire.Wire.__new__(wire.Wire)
        app.closing = threading.Event()
        app.background_threads = set()
        app.background_threads_lock = threading.Lock()

        def refuse():
            raise ValueError("SAFETY WARNING: bob's identity key changed; connection refused")

        with mock.patch.object(wire, "say") as said, mock.patch.object(wire, "report_background_failure") as report:
            app.start_worker(refuse).join(2)
        self.assertIn("SAFETY WARNING", said.call_args[0][0])
        report.assert_not_called()


class DirectoryReconnectTests(unittest.TestCase):
    def test_reconnects_with_backoff_after_a_drop(self):
        app = wire.Wire.__new__(wire.Wire)
        app.closing = threading.Event()
        app.name, app.server = "alice", None
        attempts = []

        def connect():
            attempts.append(time.monotonic())
            if len(attempts) < 3:
                raise ConnectionRefusedError("server restarting")
            app.server = object()

        app.connect_server = connect
        with mock.patch.object(wire, "say") as said:
            app.reconnect_directory(delays=(0.01,))
        self.assertEqual(len(attempts), 3)
        self.assertIn("directory reconnected", said.call_args[0][0])

    def test_identity_failure_stops_retrying(self):
        app = wire.Wire.__new__(wire.Wire)
        app.closing = threading.Event()
        app.name, app.server = "alice", None
        calls = []
        app.connect_server = lambda: (calls.append(1), (_ for _ in ()).throw(ValueError("directory identity changed")))
        with mock.patch.object(wire, "say"):
            app.reconnect_directory(delays=(0.01,))
        self.assertEqual(len(calls), 1)


class GroupOfflineDeliveryTests(unittest.TestCase):
    def make_app(self):
        app = wire.Wire.__new__(wire.Wire)
        app.closing = threading.Event()
        app.p2p_lock = threading.RLock()
        app.group_outbox, app.group_missed, app.group_senders = {}, {}, set()
        app.group_retrying = False
        app.background_threads = set()
        app.background_threads_lock = threading.Lock()
        return app

    def test_frames_for_offline_member_are_held_and_delivered_later(self):
        app = self.make_app()
        online = threading.Event()
        delivered = []
        peer = SimpleNamespace(send_control=delivered.append)

        def ensure_link(member):
            if not online.is_set():
                raise ConnectionError("could not reach carol peer-to-peer")
            return peer

        app.ensure_link = ensure_link
        member = {"name": "carol"}
        with mock.patch.object(wire, "GROUP_RETRY_SECONDS", 0.05):
            app.queue_group_frame(member, {"n": 1})
            app.queue_group_frame(member, {"n": 2})
            deadline = time.monotonic() + 2
            while sum(len(v) for v in app.group_missed.values()) < 2 and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual([f["n"] for _, f in app.group_missed["carol"]], [1, 2])
            online.set()
            deadline = time.monotonic() + 3
            while len(delivered) < 2 and time.monotonic() < deadline:
                time.sleep(0.02)
        app.closing.set()
        self.assertEqual([f["n"] for f in delivered], [1, 2])


class VoiceMeshTests(unittest.TestCase):
    def test_roster_from_call_partner_dials_missing_member_once(self):
        app = wire.Wire.__new__(wire.Wire)
        app.name = "bob"
        sent = []
        carol = SimpleNamespace(name="carol", sock=SimpleNamespace(closed=False), send_voice_frame=sent.append)
        alice = SimpleNamespace(name="alice")
        app.calls = {"alice": object()}
        app.peers, app.links = {"carol": carol}, {}
        app.voice_mesh_allowed, app.voice_mesh_hinted, app.calls_asked = set(), set(), {}
        app.join_voice_mesh(alice, ["alice", "bob", "carol"])
        self.assertEqual(sent, [{"kind": "offer", "codecs": ["opus"], "mesh": True}])
        self.assertIn("carol", app.voice_mesh_allowed)

    def test_higher_name_waits_and_unconnected_member_gets_a_hint(self):
        app = wire.Wire.__new__(wire.Wire)
        app.name = "carol"
        app.calls = {"alice": object()}
        app.peers, app.links = {}, {}
        app.voice_mesh_allowed, app.voice_mesh_hinted = set(), set()
        with mock.patch.object(wire, "say") as said:
            app.join_voice_mesh(SimpleNamespace(name="alice"), ["alice", "bob", "carol"])
        self.assertIn("/open bob", said.call_args[0][0])


class PhoneRunRegressionTests(unittest.TestCase):
    """Found by the phone + mobile-data run."""

    def _app(self):
        app = wire.Wire.__new__(wire.Wire)
        app.name, app.peers, app.received_ids = "ann", {}, {}
        app.webrtc_shares, app.viewing_shares, app.share_peers = {}, set(), {}
        app.share_viewers, app.share_viewer_stops = {}, {}
        return app

    def test_can_share_while_watching_their_share(self):
        app = self._app()
        app.webrtc_shares = {"a" * 32: object()}
        app.viewing_shares = {"a" * 32}
        started = []
        with mock.patch.object(wire, "wayland_capture_available", lambda: True):
            try:
                app.start_share(SimpleNamespace(name="bob"), {"res": (1280, 720), "fps": 30})
            except ValueError as exc:
                self.assertNotIn("already sharing", str(exc))
            except Exception:
                started.append(True)  # got past the guard into the real share setup
        app.viewing_shares = set()
        with mock.patch.object(wire, "wayland_capture_available", lambda: True):
            with self.assertRaisesRegex(ValueError, "already sharing"):
                app.start_share(SimpleNamespace(name="bob"), {"res": (1280, 720), "fps": 30})

    def _both_ways(self):
        app = self._app()
        sent = []
        app.peers = {"bob": SimpleNamespace(name="Bob", send_control=sent.append)}
        mine, theirs = mock.Mock(), mock.Mock()
        app.webrtc_shares = {"a" * 32: mine, "b" * 32: theirs}
        app.viewing_shares = {"b" * 32}
        app.share_peers = {"a" * 32: "Bob", "b" * 32: "Bob"}
        return app, sent, mine, theirs

    def test_stop_ends_only_your_own_share(self):
        app, sent, mine, theirs = self._both_ways()
        with mock.patch.object(wire, "say") as said:
            app.stop_screen_share()
            self.assertEqual(sent, [{"kind": "webrtc_stop", "id": "a" * 32}])
            mine.close.assert_called_once_with()
            theirs.close.assert_not_called()
            self.assertEqual(list(app.webrtc_shares), ["b" * 32])
            self.assertIn("still watching", said.call_args[0][0])
            app.stop_screen_share()  # only watching now: closes the viewer
        theirs.close.assert_called_once_with()
        self.assertEqual(sent[-1], {"kind": "webrtc_stop", "id": "b" * 32})
        self.assertEqual(app.webrtc_shares, {})

    def test_a_share_whose_viewer_vanished_does_not_block_the_next_one(self):
        app, _, mine, theirs = self._both_ways()
        app.start_worker = lambda target, *args: target(*args)
        with mock.patch.object(wire, "say"):
            app.own_share_state("a" * 32, "connected")
            self.assertIn("a" * 32, app.webrtc_shares)
            app.own_share_state("a" * 32, "closed")
            self.assertEqual(list(app.webrtc_shares), ["b" * 32])
            app.own_share_state("a" * 32, "closed")  # closing it says so once more
        mine.close.assert_called_once_with()
        theirs.close.assert_not_called()

    def test_an_unanswered_offer_goes_with_the_room(self):
        app, _, mine, theirs = self._both_ways()
        mine.stats.state = "connected"
        with mock.patch.object(wire, "say"):
            app.drop_unanswered_shares(app.peers["bob"])
            mine.close.assert_not_called()
            mine.stats.state = "new"
            app.drop_unanswered_shares(app.peers["bob"])
        mine.close.assert_called_once_with()
        theirs.close.assert_not_called()

    def test_a_resent_message_is_shown_once_but_answered_again(self):
        app = self._app()
        app.record_history, app.notifications_allowed = mock.Mock(), lambda: False
        app.read_history = lambda name: [{"id": "1" * 32, "from": "Bob"}]
        app.render_record = lambda record: record["text"]
        answers = []
        peer = SimpleNamespace(name="Bob", send_control=answers.append,
                               aead=SimpleNamespace(decrypt=lambda nonce, data, aad: data))
        with mock.patch.object(wire, "say") as said, mock.patch.object(wire, "redraw_prompt"):
            for message_id in ("1" * 32, "2" * 32, "2" * 32):  # the first came before a restart
                app.handle_authenticated_message(peer, {"type": "msg", "id": message_id, "nonce": wire.b64(b"n"), "data": wire.b64(b"hi")})
        self.assertEqual(said.call_count, 1)
        self.assertEqual(app.record_history.call_count, 1)
        self.assertEqual([a["id"][0] for a in answers], ["1", "2", "2"])


if __name__ == "__main__":
    unittest.main()
