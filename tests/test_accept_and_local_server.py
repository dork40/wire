"""A fast peer-to-peer offer right after "accepted", and the bundled local server."""
import json
import multiprocessing
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

# Test the checkout, not a wire installed in site-packages.
sys.path.insert(0, os.path.dirname(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import harness
import psutil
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
        self.app.server_send = lambda _packet: None
        self.app.ask_room("ann", {"type": "open", "to": "ann"})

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


class SharedLocalServerTests(unittest.TestCase):
    """Several wires on one machine, with real servers on a free port."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.port = harness.free_port()
        for patcher in (mock.patch.object(wire, "DATA", self.root / "wire"),
                        mock.patch.object(wire, "DEFAULT_DIRECTORY_PORT", self.port),
                        mock.patch.dict(os.environ, {"WIRE_STATE": str(self.root / "state")})):
            patcher.start()
            self.addCleanup(patcher.stop)
        os.environ.pop("WIRE_HOST", None)

    def wire(self):
        one = wire.LocalDirectory()
        self.addCleanup(one.stop)
        one.ensure(starting=True)
        return one

    def listening(self):
        with socket.socket() as probe:
            probe.settimeout(1)
            return probe.connect_ex(("127.0.0.1", self.port)) == 0

    def wait_until_listening(self):
        deadline = time.time() + 15
        while not self.listening():
            self.assertLess(time.time(), deadline, "the local server did not start")
            time.sleep(0.05)

    def three(self):
        first = self.wire()
        self.wait_until_listening()
        return first, self.wire(), self.wire()

    def test_the_server_lives_until_the_last_wire_has_gone(self):
        first, second, third = self.three()
        self.assertEqual((first.server is None, second.server, third.server), (False, None, None))
        first.stop()
        self.assertFalse(self.listening())
        second.ensure()
        self.assertTrue(self.listening())
        third.ensure()
        self.assertIsNone(third.server)
        second.stop()
        third.ensure()
        self.assertTrue(self.listening())
        third.stop()
        self.assertFalse(self.listening())

    def test_a_wire_that_did_not_start_it_leaves_it_running(self):
        _first, second, _third = self.three()
        second.stop()
        self.assertTrue(self.listening())

    def test_only_one_of_the_others_starts_it_again(self):
        first, *others = self.three()
        first.stop()
        workers = [threading.Thread(target=one.ensure) for one in others]
        for worker in workers:
            worker.start()
        for worker in workers:
            worker.join(20)
        self.assertEqual(sum(one.server is not None for one in others), 1)

    def test_nothing_is_started_once_wire_is_closing(self):
        first, second, _third = self.three()
        first.stop()
        second.stop()
        second.ensure()
        self.assertFalse(self.listening())

    def test_a_server_the_user_runs_is_not_replaced(self):
        own = socket.create_server(("127.0.0.1", self.port))
        one = self.wire()
        one.ensure()
        own.close()
        one.ensure()  # it is being restarted, say
        self.assertIsNone(one.server)
        self.assertFalse(self.listening())

    def test_only_a_sign_in_to_this_machine_starts_it(self):
        app = wire.Wire()
        app.require_login = lambda: None
        local = mock.Mock()
        with mock.patch.object(wire, "LOCAL_DIRECTORY", local), \
                mock.patch.object(wire, "open_directory_socket", side_effect=ConnectionRefusedError):
            for host, port, calls in (("example.org", self.port, 0), ("localhost", self.port + 1, 0), ("localhost", self.port, 1)):
                with self.assertRaises(ConnectionRefusedError):
                    app.connect_server(host, port)
                self.assertEqual(local.ensure.call_count, calls)

    def wire_process(self):
        """A real wire that has started the server, and that server."""
        home = self.root / "home"
        one = harness.Client("killed", self, home=home, env={"WIRE_LOCAL_DIRECTORY": "1", "LOCALAPPDATA": str(home)})
        home.mkdir(exist_ok=True)
        one.command = [harness.PY, "-c", f"import sys; sys.path.insert(0, {str(harness.ROOT)!r}); import wire; "
                                         "from pathlib import Path; "
                                         f"wire.DATA = Path({str(wire.DATA)!r}); "
                                         f"wire.DEFAULT_DIRECTORY_PORT = {self.port}; sys.argv = ['wire']; wire.main()"]
        self.addCleanup(one.stop)
        one.start()
        one.wait("type /help")
        self.wait_until_listening()
        servers = [child for child in psutil.Process(one.proc.pid).children(recursive=True)
                   if any("wire-server.py" in part for part in child.cmdline())]
        self.assertTrue(servers)
        for server in servers:
            self.addCleanup(self.kill, server)
        return one, servers

    @staticmethod
    def kill(process):
        try:
            process.kill()
        except psutil.NoSuchProcess:
            pass

    def test_a_killed_wire_does_not_leave_its_server_behind(self):
        for how in ("kill", "terminate"):
            with self.subTest(how):
                one, servers = self.wire_process()
                getattr(one.proc, how)()
                one.proc.wait(10)
                _gone, left = psutil.wait_procs(servers, timeout=10)
                for server in left:
                    server.kill()
                self.assertEqual(left, [])
                self.assertFalse(self.listening())

    def test_another_wire_takes_over_from_a_killed_one(self):
        one, servers = self.wire_process()
        other = self.wire()
        self.assertEqual((other.server, other.shared), (None, True))
        one.proc.kill()
        one.proc.wait(10)
        self.assertEqual(psutil.wait_procs(servers, timeout=10)[1], [])
        other.ensure()
        self.assertIsNotNone(other.server)
        self.assertTrue(self.listening())

    @unittest.skipUnless(hasattr(os, "fork"), "nothing is forked on Windows")
    def test_a_viewer_window_does_not_keep_the_server_running(self):
        """Forked children get a copy of everything wire has open."""
        one = self.wire()
        self.wait_until_listening()
        with mock.patch.object(wire, "LOCAL_DIRECTORY", one):
            child = multiprocessing.get_context("fork").Process(target=time.sleep, args=(60,), daemon=True)
            child.start()
        self.addCleanup(child.join)
        self.addCleanup(child.kill)
        one.server.stdin.close()  # all that is left of a killed wire
        self.assertEqual(one.server.wait(10), 0)

    @unittest.skipIf(os.name == "nt", "passwords cannot be typed through a pipe on Windows")
    def test_two_real_wires(self):
        data = self.root / "home" / "data" / "wire"
        data.mkdir(parents=True)
        (data / "server.json").write_text(json.dumps({"mode": "private", "host": "localhost", "port": self.port}))
        clients = []
        for name in ("sharedann", "sharedbob"):
            one = harness.Client(name, self, home=self.root / "home")
            one.command = [harness.PY, "-c", f"import sys; sys.path.insert(0, {str(harness.ROOT)!r}); import wire; "
                                             f"wire.DEFAULT_DIRECTORY_PORT = {self.port}; sys.argv = ['wire']; wire.main()"]
            one.private = lambda one=one: one.wait("type /help")
            self.addCleanup(one.stop)
            one.start()
            one.private()
            self.wait_until_listening()
            one.signup()
            clients.append(one)
        ann, bob = clients
        since = bob.mark()
        ann.stop()
        bob.wait("directory reconnected", 40, since)
        bob.cmd("/friends", "FRIENDS")
        if sys.platform == "linux":
            shown = subprocess.run(["ss", "-Hltn", f"sport = :{self.port}"], capture_output=True, text=True).stdout
            self.assertEqual([line.split()[3] for line in shown.splitlines()], [f"127.0.0.1:{self.port}"])
        bob.stop()
        self.assertFalse(self.listening())


if __name__ == "__main__":
    unittest.main()
