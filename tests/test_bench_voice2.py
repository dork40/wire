import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "scripts"))

try:
    import bench_voice2 as bv
    import wire_voice as wv
    HAVE = wv.libopus() is not None
except Exception:  # numpy/libopus missing on a minimal runner
    HAVE = False


@unittest.skipUnless(HAVE, "libopus/numpy not available")
class BenchVoice2Test(unittest.TestCase):
    def test_wifi_stalls_release_in_a_burst(self):
        d = bv.wifi_delays(5000, seed=3, stall_p=0.02, base_ms=3.0)
        self.assertEqual(d, bv.wifi_delays(5000, seed=3, stall_p=0.02, base_ms=3.0))
        self.assertGreater(max(d), 60.0)
        self.assertLess(sorted(d)[len(d) // 2], 15.0)
        # A stall holds consecutive packets, so their arrival times bunch up.
        arrivals = [(k + 1) * wv.FRAME_MS + x for k, x in enumerate(d)]
        self.assertTrue(any(abs(arrivals[k + 1] - arrivals[k]) < 3 for k in range(len(d) - 1) if d[k] > 60))

    def test_lsd_is_zero_for_identical_and_grows_with_noise(self):
        import numpy as np
        sig = bv.vl.speech_reference(1.0)
        self.assertLess(bv.lsd(sig, sig), 0.01)
        noisy = (sig + np.random.default_rng(1).normal(0, 2000, len(sig))).astype(np.int16)
        self.assertGreater(bv.lsd(sig, noisy), 1.0)


if __name__ == "__main__":
    unittest.main()
