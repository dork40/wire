import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent


class NoPersonalPathsTest(unittest.TestCase):
    def test_tests_have_no_home_paths(self):
        bad = [p.name for p in (ROOT / "tests").glob("*.py") if re.search(r"/home/[a-z]", p.read_text(encoding="utf-8")) and p.name != pathlib.Path(__file__).name]
        self.assertEqual(bad, [])


if __name__ == "__main__":
    unittest.main()
