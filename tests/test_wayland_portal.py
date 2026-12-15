"""Wayland portal capture, NV12 frames and `wire --fix-media` (no desktop needed)."""
import os
import sys
import unittest
from pathlib import Path
from unittest import mock

import numpy as np
from av import VideoFrame

import wire
import wire_portal
from wire_webrtc import encoder_input


class PortalParsingTests(unittest.TestCase):
    def test_streams_unwrap_dbus_variants(self):
        results = {"streams": ("a(ua{sv})", [(193, {"pipewire-serial": ("t", 8474), "size": ("(ii)", (1920, 1200)),
                                                    "source_type": ("u", 1)})])}
        streams = wire_portal.parse_streams(results)
        self.assertEqual(streams, [(193, {"pipewire-serial": 8474, "size": (1920, 1200), "source_type": 1})])

    def test_target_prefers_object_serial(self):
        # PipeWire >= 0.3.64 resolves targets by serial; the bare node id gave
        # "target not found" with PipeWire 1.6.
        self.assertEqual(wire_portal.stream_target(193, {"pipewire-serial": 8474}), "target-object=8474")
        self.assertEqual(wire_portal.stream_target(193, {}), "path=193")

    def test_gpu_pipeline_scales_to_nv12_and_caps_rate(self):
        command = wire_portal.gst_command(7, "target-object=5", 1280, 720, 60, "vapostproc")
        text = " ".join(command)
        self.assertIn("pipewiresrc fd=7 target-object=5", text)
        self.assertIn("videorate drop-only=true max-rate=60", text)
        self.assertIn("vapostproc add-borders=true ! video/x-raw,format=NV12,width=1280,height=720", text)
        self.assertEqual(command[-3:], ["fdsink", "fd=1", "sync=false"])

    def test_cpu_pipeline_without_va(self):
        text = " ".join(wire_portal.gst_command(3, "path=1", 640, 360, 30, None))
        self.assertIn("videoconvert ! videoscale add-borders=true", text)
        self.assertNotIn("vapostproc", text)

    def test_va_element_follows_render_node(self):
        with mock.patch.object(wire_portal, "gst_element_available", side_effect=lambda name: name == "varenderD129postproc"):
            self.assertEqual(wire_portal.va_postproc_element("/dev/dri/renderD129"), "varenderD129postproc")
        with mock.patch.object(wire_portal, "gst_element_available", return_value=False):
            self.assertIsNone(wire_portal.va_postproc_element("/dev/dri/renderD128"))

    def test_env_forces_wf_recorder(self):
        with mock.patch.dict(os.environ, {"WAYLAND_DISPLAY": "wayland-1", "WIRE_WAYLAND_CAPTURE": "wf-recorder"}):
            self.assertFalse(wire_portal.available())
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertFalse(wire_portal.available())


class Nv12FrameTests(unittest.TestCase):
    def frame(self, fmt):
        if fmt == "nv12":
            return VideoFrame.from_ndarray(np.zeros((360 * 3 // 2, 640), dtype=np.uint8), format="nv12")
        return VideoFrame(640, 360, "yuv420p")

    def test_portal_nv12_reaches_vaapi_untouched(self):
        frame = self.frame("nv12")
        self.assertIs(encoder_input("h264_vaapi", frame), frame)

    def test_nv12_is_converted_for_software_and_nvenc(self):
        for name in ("libx264", "h264_nvenc"):
            converted = encoder_input(name, self.frame("nv12"))
            self.assertEqual(converted.format.name, "yuv420p")

    def test_yuv420p_still_converted_for_vaapi(self):
        self.assertEqual(encoder_input("h264_vaapi", self.frame("yuv420p")).format.name, "nv12")


class FixMediaTests(unittest.TestCase):
    def status(self, **changes):
        status = {"system": "posix", "render_node": True, "ffmpeg_vaapi": True, "pyav_vaapi": False, "pyav_version": "19.1.0"}
        status.update(changes)
        return status

    def test_rebuild_only_when_it_can_help(self):
        self.assertTrue(wire.vaapi_rebuild_needed(self.status()))
        self.assertFalse(wire.vaapi_rebuild_needed(self.status(pyav_vaapi=True)))
        self.assertFalse(wire.vaapi_rebuild_needed(self.status(ffmpeg_vaapi=False)))
        self.assertFalse(wire.vaapi_rebuild_needed(self.status(render_node=False)))
        self.assertFalse(wire.vaapi_rebuild_needed(self.status(system="nt")))

    def test_pipx_venv_uses_runpip(self):
        with mock.patch.object(sys, "prefix", "/home/u/.local/share/pipx/venvs/wire-messenger"), \
                mock.patch.object(wire.shutil, "which", return_value="/usr/bin/pipx"):
            command = wire.fix_media_command("19.1.0")
        self.assertEqual(command[:3], ["pipx", "runpip", "wire-messenger"])
        self.assertIn("--no-binary", command)
        self.assertEqual(command[-1], "av==19.1.0")

    def test_plain_venv_uses_its_pip(self):
        with mock.patch.object(sys, "prefix", "/tmp/venv"):
            command = wire.fix_media_command("19.1.0")
        self.assertEqual(command[:3], [sys.executable, "-m", "pip"])

    def test_cli_flag_is_handled_before_login(self):
        with mock.patch.object(sys, "argv", ["wire", "--fix-media"]), \
                mock.patch.object(wire, "fix_media", return_value=0) as fix, \
                mock.patch.object(wire, "Wire", side_effect=AssertionError("must not start the client")):
            with self.assertRaises(SystemExit) as exit_:
                wire.main()
        fix.assert_called_once()
        self.assertEqual(exit_.exception.code, 0)

    def test_installer_runs_fix_media(self):
        script = (Path(__file__).resolve().parent.parent / "install-wire.sh").read_text()
        self.assertIn("--fix-media", script)


if __name__ == "__main__":
    unittest.main()
