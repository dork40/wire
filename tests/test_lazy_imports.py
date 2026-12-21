"""numpy and prompt_toolkit stay out of an idle `import wire` (~19 MB RSS)."""
import os
import subprocess
import sys
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, ROOT)


class LazyImportTest(unittest.TestCase):
    def run_py(self, code: str) -> str:
        env = dict(os.environ, PYTHONPATH=ROOT)
        return subprocess.run([sys.executable, "-c", code], cwd=ROOT, env=env,
                              capture_output=True, text=True, check=True).stdout.strip()

    def test_import_wire_skips_numpy_and_prompt_toolkit(self):
        try:
            import wire  # noqa: F401  (skip on runners without deps)
        except Exception as exc:
            self.skipTest(f"wire not importable: {exc}")
        out = self.run_py("import sys, wire; print('numpy' in sys.modules, 'prompt_toolkit' in sys.modules)")
        self.assertEqual(out, "False False")

    def test_import_wire_without_pywebrtc_audio(self):
        try:
            import wire  # noqa: F401
        except Exception as exc:
            self.skipTest(f"wire not importable: {exc}")
        out = self.run_py("import sys; sys.modules['pywebrtc_audio'] = None; import wire; "
                          "f = wire.voice_processor_factory({}); print(callable(f))")
        self.assertEqual(out, "True")
        out = self.run_py("import sys, wire; print('pywebrtc_audio' in sys.modules)")
        self.assertEqual(out, "False")

    def test_voicehub_missing_apm_gives_clear_message(self):
        try:
            import wire  # noqa: F401
        except Exception as exc:
            self.skipTest(f"wire not importable: {exc}")
        out = self.run_py(
            "import sys; sys.modules['pywebrtc_audio'] = None; import wire\n"
            "wire._sd = lambda: object(); wire._keyboard = lambda: object()\n"
            "try:\n    wire.VoiceHub({}, lambda: None)\n"
            "except ValueError as e:\n    print('pip install pywebrtc-audio' in str(e))\n")
        self.assertEqual(out, "True")

    def test_lazy_numpy_loads_on_first_use(self):
        try:
            import numpy  # noqa: F401
        except ImportError:
            self.skipTest("numpy missing")
        out = self.run_py("import sys, wire_voice as v; a = v.np.zeros(3, dtype=v.np.int16); "
                          "print('numpy' in sys.modules, a.dtype, v.np.__name__)")
        self.assertEqual(out, "True int16 numpy")

    def test_capture_loader_keeps_patched_backends(self):
        try:
            import wire_webrtc
        except Exception as exc:
            self.skipTest(f"wire_webrtc not importable: {exc}")
        from unittest import mock
        fake = object()
        with mock.patch("wire_webrtc.dxcam", fake):
            wire_webrtc._load_capture_modules()
            self.assertIs(wire_webrtc.dxcam, fake)
        wire_webrtc._load_capture_modules()
        self.assertIsNot(wire_webrtc.sc, wire_webrtc._UNLOADED)

    def test_load_prompt_toolkit_sets_globals(self):
        try:
            import prompt_toolkit  # noqa: F401
            import wire
        except Exception as exc:
            self.skipTest(f"deps missing: {exc}")
        self.assertTrue(wire.load_prompt_toolkit())
        self.assertIsNotNone(wire.PromptSession)
        self.assertIsNotNone(wire.patch_stdout)


if __name__ == "__main__":
    unittest.main()
