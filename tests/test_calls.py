"""Push-to-talk keys as pynput reports them, and calls that cannot start. No sound, no real keyboard."""
import base64
import json
import os
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
sys.path.insert(0, os.path.dirname(__file__))
import harness  # noqa: E402
import wire  # noqa: E402

ENGINE = wire.wire_voice.VoiceEngine
WINDOWS = sys.platform == "win32"
# name: (X keycode, X keysyms without and with Shift, Windows key code)
KEYS = {
    "a": (38, (0x61, 0x41), 0x41),
    "b": (56, (0x62, 0x42), 0x42),
    "1": (10, (0x31, 0x21), 0x31),
    "tab": (23, (0xFF09, 0xFE20), 0x09),
    "f12": (96, (0xFFC9, 0xFFC9), 0x7B),
    "end": (115, (0xFF57, 0xFF57), 0x23),
    "keypad 1": (87, (0xFF9C, 0xFFB1), 0x61),
    "num_lock": (77, (0xFF7F, 0xFF7F), 0x90),
    "caps_lock": (66, (0xFFE5, 0xFFE5), 0x14),
    "shift": (50, (0xFFE1, 0xFFE1), 0xA0),
    "ctrl": (37, (0xFFE3, 0xFFE3), 0xA2),
}


class Display:
    """As much of an X display as pynput needs to name a key."""

    def __init__(self, *_args, **_more):
        pass

    def keycode_to_keysym(self, keycode, index):
        return next((syms[index] for code, syms, _vk in KEYS.values() if code == keycode and index < 2), 0)

    def keysym_to_keycode(self, keysym):
        return next((code for code, syms, _vk in KEYS.values() if keysym in syms), 0)

    def get_modifier_mapping(self):
        return [[50], [66], [37], [], [77], [], [], []]

    def close(self):
        pass


class Keyboard:
    """Feeds system key events to the real pynput listener of a hub."""

    def __init__(self, hub):
        self.listener, self.down, self.locks = hub.listener, set(), 0
        if WINDOWS:
            self.listener._translator._modifier_state = lambda: ("shift" in self.down, "ctrl" in self.down, False)

    def key(self, name, down):
        code, _syms, vk = KEYS[name]
        if WINDOWS:
            (self.down.add if down else self.down.discard)(name)  # pynput asks for the state after the event
            self.listener._process(0x100 if down else 0x101, vk)
            return
        state = ("shift" in self.down) | ("ctrl" in self.down) << 2 | self.locks
        self.listener._handle_message(Display(), types.SimpleNamespace(type=2 if down else 3, detail=code, state=state), False)
        (self.down.add if down else self.down.discard)(name)
        if down:
            self.locks ^= {"caps_lock": 2, "num_lock": 16}.get(name, 0)


class Voice(unittest.TestCase):
    def patch(self, *patchers):
        for patcher in patchers:
            patcher.start()
            self.addCleanup(patcher.stop)

    def stand_ins(self, keyboard):
        self.patch(
            mock.patch.object(wire, "_AUDIO_MODULES", (object(), keyboard)),
            mock.patch.object(wire, "voice_processor_factory", lambda _settings: lambda: mock.Mock(stream_delay_ms=40)),
            mock.patch.object(wire.wire_voice, "VoiceEngine", lambda *args, sd, **more: ENGINE(*args, sd=None, **more)),
            mock.patch.dict(sys.modules, pywebrtc_audio=mock.Mock()))


