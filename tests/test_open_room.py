"""Who you write to after /accept and /open, and rooms next to a group connection the other side has lost."""
import os
import re
import socket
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
import test_p2p  # noqa: E402
import wire  # noqa: E402


class LostLinkTests(test_p2p.TwoClients):
    """Two people in one group have a connection for it. One restarts Wire, the other has not noticed yet."""

    def group_link(self):
        """Leaves the two with a group connection and no room."""
        for app in (self.alice, self.bob):
            app.room = None
            for peer in [*app.peers.values(), *app.links.values()]:
                peer.sock.close()
        test_p2p.wait_until(lambda: not any((self.alice.peers, self.bob.peers, self.alice.links, self.bob.links)), message="no room")
        members = [{"name": app.name, **self.identity(app)} for app in (self.alice, self.bob)]
        for app in (self.alice, self.bob):
            app.groups = {"band": {"name": "band", "members": members}}
        self.alice.ensure_link(members[1])
        test_p2p.wait_until(lambda: "alice" in self.bob.links, message="group connection")

    def identity(self, app):
        signed = self.server.signed_identity(app.name, wire.b64(app.public), wire.b64(app.sign_public))
        return {key: signed[key] for key in ("public", "sign_public", "identity_signature")}

    def restart(self, name):
        """The same account in a new Wire. The old connection stays open, as after a crash or a network change."""
        old = getattr(self, name)
        new = self.make_app(name)
        for key in ("private", "sign_private", "public", "sign_public", "account_secret", "history_key", "groups"):
            setattr(new, key, getattr(old, key))
        old.closing.set()
        old.server.shutdown(socket.SHUT_RDWR)
        test_p2p.wait_until(lambda: name not in self.server.ONLINE, 10, "the directory to notice")
        new.connect_server("127.0.0.1", self.port)
        setattr(type(self), name, new)
        self.addCleanup(old.close)

    def open_between(self, asks, answers, seconds=40):
        answers.requests.clear()
        asks.ask_room(answers.name, {"type": "open", "to": answers.name})
        test_p2p.wait_until(lambda: asks.name in answers.requests, message="room request")
        answers.ask_room(asks.name, {"type": "accept", "from": asks.name})
        test_p2p.wait_until(lambda: answers.name in asks.peers and asks.name in answers.peers, seconds, "room")

    def check_room(self, one, other):
        """Both ends use the same connection: what one sends reaches the other's room."""
        got = threading.Event()
        room = other.peers[one.name]
        original = other.handle_message
        with mock.patch.object(other, "handle_message", lambda peer, packet: (peer is room and got.set(), original(peer, packet))):
            one.send_message(one.peers[other.name], "hello")
            self.assertTrue(got.wait(10), "the message did not arrive in the open room")
        self.assertFalse(other.links)

    def test_the_one_who_calls_was_restarted(self):
        self.group_link()
        self.restart("alice")  # alice, the lower name, always starts the connection
        lost = self.bob.links["alice"]
        self.open_between(self.alice, self.bob)
        test_p2p.wait_until(lambda: not self.bob.links and self.bob.peers.get("alice") not in (lost, None), 5, "the new connection to become the room")
        self.check_room(self.alice, self.bob)
        self.check_room(self.bob, self.alice)

    def test_the_one_who_is_called_was_restarted(self):
        self.group_link()
        self.restart("bob")  # alice thinks she is connected and does not call
        lost = self.alice.links["bob"]
        self.open_between(self.bob, self.alice)
        test_p2p.wait_until(lambda: not self.alice.links and self.alice.peers.get("bob") not in (lost, None), 5, "the new connection to become the room")
        self.check_room(self.bob, self.alice)
        self.check_room(self.alice, self.bob)

    def test_a_working_group_connection_becomes_the_room(self):
        self.group_link()
        link = self.bob.links["alice"]
        self.open_between(self.alice, self.bob)
        self.assertIs(self.bob.peers["alice"], link)
        self.check_room(self.alice, self.bob)

    def test_a_second_try_does_not_wait_for_a_lost_first_one(self):
        """The first call got lost on the way. Opening the room again calls again at once."""
        for app in (self.alice, self.bob):
            for peer in [*app.peers.values(), *app.links.values()]:
                peer.sock.close()
        test_p2p.wait_until(lambda: not any((self.alice.peers, self.bob.peers, self.alice.links, self.bob.links)), message="no room")
        lost = threading.Event()
        with mock.patch.object(self.bob.p2p, "handle_signal", lambda *_args: lost.set()):
            self.bob.requests.clear()
            self.alice.ask_room("bob", {"type": "open", "to": "bob"})
            test_p2p.wait_until(lambda: "alice" in self.bob.requests, message="room request")
            self.bob.ask_room("alice", {"type": "accept", "from": "alice"})
            self.assertTrue(lost.wait(20), "alice did not call")
        self.open_between(self.alice, self.bob, 20)
        self.check_room(self.alice, self.bob)
        self.check_room(self.bob, self.alice)
        test_p2p.wait_until(lambda: not self.alice.p2p.connecting, 5, "the first call to end")


