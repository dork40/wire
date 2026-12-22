import asyncio
import unittest
from unittest import mock

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import wire_p2p
from aiortc.rtcsctptransport import RTCSctpTransport


class FakeTransport:
    """Only the attributes the delayed-SACK wrapper touches."""

    def __init__(self, loop):
        self._loop = loop
        self._sack_needed = False
        self._sack_misordered = set()
        self._sack_duplicates = []
        self.sent = 0


class DelayedSackTests(unittest.TestCase):
    def setUp(self):
        self.original = wire_p2p._ORIGINAL_SEND_SACK

        async def fake_send(transport):
            transport.sent += 1
            transport._sack_needed = False
        wire_p2p._ORIGINAL_SEND_SACK = fake_send
        self.loop = asyncio.new_event_loop()
        self.transport = FakeTransport(self.loop)

    def tearDown(self):
        wire_p2p._ORIGINAL_SEND_SACK = self.original
        self.loop.close()

    def receive(self, transport):
        transport._sack_needed = True
        transport._wire_in_data = True
        try:
            self.loop.run_until_complete(RTCSctpTransport._send_sack(transport))
        finally:
            transport._wire_in_data = False

    def test_patch_is_installed(self):
        self.assertTrue(RTCSctpTransport._wire_delayed_sack)

    def test_one_sack_per_two_packets(self):
        # A slow machine must not reach the delay between two packets.
        with mock.patch.object(wire_p2p, "SACK_DELAY", 60):
            for _ in range(6):
                self.receive(self.transport)
        self.assertEqual(self.transport.sent, 3)

    def test_lone_packet_is_acked_after_short_delay(self):
        self.receive(self.transport)
        self.assertEqual(self.transport.sent, 0)
        self.loop.run_until_complete(asyncio.sleep(wire_p2p.SACK_DELAY * 3))
        self.assertEqual(self.transport.sent, 1)

    def test_gaps_and_duplicates_ack_immediately(self):
        self.transport._sack_misordered.add(5)
        self.receive(self.transport)
        self.assertEqual(self.transport.sent, 1)
        self.transport._sack_misordered.clear()
        self.transport._sack_duplicates.append(4)
        self.receive(self.transport)
        self.assertEqual(self.transport.sent, 2)

    def test_non_data_paths_are_not_delayed(self):
        self.transport._sack_needed = True
        self.loop.run_until_complete(RTCSctpTransport._send_sack(self.transport))
        self.assertEqual(self.transport.sent, 1)


if __name__ == "__main__":
    unittest.main()
