import os
import unittest

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

import wire


class PeerAeadCacheTests(unittest.TestCase):
    def make_peer(self, key):
        return wire.Peer(name="bob", sock=None, key=key, public_key=b"p")

    def test_cached_cipher_matches_fresh_cipher_both_ways(self):
        key, nonce = os.urandom(32), os.urandom(12)
        peer = self.make_peer(key)
        fresh = AESGCM(key)
        sealed = peer.aead.encrypt(nonce, b"hello", b"wire-v1-message")
        self.assertEqual(sealed, fresh.encrypt(nonce, b"hello", b"wire-v1-message"))
        self.assertEqual(fresh.decrypt(nonce, sealed, b"wire-v1-message"), b"hello")
        self.assertIs(peer.aead, peer.aead)

    def test_rekey_drops_the_old_cipher(self):
        peer = self.make_peer(os.urandom(32))
        old = peer.aead
        peer.key = os.urandom(32)
        self.assertIsNot(peer.aead, old)
        nonce = os.urandom(12)
        self.assertEqual(peer.aead.encrypt(nonce, b"x", b""), AESGCM(peer.key).encrypt(nonce, b"x", b""))

    def test_wrong_associated_data_still_fails(self):
        peer = self.make_peer(os.urandom(32))
        nonce = os.urandom(12)
        sealed = peer.aead.encrypt(nonce, b"x", b"wire-v1-image")
        with self.assertRaises(Exception):
            peer.aead.decrypt(nonce, sealed, b"wire-v1-message")

    def test_replay_window_keeps_4096_nonces_in_order(self):
        peer = self.make_peer(os.urandom(32))
        nonces = [wire.b64(os.urandom(12)) for _ in range(4100)]
        for nonce in nonces:
            self.assertTrue(peer.accept_nonce({"nonce": nonce}))
        self.assertFalse(peer.accept_nonce({"nonce": nonces[-1]}))
        self.assertTrue(peer.accept_nonce({"nonce": nonces[0]}))  # aged out, as before
        self.assertEqual(len(peer.seen_nonces), 4096)


if __name__ == "__main__":
    unittest.main()
