"""A fast peer-to-peer offer right after "accepted", and the bundled local server."""
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

# Test the checkout, not a wire installed in site-packages.
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import wire

KEY = b"k" * 32
ACCEPTED = {"type": "accepted", "name": "Ann", "public": "", "sign_public": "", "identity_signature": ""}
OFFER = {"type": "p2p_signal", "from": "ann", "id": "1" * 32, "kind": "offer", "sdp": "v=0"}


class Connector:
    """Records whether each signal would have been answered when it arrived."""
    def __init__(self, app):
        self.app, self.answered = app, []

    def handle_signal(self, sender, _packet):
        self.answered.append(self.app.p2p_allowed(sender))


class EarlyOfferTests(unittest.TestCase):
    def setUp(self):
        self.said = []
        patcher = mock.patch.object(wire, "say", lambda text="": self.said.append(str(text)))
        patcher.start()
        self.addCleanup(patcher.stop)
        self.app = wire.Wire()
        self.app.contacts = lambda: {"friends": [], "blocked": self.blocked, "identities": {}}
        self.app.verify_directory_peer = lambda *_: (KEY, KEY)
        self.app.p2p = Connector(self.app)
        self.blocked = []
        self.workers = []
        # The worst case for the race: the worker has not run at all yet.
        self.app.start_worker = lambda target, *args: self.workers.append((target, args))

    def receive(self, *packets):
        queue = list(packets)

        def recv(_sock):
            if queue:
                return queue.pop(0)
            self.app.closing.set()
            return {"type": "none"}
        with mock.patch.object(wire, "recv_frame", recv):
            self.app.server_loop(object())

    def test_offer_right_after_accepted_is_answered(self):
        self.receive(ACCEPTED, OFFER)
        self.assertEqual(self.app.p2p.answered, [True])

    def test_offer_without_accepted_is_not_answered(self):
        self.receive(OFFER)
        self.receive({"type": "waiting", "to": "ann"}, OFFER)
        self.assertEqual(self.app.p2p.answered, [False])

    def test_accepting_one_person_does_not_let_another_in(self):
        self.receive(ACCEPTED, dict(OFFER, **{"from": "mallory"}))
        self.assertEqual(self.app.p2p.answered, [False])

    def test_blocked_person_is_not_answered(self):
        self.blocked.append("ann")
        self.receive(ACCEPTED, OFFER)
        self.assertEqual((self.app.p2p.answered, self.workers), ([], []))

    def test_changed_key_is_refused_and_the_directory_stays(self):
        def refuse(*_):
            raise ValueError("SAFETY WARNING: Ann's identity key changed; connection refused")
        self.app.verify_directory_peer = refuse
        self.receive(ACCEPTED, OFFER, {"type": "waiting", "to": "carol"})
        self.assertEqual((self.app.p2p.answered, self.workers), ([False], []))
        self.assertIn("SAFETY WARNING", "\n".join(self.said))
        self.assertIn("waiting for carol to accept", self.said)

    def test_room_that_opened_before_the_worker_ran_is_not_a_timeout(self):
        self.receive(ACCEPTED, OFFER)
        self.app.closing.clear()
        self.app.p2p.offers_to = lambda _name: False
        self.app.p2p_expected.pop("ann")["event"].set()  # what p2p_ready does
        with mock.patch.object(wire, "P2P_CONNECT_SECONDS", 0.05):
            for target, args in self.workers:
                target(*args)
        self.assertNotIn("could not reach", "\n".join(self.said))
        self.assertEqual(self.app.p2p_expected, {})


class LocalServerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.config = Path(tmp.name) / "server.json"
        for patcher in (mock.patch.object(wire, "SERVER_CONFIG", self.config),
                        mock.patch.dict(os.environ)):
            patcher.start()
            self.addCleanup(patcher.stop)
        os.environ.pop("WIRE_LOCAL_DIRECTORY", None)
        os.environ.pop("WIRE_HOST", None)

    def use(self, host, port):
        self.config.write_text(json.dumps({"mode": "private", "host": host, "port": port}), encoding="utf-8")
        return wire.local_directory_requested()

    def test_own_server_on_another_port_starts_nothing(self):
        for host in ("127.0.0.1", "localhost"):
            self.assertFalse(self.use(host, 50123))

    def test_default_port_on_this_machine_still_works(self):
        self.assertTrue(self.use("localhost", 47666))
        self.assertFalse(self.use("192.168.1.50", 47666))

    def test_explicit_request_still_works(self):
        os.environ["WIRE_LOCAL_DIRECTORY"] = "1"
        self.assertTrue(self.use("127.0.0.1", 50123))

    def start(self):
        with mock.patch.object(wire.socket, "socket") as sock, mock.patch.object(wire.subprocess, "Popen") as popen, \
                mock.patch.object(wire.time, "sleep"):
            sock.return_value.connect.side_effect = ConnectionRefusedError
            return wire.ensure_local_directory(), popen

    def test_bundled_server_listens_on_this_machine_only(self):
        os.environ["WIRE_PORT"] = "1234"
        _, popen = self.start()
        env = popen.call_args.kwargs["env"]
        self.assertEqual((env["WIRE_HOST"], env["WIRE_PORT"]), ("127.0.0.1", "47666"))
        os.environ["WIRE_HOST"] = "0.0.0.0"
        self.assertEqual(self.start()[1].call_args.kwargs["env"]["WIRE_HOST"], "0.0.0.0")

    def test_running_server_is_left_alone(self):
        with mock.patch.object(wire.socket, "socket"), mock.patch.object(wire.subprocess, "Popen") as popen:
            self.assertIsNone(wire.ensure_local_directory())
        popen.assert_not_called()

    def test_wire_stops_the_server_it_started(self):
        server = mock.Mock()
        with mock.patch.object(wire, "local_directory_requested", return_value=True), \
                mock.patch.object(wire, "ensure_local_directory", return_value=server), \
                mock.patch.object(wire, "check_for_update"), \
                mock.patch.object(wire, "load_prompt_toolkit", return_value=False), \
                mock.patch.object(wire, "PromptSession", None), \
                mock.patch("builtins.input", side_effect=EOFError), mock.patch("builtins.print"), \
                mock.patch.object(sys, "argv", ["wire"]):
            wire.main()
        server.terminate.assert_called_once_with()


if __name__ == "__main__":
    unittest.main()