@unittest.skipIf(sys.platform == "darwin", "key events of Linux and Windows")
class PushToTalkTests(Voice):
    def setUp(self):
        self.patch(mock.patch.dict(sys.modules))  # the stand-in display stays in this test
        if not WINDOWS:
            for name in [name for name in sys.modules if name.split(".")[0] == "pynput"]:
                del sys.modules[name]
            self.patch(mock.patch("Xlib.display.Display", Display), mock.patch.dict(os.environ, PYNPUT_BACKEND="xorg"))
        from pynput import keyboard
        for name in ("start", "stop"):  # events only come from the test
            self.patch(mock.patch.object(keyboard.Listener, name, lambda _listener: None))
        self.stand_ins(keyboard)

    def talking(self, ptt, *events):
        """Whether the microphone is on after each event, '+a' down and '-a' up."""
        hub = wire.VoiceHub({**wire.parse_settings({}), "voice_mode": "ptt", "voice_ptt_key": ptt}, None)
        try:
            keyboard, seen = Keyboard(hub), []
            for event in events:
                keyboard.key(event[1:], event[0] == "+")
                seen.append(hub.engine.transmitting())
            return seen
        finally:
            hub.close()

    def test_letting_go_always_turns_the_microphone_off(self):
        for ptt in ("a", "1", "tab", "f12"):
            for other in ("shift", "ctrl", "caps_lock"):
                on, off = f"+{ptt}", f"-{ptt}"
                with self.subTest(ptt=ptt, other=other):
                    self.assertEqual(self.talking(ptt, on, off), [True, False])
                    self.assertEqual(self.talking(ptt, on, f"+{other}", off, f"-{other}"), [True, True, False, False])
                    self.assertEqual(self.talking(ptt, on, f"+{other}", f"-{other}", off), [True, True, True, False])
                    self.assertEqual(self.talking(ptt, f"+{other}", on, off, f"-{other}"), [False, True, False, False])
                    self.assertEqual(self.talking(ptt, f"+{other}", on, f"-{other}", off), [False, True, True, False])

    def test_key_repeat_while_shift_is_held(self):
        self.assertEqual(self.talking("a", "+a", "+shift", "+a", "+a", "-a", "-shift"), [True] * 4 + [False] * 2)

    def test_shifted_symbol(self):
        """'!' needs Shift to start, but the microphone goes off with the key itself."""
        self.assertEqual(self.talking("!", "+1", "-1"), [False, False])
        self.assertEqual(self.talking("!", "+shift", "+1", "-shift", "+1", "-1"), [False, True, True, True, False])

    def test_other_keys_do_nothing(self):
        self.assertEqual(self.talking("a", "+b", "-b", "+shift", "+1", "-1", "-shift"), [False] * 6)
        self.assertEqual(self.talking("a", "+a", "+b", "-b", "+shift", "-shift", "-a"), [True] * 5 + [False])

    @unittest.skipIf(WINDOWS, "pynput does not name keypad digits there")
    def test_keypad(self):
        self.assertEqual(self.talking("1", "+num_lock", "+keypad 1", "+num_lock", "-keypad 1"), [False, True, True, False])
        self.assertEqual(self.talking("end", "+num_lock", "+keypad 1", "-keypad 1"), [False] * 3)

    def test_changing_the_key_while_the_old_one_is_held(self):
        settings = {**wire.parse_settings({}), "voice_mode": "ptt", "voice_ptt_key": "a"}
        hub = wire.VoiceHub(settings, None)
        self.addCleanup(hub.close)
        keyboard = Keyboard(hub)
        keyboard.key("a", True)
        settings["voice_ptt_key"] = "b"
        hub.apply_settings()
        self.assertFalse(hub.engine.transmitting())
        keyboard.key("b", True)
        keyboard.key("a", False)
        self.assertTrue(hub.engine.transmitting())
        keyboard.key("b", False)
        self.assertFalse(hub.engine.transmitting())


class NoSound(Exception):
    """PortAudioError is a plain Exception too."""


class Line:
    """Two real clients' call handling, joined without a network."""
    accept_nonce = staticmethod(lambda _packet: True)

    def __init__(self, name, here):
        self.name, self.here, self.there, self.sent = name, here, None, []
        self.aead = types.SimpleNamespace(decrypt=lambda _nonce, data, _aad: data)

    def send_voice_frame(self, frame):
        self.sent.append(frame["kind"])
        data = base64.b64encode(json.dumps(frame).encode()).decode()
        self.there.here.handle_message(self.there, {"type": "voice", "nonce": "", "data": data})

    send_audio = mock.Mock()


