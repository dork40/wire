"""Direct-room handshake: forward-secret session keys, safety numbers, tamper and replay."""
import os
import unittest

from cryptography.exceptions import InvalidSignature, InvalidTag
from cryptography.hazmat.primitives.asymmetric import ed25519, x25519
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

import wire


def make_user(name: str) -> wire.Wire:
    app = wire.Wire()
    app.name = name
    app.private = x25519.X25519PrivateKey.generate()
    app.public = app.private.public_key().public_bytes_raw()
    app.sign_private = ed25519.Ed25519PrivateKey.generate()
    app.sign_public = app.sign_private.public_key().public_bytes_raw()
    app.verify_peer_identity = lambda *args: None  # TOFU storage is covered elsewhere
    return app


def handshake(alice: wire.Wire, bob: wire.Wire):
    a_hello, b_hello = alice.hello(), bob.hello()
    return alice.make_peer(None, b_hello, "bob", mine=a_hello), bob.make_peer(None, a_hello, "alice", mine=b_hello)


class SessionCryptoTests(unittest.TestCase):
    def setUp(self):
        self._say = wire.say
        self.lines = []
        wire.say = self.lines.append
        self.alice, self.bob = make_user("alice"), make_user("bob")

    def tearDown(self):
        wire.say = self._say

    def test_both_sides_derive_the_same_forward_secret_key(self):
        a_peer, b_peer = handshake(self.alice, self.bob)
        self.assertEqual(a_peer.key, b_peer.key)
        self.assertTrue(a_peer.forward_secret and b_peer.forward_secret)
        self.assertEqual(self.alice.hello_ephemerals, {})  # ephemeral secrets are dropped after use

    def test_every_connection_gets_a_new_key(self):
        first, _ = handshake(self.alice, self.bob)
        second, _ = handshake(self.alice, self.bob)
        self.assertNotEqual(first.key, second.key)
        static = self.alice.private.exchange(x25519.X25519PublicKey.from_public_bytes(self.bob.public))
        self.assertNotEqual(first.key, wire.session_key(static, None, [], []))

    def test_old_session_packet_cannot_be_replayed_into_a_new_session(self):
        old_a, _ = handshake(self.alice, self.bob)
        _, new_b = handshake(self.alice, self.bob)
        nonce = os.urandom(12)
        captured = AESGCM(old_a.key).encrypt(nonce, b"hi", b"wire-v1-message")
        with self.assertRaises(InvalidTag):
            AESGCM(new_b.key).decrypt(nonce, captured, b"wire-v1-message")

    def test_same_session_replay_is_rejected(self):
        a_peer, _ = handshake(self.alice, self.bob)
        packet = {"nonce": wire.b64(os.urandom(12))}
        self.assertTrue(a_peer.accept_nonce(packet))
        self.assertFalse(a_peer.accept_nonce(packet))

    def test_tampered_ephemeral_key_is_refused(self):
        b_hello = self.bob.hello()
        b_hello["ephemeral"] = wire.b64(x25519.X25519PrivateKey.generate().public_key().public_bytes_raw())
        with self.assertRaises(InvalidSignature):
            self.alice.make_peer(None, b_hello, "bob", mine=self.alice.hello())

    def test_old_peer_without_ephemeral_still_connects_with_a_warning(self):
        nonce, stamp = os.urandom(16), int(wire.time.time())
        old_hello = {"type": "hello", "name": "bob", "public": wire.b64(self.bob.public),
                     "sign_public": wire.b64(self.bob.sign_public), "nonce": wire.b64(nonce), "timestamp": stamp,
                     "signature": wire.b64(self.bob.sign_private.sign(
                         wire.peer_hello_bytes("bob", self.bob.public, self.bob.sign_public, nonce, stamp)))}
        peer = self.alice.make_peer(None, old_hello, "bob", mine=self.alice.hello())
        self.assertFalse(peer.forward_secret)
        static = self.alice.private.exchange(x25519.X25519PublicKey.from_public_bytes(self.bob.public))
        self.assertEqual(peer.key, wire.session_key(static, None, [], []))
        self.assertTrue(any("older Wire" in line for line in self.lines))

    def test_v1_key_derivation_known_answer(self):
        # Pin the legacy derivation so old clients keep interoperating.
        self.assertEqual(wire.session_key(bytes(32), None, [], []).hex(),
                         "6ac3c92e995a21c98d032bd037e1770210371349b94c1045c25cb5a011922808")
        self.assertEqual(wire.session_key(bytes(32), bytes(32), [b"a"], [b"b"]).hex(),
                         "70ce376f81c1f32bc284b3c1648d2dc128dcc56717b52d90e57b9f67eac81795")

    def test_new_peer_with_a_lost_handshake_key_is_refused_not_downgraded(self):
        with self.assertRaises(ValueError):
            self.alice.make_peer(None, self.bob.hello(), "bob", mine=None)

    def test_unfinished_handshakes_are_bounded(self):
        for _ in range(200):
            self.alice.hello()
        self.assertLessEqual(len(self.alice.hello_ephemerals), 64)
        a_peer, b_peer = handshake(self.alice, self.bob)  # newest one still works
        self.assertEqual(a_peer.key, b_peer.key)

    def test_safety_number_is_symmetric_and_changes_with_keys(self):
        a = wire.safety_number(self.alice.public, self.alice.sign_public, self.bob.public, self.bob.sign_public)
        b = wire.safety_number(self.bob.public, self.bob.sign_public, self.alice.public, self.alice.sign_public)
        self.assertEqual(a, b)
        self.assertRegex(a, r"^(\d{5} ){5}\d{5}$")
        mallory = make_user("bob")
        self.assertNotEqual(a, wire.safety_number(self.alice.public, self.alice.sign_public,
                                                  mallory.public, mallory.sign_public))


if __name__ == "__main__":
    unittest.main()
