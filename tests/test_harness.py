"""The test harness should explain a dead client instead of a bare BrokenPipeError."""
import sys
import tempfile
import time
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from tests import harness  # noqa: E402


class DeadClientTest(unittest.TestCase):
    def test_send_to_exited_client_reports_its_output(self):
        root = Path(tempfile.mkdtemp(prefix="wire-fake-"))
        (root / "wire.py").write_text("print('ModuleNotFoundError: fake_dep')\nraise SystemExit(3)\n")
        client = harness.Client("ghost1", SimpleNamespace(port=1), root=root).start()
        client.proc.wait(10)
        time.sleep(0.2)
        with self.assertRaises(RuntimeError) as caught:
            for _ in range(50):  # the first writes can still land in the pipe buffer
                client.send("x" * 4096)
        message = str(caught.exception)
        self.assertIn("exited (code 3)", message)
        self.assertIn("fake_dep", message)
        self.assertIn("WIRE_TEST_PYTHON", message)


if __name__ == "__main__":
    unittest.main()