class GroupChatTests(unittest.TestCase):
    def test_accepting_someone_leaves_the_group_chat(self):
        app, said = wire.Wire(), []
        app.show_history = lambda _name: None
        with mock.patch.object(wire, "say", said.append), mock.patch.object(wire, "redraw_prompt"), \
                mock.patch.object(wire, "restart_blank_prompt_after_background_output"):
            app.group_room = "band"
            app.attach(wire.Peer("Cat", None, b"k" * 32, b"k" * 32))
            self.assertEqual(app.group_room, "band")  # nobody asked for cat
            self.assertTrue(any("room ready: Cat" in line for line in said))
            app.room_wanted = "ann"
            app.attach(wire.Peer("Ann", None, b"k" * 32, b"k" * 32))
        self.assertEqual((app.room, app.group_room, app.room_wanted), ("ann", None, ""))
        self.assertTrue(any("room open: Ann" in line for line in said))


class FailedRoomTests(unittest.TestCase):
    """A room that did not open is no longer waited for, so a later connection does not switch the chat."""

    def setUp(self):
        self.app = wire.Wire()
        self.app.name, self.app.room = "ann", "bob"
        self.said = []
        for patcher in (mock.patch.object(wire, "say", self.said.append), mock.patch.object(wire, "redraw_prompt"),
                        mock.patch.object(wire, "P2P_CONNECT_SECONDS", 0.01), mock.patch.object(wire, "P2P_RING_SECONDS", 0.01)):
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_nobody_connects(self):
        self.app.room_wanted = "cat"
        with mock.patch.object(self.app, "verify_directory_peer", lambda *_args: (b"k" * 32, b"k" * 32)):
            self.app.room_accepted("Cat", "", "", "")
            test_p2p.wait_until(lambda: not self.app.p2p_expected, 5, "the attempt to end")
            test_p2p.wait_until(lambda: not self.app.room_wanted, 5, "cat to be forgotten")
        self.assertEqual(self.app.room, "bob")

    def test_the_identity_is_refused(self):
        self.app.room_wanted = "cat"
        with mock.patch.object(self.app, "verify_directory_peer", side_effect=ValueError("SAFETY WARNING")):
            self.app.room_accepted("Cat", "", "", "")
        self.assertEqual(self.app.room_wanted, "")

    def test_a_newer_request_is_kept(self):
        self.app.server_send = lambda _packet: None
        for name in ("cat", "dan"):  # the same person again, or someone else
            with self.subTest(name=name):
                self.app.ask_room("Cat", {"type": "open", "to": "Cat"})
                ask = self.app.room_ask
                self.app.ask_room(name, {"type": "open", "to": name})
                self.app.open_p2p_room("Cat", threading.Event(), ask)
                self.assertEqual(self.app.room_wanted, name)

    def try_again(self, first, second):
        """Runs two attempts to reach cat. The first ends while the second still waits; returns what lets that one end."""
        waits, ends = [threading.Event(), threading.Event()], [threading.Event(), threading.Event()]

        class NobodyConnects(threading.Event):
            """Each attempt times out when the test says so."""
            def wait(self, _timeout=None):
                number = threads.index(threading.current_thread())
                waits[number].set()
                ends[number].wait(10)
                return self.is_set()

        def expect(*args):
            event = wire.Wire.p2p_expect(self.app, *args)
            event.__class__ = NobodyConnects
            return event

        def attempt(kind):
            if kind == "room":
                self.app.open_p2p_room("Cat", self.app.p2p_expect("Cat", b"k" * 32, "room"), self.app.want_room("Cat"))
            else:
                with self.assertRaises(ConnectionError):
                    self.app.ensure_link({"name": "Cat"})

        self.app.p2p = mock.Mock(offers_to=lambda _name: False)
        threads = [threading.Thread(target=attempt, args=(kind,), daemon=True) for kind in (first, second)]
        with mock.patch.object(self.app, "verify_directory_peer", lambda *_args: (b"k" * 32, b"k" * 32)), \
                mock.patch.object(self.app, "p2p_expect", expect):
            for thread, waiting in zip(threads, waits):
                thread.start()
                self.assertTrue(waiting.wait(5))
        ends[0].set()
        threads[0].join(5)
        return lambda: (ends[1].set(), threads[1].join(5))

    def test_a_second_try_outlives_the_first(self):
        for first, second in (("room", "room"), ("link", "room"), ("room", "link")):
            with self.subTest(first=first, second=second):
                self.said.clear()
                end = self.try_again(first, second)
                with mock.patch.object(self.app, "is_blocked", lambda _name: False):
                    self.assertTrue(self.app.p2p_allowed("cat"), "a connection from cat would be refused")
                self.assertEqual(self.app.room_wanted, "cat" if second == "room" else "")
                refused = [line for line in self.said if "could not reach Cat" in line]
                self.assertEqual(len(refused), int(second == "link"))  # nothing has failed while a new try runs
                end()
                self.assertEqual((self.app.p2p_expected, self.app.room_wanted), ({}, ""))
                self.assertEqual(len([line for line in self.said if "could not reach Cat" in line]), 1)

    def test_a_group_call_that_cannot_ring_leaves_nothing_behind(self):
        self.app.p2p = mock.Mock(offers_to=lambda _name: False, ring=mock.Mock(side_effect=ConnectionError("offline")))
        with mock.patch.object(self.app, "verify_directory_peer", lambda *_args: (b"k" * 32, b"k" * 32)):
            with self.assertRaises(ConnectionError):
                self.app.ensure_link({"name": "Cat"})
        self.assertEqual(self.app.p2p_expected, {})

    def test_the_directory_is_offline(self):
        with self.assertRaises(ConnectionError):
            self.app.ask_room("Cat", {"type": "accept", "from": "Cat"})
        self.assertEqual(self.app.room_wanted, "")

    def test_the_directory_goes_away(self):
        """Before its answer the request is lost. After it, cat has the request and can still accept."""
        self.app.server_send = lambda _packet: None
        self.app.start_worker = lambda *_args: None
        for answers, wanted in (([], ""), ([{"type": "waiting", "to": "Cat"}], "cat")):
            with self.subTest(answers=answers):
                self.app.ask_room("Cat", {"type": "open", "to": "Cat"})
                self.app.server = sock = mock.Mock()
                with mock.patch.object(wire, "recv_frame", side_effect=[*answers, ConnectionError()]):
                    self.app.server_loop(sock)
                self.assertEqual(self.app.room_wanted, wanted)

    def test_an_error_about_something_else(self):
        self.app.server_send = lambda _packet: None
        self.app.start_worker = lambda *_args: None
        self.app.ask_room("Cat", {"type": "open", "to": "Cat"})
        self.app.server = sock = mock.Mock()
        with mock.patch.object(wire, "recv_frame", side_effect=[
                {"type": "error", "message": "that person is already your friend"}, {"type": "waiting", "to": "Cat"},
                {"type": "error", "message": "user is offline or does not exist"}, ConnectionError()]):
            self.app.server_loop(sock)
        self.assertEqual(self.app.room_wanted, "cat")


