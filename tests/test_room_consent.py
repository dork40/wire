"""A room opens only with someone you asked with /open or answered with /accept."""
import os
import socket
import sys
import threading
import unittest
from unittest import mock

# Test the checkout, not a wire installed in site-packages.
sys.path.insert(0, os.path.dirname(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

import test_p2p  # noqa: E402
import wire  # noqa: E402

KEY = b"k" * 32


def accepted(name):
    return {"type": "accepted", "name": name, "public": "", "sign_public": "", "identity_signature": ""}


def error(message):
    return {"type": "error", "message": message}


class RoomConsentTests(unittest.TestCase):
    def setUp(self):
        self.said, self.opened, self.blocked = [], [], []
        for name, value in (("say", lambda text="": self.said.append(str(text))), ("redraw_prompt", lambda: None),
                            ("restart_blank_prompt_after_background_output", lambda: None)):
            patcher = mock.patch.object(wire, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.app = wire.Wire()
        self.app.name = "bob"
        self.app.contacts = lambda: {"friends": [], "blocked": self.blocked, "identities": {}}
        self.app.save_contacts = lambda _contacts: None
        self.app.show_history = lambda _name: None
        self.app.verify_directory_peer = lambda *_: (KEY, KEY)
        self.app.server_send = lambda _packet: None
        self.app.require_login = lambda: None
        self.app.start_worker = lambda target, *args: self.opened.append((target.__name__, *args[:1]))

    def receive(self, *packets, lost=False):
        """What the directory sends, in this order. Then the connection is lost or just quiet."""
        queue = list(packets)

        def recv(_sock):
            if queue:
                return queue.pop(0)
            if lost:
                raise ConnectionError()
            self.app.closing.set()
            return {"type": "none"}
        self.app.server = object()
        with mock.patch.object(wire, "recv_frame", recv):
            self.app.server_loop(self.app.server)
        self.app.closing.clear()
        self.opened = [item for item in self.opened if item[0] != "reconnect_directory"]

    def open(self, name):
        self.app.ask_room(name, {"type": "open", "to": name})

    def accept(self, name):
        self.app.ask_room(name, {"type": "accept", "from": name})

    def connect(self, name):
        """The room is there."""
        self.app.p2p_expected.pop(name.lower(), None)
        self.app.attach(wire.Peer(name, None, KEY, KEY))

    def check(self, *names):
        self.assertEqual([name for _worker, name in self.opened], list(names))

    def test_a_room_nobody_asked_for_is_ignored(self):
        self.receive(accepted("Ann"))
        self.check()
        self.assertFalse(self.app.p2p_allowed("ann"))
        self.assertEqual(len(self.said), 1)
        self.assertIn("ignored room from Ann", self.said[0])

    def test_open_lets_that_person_in(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        self.check("Ann")
        self.assertTrue(self.app.p2p_allowed("ann"))

    def test_accept_lets_that_person_in(self):
        self.accept("Ann")
        self.receive(accepted("Ann"))
        self.check("Ann")

    def test_asking_one_person_does_not_let_another_in(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Cat"))
        self.check()

    def test_a_request_alone_is_not_an_answer(self):
        self.receive({"type": "request", "from": "Ann", "public": "", "sign_public": "", "identity_signature": ""}, accepted("Ann"))
        self.check()

    def test_writing_on_elsewhere_does_not_take_the_question_back(self):
        self.open("ann")
        self.app.room_wanted = ""  # what typing in another room does
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        self.check("Ann")

    def test_two_people_asked_at_once(self):
        self.open("ann")
        self.open("cat")
        self.receive({"type": "waiting", "to": "Ann"}, {"type": "waiting", "to": "Cat"}, accepted("Ann"), accepted("Cat"))
        self.check("Ann", "Cat")

    def test_both_sides_asked_and_both_accepted(self):
        self.open("ann")
        self.accept("ann")
        self.receive(accepted("Ann"), accepted("Ann"))
        self.check("Ann", "Ann")

    def test_a_try_that_failed_can_be_repeated_by_either_side(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        with mock.patch.object(wire, "P2P_CONNECT_SECONDS", 0.01), mock.patch.object(wire, "P2P_RING_SECONDS", 0.01):
            self.app.open_p2p_room("Ann", self.app.p2p_expected["ann"]["event"], self.app.room_ask)
        self.assertIn("could not reach Ann", self.said[-1])
        self.receive(accepted("Ann"))  # ann typed /accept again
        self.check("Ann", "Ann")

    def test_an_open_room_uses_up_the_question(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        self.connect("Ann")
        self.app.peers.clear()  # ann left later
        self.receive(accepted("Ann"))
        self.check("Ann")

    def test_an_open_room_answers_their_question_too(self):
        """Both had asked. /accept after the room is open would only wait for somebody who is already here."""
        self.open("ann")
        self.receive({"type": "request", "from": "Ann", "public": "", "sign_public": "", "identity_signature": ""}, accepted("Ann"))
        self.assertIn("ann", self.app.requests)
        self.connect("Ann")
        self.assertNotIn("ann", self.app.requests)

    def test_a_question_asked_while_the_first_try_runs_stays(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        self.open("ann")
        self.connect("Ann")  # the first try worked after all
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        self.check("Ann", "Ann")

    def test_a_group_connection_to_the_same_person_becomes_the_room_only_when_asked(self):
        link = wire.Peer("Ann", mock.Mock(closed=False), KEY, KEY)
        self.app.links["ann"] = link
        self.receive(accepted("Ann"))
        self.assertEqual((self.opened, self.app.links), ([], {"ann": link}))
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, accepted("Ann"))
        self.assertEqual((self.opened, self.app.links), ([("attach", link)], {}))

    def test_a_question_that_could_not_be_asked_does_not_count(self):
        for ask, message in ((self.open, "user is offline or does not exist"), (self.accept, "requester is no longer online")):
            with self.subTest(message=message):
                ask("ann")
                self.receive(error(message), accepted("Ann"))
                self.check()

    def test_an_error_about_something_else_does_not_take_it_back(self):
        """A group connection to somebody offline ends in the same words as /open to somebody offline."""
        self.open("ann")
        self.receive(error("user is offline or does not exist"), {"type": "waiting", "to": "Ann"},
                     error("user is offline or does not exist"), accepted("Ann"))
        self.check("Ann")
        self.accept("cat")
        self.receive(error("user is offline or does not exist"), accepted("Cat"))
        self.check("Ann", "Cat")

    def test_the_directory_goes_away(self):
        """Before its answer the question is lost. After it, ann has the question and can still accept."""
        self.open("ann")
        self.receive(lost=True)
        self.receive(accepted("Ann"))
        self.check()
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"}, lost=True)
        self.receive(accepted("Ann"))
        self.check("Ann")

    def test_the_directory_was_offline(self):
        with mock.patch.object(self.app, "server_send", side_effect=ConnectionError("offline")):
            with self.assertRaises(ConnectionError):
                self.open("ann")
        self.receive(accepted("Ann"))
        self.check()

    def test_blocking_takes_the_question_back(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"})
        self.app.edit_contact("blocked", "Ann", add=True)
        self.app.edit_contact("blocked", "Ann", add=False)
        self.receive(accepted("Ann"))
        self.check()

    def test_another_server_starts_without_questions(self):
        self.open("ann")
        self.receive({"type": "waiting", "to": "Ann"})
        self.app.connect_server = lambda *_args: None
        with mock.patch.object(wire, "save_directory_config"), mock.patch.object(wire, "load_directory_config", lambda: {}):
            self.app.switch_directory("private", "127.0.0.1", 1)
        self.receive(accepted("Ann"))
        self.check()


class RoomConsentLiveTests(test_p2p.TwoClients):
    """The directory and two real clients."""

    def leave(self):
        for app in (self.alice, self.bob):
            for peer in [*app.peers.values(), *app.links.values()]:
                peer.sock.close()
        test_p2p.wait_until(lambda: not any((self.alice.peers, self.bob.peers)), message="no room")

    def ask(self, one, other):
        other.requests.clear()
        one.ask_room(other.name, {"type": "open", "to": other.name})
        test_p2p.wait_until(lambda: one.name in other.requests, message="room request")

    def test_a_room_needs_a_question(self):
        self.leave()
        self.lines.clear()
        with mock.patch.object(wire, "P2P_CONNECT_SECONDS", 3), mock.patch.object(wire, "P2P_RING_SECONDS", 1):
            self.bob.ask_room("alice", {"type": "accept", "from": "alice"})
            test_p2p.wait_until(lambda: any("ignored room from bob" in str(line) for line in self.lines), 10, "the short line")
            test_p2p.wait_until(lambda: any("could not reach alice" in str(line) for line in self.lines), 20, "bob to hear about it")
        self.assertFalse(self.alice.peers)
        self.assertFalse(self.alice.p2p_expected)

    def test_both_ask_and_both_accept_at_the_same_moment(self):
        self.leave()
        self.ask(self.alice, self.bob)
        self.ask(self.bob, self.alice)
        both = threading.Barrier(2)

        def accept(app, other):
            both.wait(5)
            app.ask_room(other, {"type": "accept", "from": other})
        for args in ((self.alice, "bob"), (self.bob, "alice")):
            threading.Thread(target=accept, args=args, daemon=True).start()
        test_p2p.wait_until(lambda: "bob" in self.alice.peers and "alice" in self.bob.peers, 40, "room")

    def test_the_directory_connection_is_renewed_between_question_and_answer(self):
        self.leave()
        self.ask(self.alice, self.bob)
        old = self.alice.server
        old.shutdown(socket.SHUT_RDWR)
        test_p2p.wait_until(lambda: self.alice.server not in (None, old) and "alice" in self.server.ONLINE, 60, "alice to be back")
        self.bob.ask_room("alice", {"type": "accept", "from": "alice"})
        test_p2p.wait_until(lambda: "bob" in self.alice.peers and "alice" in self.bob.peers, 40, "room")


if __name__ == "__main__":
    unittest.main()