class UnansweredCallTests(Voice):
    def setUp(self):
        self.stand_ins(mock.Mock(Listener=mock.Mock))
        self.said = []
        self.patch(mock.patch.object(wire, "say", self.said.append))
        self.apps = {}
        for name in ("ann", "bob"):
            app = self.apps[name] = wire.Wire.__new__(wire.Wire)
            app.name, app.settings, app.voice_hub = name, wire.parse_settings({}), None
            app.calls, app.peers, app.links = {}, {}, {}
            app.refresh_typing_status = lambda: None
            for group in ("call_requests", "calls_asked", "calls_missed", "opus_peers", "voice_mesh_allowed", "voice_mesh_hinted"):
                setattr(app, group, set())
        self.ann, self.bob = self.apps["ann"], self.apps["bob"]
        self.to_bob, self.to_ann = Line("bob", self.ann), Line("ann", self.bob)
        self.to_bob.there, self.to_ann.there = self.to_ann, self.to_bob
        self.addCleanup(lambda: [app.voice_hub.close() for app in self.apps.values() if app.voice_hub])

    def broken(self, error=NoSound("no default input device")):
        return mock.patch.object(wire.wire_voice, "VoiceEngine", side_effect=error)

    def test_answering_works_as_before(self):
        self.ann.request_call(self.to_bob)
        self.bob.accept_call(self.to_ann)
        self.assertEqual((set(self.ann.calls), set(self.bob.calls)), ({"bob"}, {"ann"}))
        self.assertEqual((self.to_bob.sent, self.to_ann.sent), (["offer"], ["accept"]))

    def test_caller_is_told_and_the_request_stays(self):
        self.ann.request_call(self.to_bob)
        with self.broken(), self.assertRaisesRegex(ValueError, "no default input device.*/acceptcall ann"):
            self.bob.accept_call(self.to_ann)
        self.assertEqual(self.to_ann.sent, ["end"])  # every Wire knows this one
        self.assertIn("\nbob did not take the call", self.said)
        self.assertEqual((self.ann.calls, self.bob.calls, self.bob.voice_hub), ({}, {}, None))

        with self.broken(), self.assertRaisesRegex(ValueError, "no default input device"):
            self.bob.accept_call(self.to_ann)  # still broken: ann is not rung for nothing
        self.assertEqual(self.to_ann.sent, ["end"])

        self.bob.accept_call(self.to_ann)  # ann no longer waits, so she is asked
        self.assertEqual((self.to_ann.sent, self.ann.calls), (["end", "offer"], {}))
        self.ann.accept_call(self.to_bob)
        self.assertEqual((set(self.ann.calls), set(self.bob.calls)), ({"bob"}, {"ann"}))

    def test_missing_voice_package(self):
        self.ann.request_call(self.to_bob)
        with mock.patch.object(wire, "_AUDIO_MODULES", (None, None)), self.assertRaisesRegex(ValueError, "not installed"):
            self.bob.accept_call(self.to_ann)
        self.assertEqual((self.to_ann.sent, self.bob.call_requests), (["end"], {"ann"}))

    def test_a_second_call_is_answered_normally(self):
        self.ann.request_call(self.to_bob)
        with self.broken(), self.assertRaises(ValueError):
            self.bob.accept_call(self.to_ann)
        self.ann.request_call(self.to_bob)
        self.bob.accept_call(self.to_ann)
        self.assertEqual((self.to_ann.sent, set(self.ann.calls)), (["end", "accept"], {"bob"}))

    def test_caller_without_sound_ends_the_call_for_both(self):
        self.ann.request_call(self.to_bob)
        with mock.patch.object(self.ann, "open_voice", side_effect=ValueError("no speaker")):
            self.bob.accept_call(self.to_ann)
        self.assertEqual((self.ann.calls, self.bob.calls, self.bob.voice_hub), ({}, {}, None))
        self.assertTrue(any("no speaker" in line for line in self.said))

    def test_nobody_turns_on_a_microphone_without_being_called(self):
        self.to_ann.send_voice_frame({"kind": "accept", "codecs": ["opus"]})
        self.assertEqual((self.ann.calls, self.ann.voice_hub), ({}, None))
        self.ann.request_call(self.to_bob)
        self.ann.end_call(self.to_bob)  # changed her mind
        self.to_ann.send_voice_frame({"kind": "accept", "codecs": ["opus"]})
        self.assertEqual((self.ann.calls, self.ann.voice_hub), ({}, None))

    def test_failed_start_leaves_no_microphone_open(self):
        opened = []

        class Stream:
            latency, active = 0.0, True

            def __init__(self, **_options):
                opened.append(self)
                self.open = True

            def start(self):
                pass

            def close(self):
                self.open = False

            abort = close

        class Sound:
            RawInputStream = Stream
            RawOutputStream = mock.Mock(side_effect=NoSound("no speaker"))

        before = threading.active_count()
        with self.assertRaises(NoSound):
            ENGINE({}, mock.Mock, sd=Sound, notify=lambda _text: None)
        self.assertEqual([stream.open for stream in opened], [False])
        self.assertEqual(threading.active_count(), before)