class ShareOfferTests(unittest.TestCase):
    def test_an_offer_without_a_room_can_still_be_accepted_later(self):
        app = wire.Wire()
        code = "a" * 32
        app.pending_shares[code] = {"from": "Ann", "offer": {"id": code}}
        started = []
        app.start_worker = lambda *args: started.append(args)
        with mock.patch.object(wire, "say"), mock.patch.object(wire, "screen_viewer_backend", lambda: "sdl"):
            with self.assertRaisesRegex(ValueError, "open a room"):
                app.answer_share_offer("aaaaaa", True)
            app.peers["ann"] = types.SimpleNamespace(name="Ann")
            app.answer_share_offer("aaaaaa", True)
        self.assertEqual((len(started), app.pending_shares), (1, {}))


@unittest.skipIf(os.name == "nt", "passwords cannot be typed through a pipe on Windows")
class RealRoomsTests(unittest.TestCase):
    """A real server and three real clients."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        server = harness.Server(state_dir=tmp.name).start()
        self.addCleanup(server.stop)
        self.people = []
        for name in ("roomann", "roombob", "roomcat"):
            home = Path(tmp.name) / name
            home.mkdir()
            client = harness.Client(name, server, home=home)
            self.addCleanup(client.stop)
            client.start().signup()
            self.people.append(client)

    def ask(self, one, other):
        mark = other.mark()
        one.send(f"/open {other.name}")
        other.wait(f"{one.name} wants to open a room", 60, mark)

    def answer(self, one, other):
        marks = one.mark(), other.mark()
        one.send(f"/accept {other.name}")
        one.wait(f"connected: {other.name}", 60, marks[0])
        other.wait(f"connected: {one.name}", 60, marks[1])
        return one.wait(re.compile(rf"room (open|ready): {other.name}").search, 10, marks[0])

    def arrives(self, sender, text, to, not_to):
        marks = to.mark(), not_to.mark()
        sender.send(text)
        to.wait(text, 20, marks[0])
        self.assertNotIn(text, "\n".join(not_to.lines[marks[1]:]))

    def test_messages_go_to_the_person_just_accepted_or_opened(self):
        ann, bob, cat = self.people
        self.ask(ann, bob)
        self.answer(bob, ann)
        self.arrives(bob, "first for ann", ann, cat)
        self.ask(cat, bob)
        self.assertIn("room open: roomcat", self.answer(bob, cat))
        self.arrives(bob, "only for cat", cat, ann)
        bob.cmd("/room roomann", "room open: roomann")

        # Cat asks ann, but goes on writing to bob: nothing changes under her fingers.
        self.ask(cat, ann)
        self.arrives(cat, "still for bob", bob, ann)
        mark = cat.mark()
        self.answer(ann, cat)
        self.assertIn("/room roomann", cat.wait("room ready: roomann", 10, mark))
        self.arrives(cat, "this too for bob", bob, ann)
        cat.cmd("/room roomann", "room open: roomann")
        self.arrives(cat, "now for ann", ann, bob)

    def test_a_room_that_did_not_open_does_not_switch_later(self):
        ann, bob, cat = self.people
        self.ask(ann, bob)
        self.answer(bob, ann)
        port, closed = test_p2p.free_port(), test_p2p.free_port()
        ann.cmd(f"/listen {port}", "listening on TCP")

        def cat_connects():
            mark = ann.mark()
            cat.send(f"/connect roomann 127.0.0.1 {port}")
            self.assertIn("room ready: roomcat", ann.wait(re.compile("room (open|ready): roomcat").search, 20, mark))
            mark = ann.mark()
            cat.cmd("/logout", "signed out")
            ann.wait("roomcat disconnected", 20, mark)

        ann.cmd(f"/connect roomcat 127.0.0.1 {closed}", "error:")
        cat_connects()
        ann.cmd("/open roomcat", "user is offline")
        cat.login()
        cat_connects()
        cat.login()
        mark = ann.mark()
        cat.send("/open roomann")
        ann.wait("roomcat wants to open a room", 20, mark)
        cat.cmd("/logout", "signed out")
        ann.cmd("/accept roomcat", "no longer online")
        cat.login()
        cat_connects()
        self.arrives(ann, "still for bob", bob, cat)

    def test_another_account_does_not_take_over_the_rooms(self):
        """Signing out forgets rooms and requests; signing in as someone else needs that first."""
        ann, bob, cat = self.people
        port = test_p2p.free_port()
        self.ask(ann, bob)
        self.answer(bob, ann)
        ann.cmd("/open roomcat", "waiting for roomcat")
        cat.cmd("/logout", "signed out")
        mark = bob.mark()
        ann.send("/login roomcat")
        ann.wait("/logout first", 20)
        self.arrives(ann, "still as ann", bob, cat)
        self.assertIn("roomann >", "\n".join(bob.lines[mark:]))
        ann.cmd("/logout", "signed out")
        ann.login()
        self.assertIn("no peers", ann.cmd("/peers", "no peers"))
        cat.login()
        self.ask(bob, ann)
        self.answer(ann, bob)
        ann.cmd(f"/listen {port}", "listening on TCP")
        mark = ann.mark()
        cat.send(f"/connect roomann 127.0.0.1 {port}")
        self.assertIn("room ready: roomcat", ann.wait(re.compile("room (open|ready): roomcat").search, 20, mark))


if __name__ == "__main__":
    unittest.main()
