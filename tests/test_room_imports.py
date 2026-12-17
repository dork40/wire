"""Opening a P2P room and chatting must not pull in numpy or prompt_toolkit."""
import os
import subprocess
import sys
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, ROOT)


class RoomImportsTest(unittest.TestCase):
    def test_room_open_stays_light(self):
        try:
            import aiortc  # noqa: F401
            import wire  # noqa: F401
        except Exception as exc:
            self.skipTest(f"wire not importable: {exc}")
        env = dict(os.environ, PYTHONPATH=ROOT)
        run = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "room_imports.py")],
                             cwd=ROOT, env=env, capture_output=True, text=True, timeout=180)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("new modules", run.stdout)


if __name__ == "__main__":
    unittest.main()
