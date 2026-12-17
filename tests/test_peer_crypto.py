import os
import unittest

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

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

    def test_noncanonical_nonce_encodings_are_rejected(self):
        peer = self.make_peer(os.urandom(32))
        nonce = wire.b64(os.urandom(12))
        self.assertTrue(peer.accept_nonce({"nonce": nonce}))
        for variant in (nonce + "=", nonce + "==", " " + nonce, nonce + "\n", nonce[:-1]):
            self.assertFalse(peer.accept_nonce({"nonce": variant}), variant)

    def test_concurrent_duplicate_is_accepted_once(self):
        import threading
        peer = self.make_peer(os.urandom(32))
        for _ in range(200):
            nonce = wire.b64(os.urandom(12))
            results, barrier = [], threading.Barrier(4)
            def go():
                barrier.wait()
                results.append(peer.accept_nonce({"nonce": nonce}))
            threads = [threading.Thread(target=go) for _ in range(4)]
            for th in threads: th.start()
            for th in threads: th.join()
            self.assertEqual(results.count(True), 1)
        self.assertLessEqual(len(peer.seen_nonces), 4096)
        self.assertEqual(len(peer.seen_nonces), len(peer.nonce_order))

    def test_peers_do_not_share_cipher_or_window(self):
        a, b = self.make_peer(os.urandom(32)), self.make_peer(os.urandom(32))
        nonce = os.urandom(12)
        sealed = a.aead.encrypt(nonce, b"x", b"wire-v1-voice")
        with self.assertRaises(Exception):
            b.aead.decrypt(nonce, sealed, b"wire-v1-voice")
        self.assertTrue(a.accept_nonce({"nonce": wire.b64(nonce)}))
        self.assertTrue(b.accept_nonce({"nonce": wire.b64(nonce)}))

    def test_peer_caps_parsing_is_bounded(self):
        self.assertEqual(wire.parse_peer_caps(None), frozenset())
        self.assertEqual(wire.parse_peer_caps("voice-dc"), frozenset())
        self.assertEqual(wire.parse_peer_caps(["voice-dc", 3, "x" * 99]), frozenset({"voice-dc"}))
        self.assertEqual(len(wire.parse_peer_caps([str(i) for i in range(100)])), 32)


if __name__ == "__main__":
    unittest.main()
