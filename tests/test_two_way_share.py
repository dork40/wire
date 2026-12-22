"""Both people in a room can share their screens at the same time."""
import os
import sys
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import wire  # noqa: E402


class FakeShare:
    def __init__(self, *args, **kwargs):
        self.closed = False
        self.capture = None

    def call(self, coro):
        class Done:
            @staticmethod
            def result(timeout=None):
                return {"type": "offer", "sdp": "v=0"}
        if hasattr(coro, "close"):
            coro.close()
        return Done()

    async def offer(self):
        return {}

    def close(self):
        self.closed = True


class FakePeer:
    name = "bob"

    def __init__(self):
        self.sent = []

    def send_control(self, control):
        self.sent.append(control)


class TwoWayShareTests(unittest.TestCase):
    def setUp(self):
        self.app = wire.Wire()
        self.peer = FakePeer()
        self.app.peers = {"bob": self.peer}
        self.saved = wire.WebRTCShare, wire.say, wire.wayland_capture_available
        self.lines = []
        wire.WebRTCShare = FakeShare
        wire.say = self.lines.append
        wire.wayland_capture_available = lambda: True
        # an incoming share from bob is being watched
        self.incoming = FakeShare()
        self.app.webrtc_shares["a" * 32] = self.incoming
        self.app.share_peers["a" * 32] = "bob"

    def tearDown(self):
        wire.WebRTCShare, wire.say, wire.wayland_capture_available = self.saved

    def test_can_share_while_watching(self):
        self.app.start_share(self.peer, {"engine": "native", "quality": "manual", "monitor": 1})
        offers = [c for c in self.peer.sent if c["kind"] == "webrtc_offer"]
        self.assertEqual(len(offers), 1)
        self.assertEqual(len(self.app.outgoing_shares), 1)
        self.assertFalse(self.incoming.closed)
        with self.assertRaisesRegex(ValueError, "already sharing"):
            self.app.start_share(self.peer, {"engine": "native", "quality": "manual", "monitor": 1})

    def test_stop_ends_only_own_share(self):
        self.app.start_share(self.peer, {"engine": "native", "quality": "manual", "monitor": 1})
        own = next(iter(self.app.outgoing_shares))
        self.app.stop_screen_share()
        self.assertNotIn(own, self.app.webrtc_shares)
        self.assertIn("a" * 32, self.app.webrtc_shares)
        self.assertFalse(self.incoming.closed)
        stops = [c for c in self.peer.sent if c["kind"] == "webrtc_stop"]
        self.assertEqual([c["id"] for c in stops], [own])
        # with nothing of our own left, /share stop closes the watched share
        self.app.stop_screen_share()
        self.assertTrue(self.incoming.closed)
        self.assertEqual(self.app.webrtc_shares, {})

    def test_help_mentions_two_way(self):
        self.assertIn("Both people in a room can share at the same time", Path(wire.__file__).read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
