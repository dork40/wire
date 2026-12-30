"""Wire 2 is for Linux for now. Nothing in this repository may take Wire 1.9.0 away from somebody, above all not on Windows."""
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path
from unittest import TestCase, main, mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
import wire  # noqa: E402

NOTE = json.loads((ROOT / "release-manifest.json").read_text(encoding="utf-8"))


class Answer:
    def __enter__(self):
        return self

    def __exit__(self, *_error):
        return False

    def read(self):
        return json.dumps(NOTE).encode()


class OneNineStays(TestCase):
    def setUp(self):
        self.asked = []
        self.said = []
        for patch in (mock.patch("urllib.request.urlopen", lambda request, **_: self.asked.append(request.full_url) or Answer()),
                      mock.patch.object(wire, "say", self.said.append),
                      mock.patch.object(wire, "wire_version", return_value="Wire v1.9.0")):
            patch.start()
            self.addCleanup(patch.stop)

    def test_the_note_for_1_x_offers_1_x(self):
        # The real signature is checked here too. An earlier 1.x is offered this version, on Windows it installs this commit.
        self.assertRegex(wire.verified_release_manifest()["version"], r"^1\.")

    def test_1_9_0_says_nothing_when_it_starts(self):
        wire.check_for_update(quiet=True)
        self.assertEqual(self.said, [])
        self.assertEqual(len(self.asked), 1)
        self.assertIn("/contents/release-manifest.json?ref=main", self.asked[0])  # not the releases page

    def test_update_on_windows_starts_nothing(self):
        with mock.patch.object(wire.os, "name", "nt"), mock.patch.object(subprocess, "Popen") as started:
            with self.assertRaisesRegex(ValueError, r"already up to date \(1\.9\.0\)"):
                wire.start_update_after_exit()
        started.assert_not_called()

    def test_main_is_still_a_complete_package_of_1_x(self):
        # `pipx upgrade`, the old installers and /update put what is here in the place of 1.x.
        project = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))
        self.assertEqual(project["project"]["version"], NOTE["version"])
        self.assertEqual(project["project"]["scripts"], {"wire": "wire:main"})
        for module in project["tool"]["setuptools"]["py-modules"]:
            self.assertTrue((ROOT / f"{module}.py").is_file(), module)

    def test_the_windows_installer_installs_1_x(self):
        text = (ROOT / "install-wire.ps1").read_text(encoding="utf-8")
        self.assertEqual(re.findall(r"https://github\.com\S+?\.zip", text), [f"https://github.com/dork40/wire/archive/refs/tags/v{NOTE['version']}.zip"])
        self.assertNotIn("x86_64.exe", text)

    def test_the_windows_installer_names_the_source_for_winget(self):
        # On a new Windows 11 the store source fails with a certificate error; winget then installs nothing unless told where from.
        text = (ROOT / "install-wire.ps1").read_text(encoding="utf-8")
        self.assertIn("--id Python.Python.3.13 --source winget ", text)


if __name__ == "__main__":
    main()
