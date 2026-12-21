import wire_native as wn

SC = b"\x00\x00\x00\x01"
SPS, PPS = SC + b"\x67\x42", SC + b"\x68\xce"
IDR, P = SC + b"\x65\x88\x80", SC + b"\x41\x9a\x80"


def test_split_and_keyframe():
    nals = [n for n in wn.split_nals(SPS + PPS + IDR) if n]
    assert [wn.nal_type(n) for n in nals] == [7, 8, 5]
    assert wn.is_keyframe(SPS + PPS + IDR)
    assert not wn.is_keyframe(P)


def test_windows_command_gpu_path():
    cmd = " ".join(wn.windows_command("ffmpeg", "h264_nvenc", 1, 1920, 1080, 60, 8_000_000))
    assert "ddagrab=output_idx=0:framerate=60:draw_mouse=1" in cmd
    assert "format=nv12" in cmd and "hwdownload" not in cmd
    assert "-bf 0" in cmd


def test_windows_command_scale_fallbacks():
    none = " ".join(wn.windows_command("ffmpeg", "h264_nvenc", 1, 1920, 1080, 60, 8_000_000, scale="none"))
    assert "scale_d3d11" not in none and "hwdownload" not in none
    cpu = " ".join(wn.windows_command("ffmpeg", "h264_nvenc", 1, 1920, 1080, 60, 8_000_000, scale="cpu"))
    assert "hwdownload,format=bgra,scale=1920:1080,format=nv12" in cpu and "scale_d3d11" not in cpu
    assert wn.WINDOWS_SCALE_FALLBACK[0] == "gpu"


import unittest  # noqa: E402


class NativeTests(unittest.TestCase):
    """Run the plain test functions under `python -m unittest discover` (CI)."""


for _name, _fn in list(globals().items()):
    if _name.startswith("test_") and callable(_fn):
        setattr(NativeTests, _name, lambda self, fn=_fn: fn())
