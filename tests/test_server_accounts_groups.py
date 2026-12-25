"""The directory: a new name goes to exactly one person, and nobody is in a group before they accept."""
import base64
import importlib.util
import socket
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

from cryptography.hazmat.primitives.asymmetric import ed25519, x25519

spec = importlib.util.spec_from_file_location("wire_server_accounts_groups", Path(__file__).parents[1] / "wire-server.py")
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)

TAKEN = {"type": "error", "message": "username belongs to another identity"}


def b64(raw):
    return base64.b64encode(raw).decode("ascii")


class Person:
    """One client connection, without TLS."""

    def __init__(self, test, name, keys=None):
        self.name = name
        self.signing, self.public = keys or (ed25519.Ed25519PrivateKey.generate(),
                                             b64(x25519.X25519PrivateKey.generate().public_key().public_bytes_raw()))
        self.sock, there = socket.socketpair()
        self.sock.settimeout(10)
        worker = threading.Thread(target=server.handle, args=(there, ("127.0.0.1", 1)), daemon=True)
        worker.start()
        test.addCleanup(worker.join, 10)
        test.addCleanup(self.sock.close)

    def send(self, **packet):
        server.send(self.sock, packet)

    def next(self):
        return server.receive(self.sock)

    def hello(self):
        """As far as the challenge: the directory has seen that the name is free."""
        self.send(type="hello", name=self.name, version="1.8.1", public=self.public,
                  sign_public=b64(self.signing.public_key().public_bytes_raw()))
        self.challenge = self.next()
        return self

    def prove(self):
        nonce = base64.b64decode(self.challenge["nonce"])
        self.send(type="prove", signature=b64(self.signing.sign(server.login_proof_bytes(self.name, nonce))))

    def sign_in(self):
        self.hello().prove()
        assert self.next()["type"] == "ready"
        return self

    def answers(self):
        """Everything the directory has sent so far."""
        self.send(type="ping", id="end")
        found = []
        while (packet := self.next()) != {"type": "pong", "id": "end"}:
            found.append(packet)
        return found


class ServerCase(unittest.TestCase):
    def setUp(self):
        state = tempfile.TemporaryDirectory()
        self.addCleanup(state.cleanup)
        folder = Path(state.name)
        for patcher in (mock.patch.multiple(server, STATE=folder, USERS_FILE=folder / "users.json", GROUPS_FILE=folder / "groups.json",
                                            BACKUPS_FILE=folder / "identity-backups.json", SYNC_FILE=folder / "encrypted-sync.json",
                                            SERVER_SIGNING_KEY=None, print=lambda *_a, **_k: None, create=True),
                        mock.patch.dict(server.ONLINE, clear=True)):
            patcher.start()
            self.addCleanup(patcher.stop)


class SignUpTests(ServerCase):
    def test_two_sign_ups_for_one_name_at_the_same_moment(self):
        first, second = Person(self, "ann").hello(), Person(self, "Ann").hello()
        self.assertEqual([first.challenge["type"], second.challenge["type"]], ["challenge"] * 2)
        first.prove()
        self.assertEqual(first.next()["type"], "ready")
        second.prove()
        self.assertEqual(second.next(), TAKEN)
        self.assertEqual(server.load_users()["ann"]["public"], first.public)
        self.assertEqual(server.ONLINE["ann"][2], first.public)
        self.assertEqual(first.answers(), [])  # still connected

    def test_exactly_one_of_many_wins(self):
        people = [Person(self, "ann").hello() for _ in range(8)]
        for thread in (threads := [threading.Thread(target=person.prove) for person in people]):
            thread.start()
        for thread in threads:
            thread.join(10)
        answers = [person.next() for person in people]
        winners = [person for person, answer in zip(people, answers) if answer["type"] == "ready"]
        self.assertEqual((len(winners), answers.count(TAKEN)), (1, 7))
        self.assertEqual(server.load_users()["ann"]["public"], winners[0].public)

    def test_the_owner_signing_in_twice_at_once_keeps_the_first_connection(self):
        first = Person(self, "ann").hello()
        second = Person(self, "ann", (first.signing, first.public)).hello()
        first.prove()
        self.assertEqual(first.next()["type"], "ready")
        held = server.ONLINE["ann"][1]
        second.prove()
        self.assertEqual(second.next(), {"type": "error", "message": "username is already online"})
        self.assertIs(server.ONLINE["ann"][1], held)

    def test_the_owner_signs_in_again_later(self):
        first = Person(self, "ann").sign_in()
        first.send(type="preferences", allow_group_invites=False, dnd=True)
        first.answers()
        first.sock.close()
        for _ in range(200):
            if "ann" not in server.ONLINE:
                break
            threading.Event().wait(0.01)
        Person(self, "ann", (first.signing, first.public)).sign_in()
        account = server.load_users()["ann"]
        self.assertEqual((account["allow_group_invites"], account["dnd"]), (False, True))


class GroupAddTests(ServerCase):
    def setUp(self):
        super().setUp()
        self.ann, self.bob = Person(self, "ann").sign_in(), Person(self, "bob").sign_in()
        self.ann.send(type="group_create", name="Team", members=[])
        self.ann.answers()

    def add(self, who, member, kind="group_add"):
        who.send(type=kind, group="Team", member=member)
        return who.answers()

    def group(self):
        return server.load_groups()["team"]

    def test_adding_somebody_asks_them(self):
        self.assertEqual(self.add(self.ann, "Bob"), [])
        self.assertEqual((self.group()["members"], self.group()["invites"]), (["ann"], ["bob"]))
        self.assertEqual(self.bob.answers(), [{"type": "group_invite", "group": "Team", "from": "ann"}])
        self.bob.send(type="group_accept_invite", group="Team")
        self.assertEqual([packet["type"] for packet in self.bob.answers()], ["group_list"])
        self.assertEqual((self.group()["members"], self.group()["invites"]), (["ann", "bob"], []))

    def test_add_and_invite_answer_the_same(self):
        self.bob.send(type="preferences", allow_group_invites=False)
        self.bob.answers()
        Person(self, "cat").sign_in()
        self.add(self.ann, "cat")
        for who, member in ((self.ann, "bob"), (self.ann, "ann"), (self.ann, "nobody"), (self.bob, "cat"), (self.ann, "cat")):
            with self.subTest(who=who.name, member=member):
                self.assertEqual(self.add(who, member), self.add(who, member, "group_invite"))
        self.assertEqual((self.group()["members"], self.group()["invites"]), (["ann"], ["cat"]))
        self.assertEqual(self.bob.answers(), [])

    def test_somebody_offline_finds_the_saved_invite(self):
        with server.LOCK:
            server.ONLINE.pop("bob")
        self.assertEqual(self.add(self.ann, "bob"), [{"type": "error", "message": "invite saved; that person is offline"}])
        self.assertEqual((self.group()["members"], self.group()["invites"]), (["ann"], ["bob"]))


if __name__ == "__main__":
    unittest.main()
