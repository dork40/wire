import asyncio
import importlib.util
import os
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
spec = importlib.util.spec_from_file_location("mem_imports", os.path.join(ROOT, "scripts", "mem_imports.py"))
mem = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mem)


class MemImportsTest(unittest.TestCase):
    def test_measure_reports_each_step(self):
        rows, total = mem.measure(["json", "decimal"])
        self.assertEqual([r[0] for r in rows], ["json", "decimal"])
        self.assertGreater(total, 1)

    def test_peer_cost_is_small(self):
        try:
            import aiortc  # noqa: F401
        except ImportError:
            self.skipTest("aiortc not installed")
        cost = asyncio.run(mem.peer_cost(3))
        self.assertLess(cost, 5)  # measured ~0.25 MB; guards against a per-peer leak/regression


if __name__ == "__main__":
    unittest.main()