@unittest.skipIf(os.name == "nt", "passwords cannot be typed through a pipe on Windows")
class RealClientsTests(unittest.TestCase):
    """A real server and two real clients; the one who answers has no sound device."""
    CLIENT = """
import os, sys, types
sys.path.insert(0, {root!r})
from unittest import mock
import wire
class Stream:
    latency, active = 0.0, True
    def __init__(self, **options):
        if os.path.exists({silent!r}): raise Exception("Error querying device -1")
    start = abort = close = lambda self: None
sys.modules["pywebrtc_audio"] = mock.Mock()
wire.voice_processor_factory = lambda settings: lambda: mock.Mock(stream_delay_ms=40)
wire._AUDIO_MODULES = (types.SimpleNamespace(RawInputStream=Stream, RawOutputStream=Stream, _terminate=int, _initialize=int),
                       mock.Mock(Listener=mock.Mock))
sys.argv = ["wire"]
wire.main()
"""

    def test_call_to_someone_without_a_sound_device(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        server = harness.Server(state_dir=tmp.name).start()
        self.addCleanup(server.stop)
        clients = []
        for name in ("callann", "callbob"):
            home = Path(tmp.name) / name
            home.mkdir()
            client = harness.Client(name, server, home=home)
            client.command = [harness.PY, "-c", self.CLIENT.format(root=str(harness.ROOT), silent=str(home / "silent"))]
            self.addCleanup(client.stop)
            client.start().signup()
            clients.append(client)
        ann, bob = clients
        ann.cmd("/friend add callbob", "friend request sent")
        bob.cmd("/friend accept callann", "friends with")
        ann.send("/open callbob")
        bob.wait("wants to open a room", 60)
        bob.cmd("/accept callann", "room open", 60)
        ann.wait("room open", 60)

        silent = Path(tmp.name) / "callbob" / "silent"
        silent.touch()
        ann.cmd("/call", "waiting for them")
        bob.wait("/acceptcall callann")
        mark = ann.mark()
        bob.cmd("/acceptcall callann", "Error querying device")
        ann.wait("callbob did not take the call", since=mark)
        bob.cmd("/friends", "FRIENDS")  # Wire used to exit here
        silent.unlink()
        bob.cmd("/acceptcall callann", "calling callann")
        ann.wait("/acceptcall callbob", since=mark)
        ann.cmd("/acceptcall callbob", "voice call connected with callbob")
        bob.wait("voice call connected with callann")


if __name__ == "__main__":
    unittest.main()
