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
    assert "hwdownload,format=bgra,scale=1920:1080:force_original_aspect_ratio=decrease" in cpu and "scale_d3d11" not in cpu


def test_windows_candidates():
    built = ["h264_nvenc", "h264_amf", "h264_qsv"]
    # The display's own size needs no scaling: straight zero-copy first.
    assert wn.windows_candidates(built, 0, 0, (2560, 1440))[0] == ("h264_nvenc", "none")
    assert wn.windows_candidates(built, 1920, 1080, (1920, 1080))[0] == ("h264_nvenc", "none")
    # An explicit smaller size is honoured even when GPU scaling is broken.
    plan = wn.windows_candidates(built, 1920, 1080, (2560, 1440))
    assert plan[:2] == [("h264_nvenc", "gpu"), ("h264_nvenc", "cpu")]
    # FFmpeg lists encoders this GPU may not have; software comes last.
    assert ("h264_amf", "cpu") in plan and plan[-1] == ("libx264", "cpu")


def test_auto_levels_and_fit():
    assert wn.auto_level(12_000_000) == (0, 60)
    assert wn.auto_level(3_000_000) == (1080, 60)
    assert wn.auto_level(1_500_000) == (720, 60)
    assert wn.auto_level(800_000) == (540, 30)
    assert wn.fit_height((2560, 1440), 1080) == (1920, 1080)
    assert wn.fit_height((2560, 1600), 1080) == (1728, 1080)
    assert wn.fit_height((1920, 1080), 1080) == (0, 0)


def test_rate_steps():
    rate = wn.NativeRate(12_000_000)
    assert rate.update(12_000_000, 0.09, 5) is None  # one bad second is noise
    assert rate.update(12_000_000, 0.09, 5) == 8_400_000
    rate = wn.NativeRate(12_000_000)
    assert [rate.update(12_000_000, 0.04, 5) for _ in range(5)] == [None] * 5  # Wi-Fi noise, no queue
    assert rate.update(12_000_000, 0.0, 60) is None
    assert rate.update(12_000_000, 0.0, 60) == 8_400_000  # 55 ms of queue on a LAN
    rate = wn.NativeRate(12_000_000, lan=False)
    rate.update(12_000_000, 0.04, 50)
    assert rate.update(12_000_000, 0.04, 50) == 8_400_000
    rate = wn.NativeRate(12_000_000)
    assert rate.update(12_000_000, 0.3, 5) == 6_000_000  # heavy loss: at once
    rate = wn.NativeRate(12_000_000)
    steps = [rate.update(6_000_000, 0.0, 5) for _ in range(6)]
    assert steps[:5] == [None] * 5 and steps[5] == 8_100_000
    rate = wn.NativeRate(4_000_000, lan=False)
    rate.update(4_000_000, 0.0, 60)
    rate.update(4_000_000, 0.0, 600)
    assert rate.update(4_000_000, 0.0, 700) == 2_800_000  # bufferbloat, no loss


import sys  # noqa: E402
import time  # noqa: E402
import unittest  # noqa: E402
from unittest import mock  # noqa: E402

STREAM = (
    "import sys,time\n"
    "S=b'\\0\\0\\0\\1'\n"
    "for i in range(%d):\n"
    "    sys.stdout.buffer.write(S+b'\\x67\\x42'+S+b'\\x68\\xce'+S+b'\\x65\\x88\\x80'+bytes([%d+1]*4)); sys.stdout.buffer.flush(); time.sleep(.02)\n")


def streaming(count, tag=1):
    return [sys.executable, "-c", STREAM % (count, tag)]


DEAD = [sys.executable, "-c", "import sys; sys.stderr.write('no such GPU'); sys.exit(1)"]


class Helper(wn.NativeEncoderProcess):
    """Candidates are plain commands instead of FFmpeg invocations."""

    def __init__(self, commands):
        super().__init__(0, 0, 60, 1_000_000)
        self.commands = commands

    def command(self):
        plan = [(name, "") for name in self.commands if (name, "") not in self.broken]
        if not plan:
            return None
        self.choice = plan[0]
        self.encoder = self.choice[0]
        return self.commands[self.encoder]


def wait_for(check, timeout=15):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if check():
            return True
        time.sleep(0.02)
    return False


class HelperProcessTests(unittest.TestCase):
    def helper(self, commands):
        helper = Helper(commands)
        self.addCleanup(helper.close)
        return helper.start()

    def test_moves_on_to_the_next_encoder(self):
        helper = self.helper({"nvenc": DEAD, "amf": streaming(500)})
        self.assertTrue(helper.wait_ready(15))
        self.assertEqual(helper.encoder, "amf")

    def test_reports_failure_when_nothing_works(self):
        helper = self.helper({"nvenc": DEAD, "amf": DEAD})
        self.assertFalse(helper.wait_ready(15))
        self.assertTrue(helper.failed.is_set())
        self.assertIn("no such GPU", helper.error)

    def test_comes_back_after_the_desktop_was_taken_away(self):
        helper = self.helper({"nvenc": streaming(5)})  # exits after 5 frames
        self.assertTrue(helper.wait_ready(15))
        self.assertTrue(wait_for(lambda: helper.restarts >= 2 and helper.frames > 6))
        self.assertFalse(helper.failed.is_set())

    def test_new_settings_do_not_interrupt_the_picture(self):
        helper = self.helper({"nvenc": streaming(1000)})
        self.assertTrue(helper.wait_ready(15))
        first = helper.process
        helper.commands = {"nvenc": [sys.executable, "-c", "import time; time.sleep(.5)\n" + STREAM % (1000, 2)]}
        helper.restart(bitrate=500_000)
        self.assertIs(helper.process, first)  # still feeding while the new one starts
        self.assertTrue(wait_for(lambda: helper.process is not first))
        self.assertTrue(wait_for(lambda: first.poll() is not None))
        self.assertEqual(helper.bitrate, 500_000)

    def test_close_leaves_no_process(self):
        helper = self.helper({"nvenc": streaming(1000)})
        self.assertTrue(helper.wait_ready(15))
        process = helper.process
        helper.close()
        self.assertIsNotNone(process.poll())

    def test_backlog_starts_at_the_newest_keyframe(self):
        helper = wn.NativeEncoderProcess(0, 0, 60, 1)
        for item in ((b"k1", True), (b"p1", False), (b"k2", True), (b"p2", False)):
            helper.units.put((*item, 0.0))
        helper.drop_backlog()
        self.assertEqual([helper.units.get_nowait()[0] for _ in range(2)], [b"k2", b"p2"])
        helper.resync()
        helper._deliver(b"p3", False, 0.0)
        self.assertTrue(helper.units.empty())  # wait for a keyframe after a pause


class EngineChoiceTests(unittest.TestCase):
    """Native is the default; the built-in engine takes over by itself."""

    def engine_for(self, options=None, settings=None, unavailable=None):
        import wire
        from test_two_way_share import FakePeer, FakeShare
        seen = []

        class Share(FakeShare):
            def __init__(self, *args, **kwargs):
                super().__init__()
                seen.append(args[14])
        app = wire.Wire()
        app.settings.update({"stream_codec": "auto", "stream_hardware": True, "stream_source": "monitor", **(settings or {})})
        with mock.patch.object(wire, "WebRTCShare", Share), mock.patch.object(wire, "say"), \
             mock.patch.object(wire, "native_share_available", lambda: unavailable), \
             mock.patch.object(wire, "wayland_capture_available", lambda: True):
            app.start_share(FakePeer(), {"monitor": 1, **(options or {})})
        return seen[0]

    def test_default_engine(self):
        self.assertEqual(self.engine_for(), "native")
        self.assertEqual(self.engine_for({"engine": "legacy"}), "legacy")
        self.assertEqual(self.engine_for(settings={"stream_codec": "VP8"}), "legacy")
        self.assertEqual(self.engine_for(settings={"stream_hardware": False}), "legacy")

    def test_falls_back_when_the_helper_never_delivers(self):
        import wire_webrtc
        states = []
        media = wire_webrtc.WebRTCShare(lambda _: None, lambda _: None, states.append, 1280, 720, 30, engine="native")
        self.addCleanup(media.close)
        with mock.patch.object(wn, "native_available", lambda: None), \
             mock.patch.object(wn, "NativeEncoderProcess", lambda *_a: Helper({"nvenc": DEAD})), \
             mock.patch.object(wire_webrtc.LatestFrameCapture, "start", lambda _s: None):
            offer = media.call(media.offer()).result(timeout=30)
        self.assertEqual(offer["engine"], "legacy")
        self.assertIsNone(media.native)
        self.assertIsNotNone(media.capture)
        self.assertEqual((media.width, media.height, media.fps), (1280, 720, 30))
        self.assertTrue(any("no such GPU" in line and "built-in engine" in line for line in states), states)

    def test_pause_applies_to_a_native_share(self):
        import wire
        app = wire.Wire()
        calls = []
        app.webrtc_shares = {"a": mock.Mock(capture=None, native=object(), set_paused=calls.append)}
        with mock.patch.object(wire, "say"):
            app.pause_screen_share(True)
            app.pause_screen_share(False)
        self.assertEqual(calls, [True, False])


    def test_quality_max(self):
        import wire
        self.assertEqual(wire.parse_share_options("--quality max --fps 120"), {"quality": "max", "fps": 120})
        self.assertIn("--quality max", wire.HELP_DETAILS["share"])
        import wire_webrtc

        class Started:
            encoder, error = "fake", ""
            made = []

            def __init__(self, *args): self.made.append(args)
            def start(self): return self
            def wait_ready(self, _t): return True
            def close(self): pass
        for asked, expected in ((0, 144), (120, 120)):
            media = wire_webrtc.WebRTCShare(lambda _: None, lambda _: None, lambda _: None, 1920, 1080, asked, engine="native", maximum=True)
            self.addCleanup(media.close)
            with mock.patch.object(wn, "native_available", lambda: None), mock.patch.object(wn, "NativeEncoderProcess", Started), \
                 mock.patch.object(wn, "refresh_rate", lambda _m: 144), mock.patch.object(wn, "monitor_size", lambda _m: (2560, 1440)):
                self.assertTrue(media.call(media._start_native()).result(timeout=10))
            self.assertEqual(Started.made[-1][:4], (0, 0, expected, 50_000_000))
            self.assertEqual((media.width, media.height, media.fps), (2560, 1440, expected))
            media.native = None


def packets(sizes, start=65500):
    """Frames of the given packet counts as (sequence number, marker, data)."""
    from types import SimpleNamespace
    number, made = start, []
    for frame, count in enumerate(sizes):
        for index in range(count):
            made.append(SimpleNamespace(sequence_number=number & 0xFFFF, marker=int(index == count - 1),
                                        timestamp=frame * 1500, _data=b"%d" % frame))
            number += 1
    return made


class JitterTests(unittest.TestCase):
    def buffer(self):
        self.clock, self.asked = 0.0, []
        return wn.ShareJitterBuffer(self.asked.append, now=lambda: self.clock)

    def test_reordered_and_recovered_packets(self):
        buffer, made = self.buffer(), packets([3, 3, 3])
        out = []
        for index in (0, 2, 1, 3, 5, 6, 7, 8, 4):  # 4 arrives last, as a retransmission
            out += buffer.add(made[index])[1]
        self.assertEqual([frame.data for frame in out], [b"000", b"111", b"222"])
        self.assertEqual(buffer.abandoned, 0)

    def test_asks_again_then_moves_on_quickly(self):
        buffer, made = self.buffer(), packets([1] * 40)
        out, moved = [], None
        for index, packet in enumerate(made):
            self.clock = index / 60
            if index == 5:
                continue
            lost, frames = buffer.add(packet)
            if lost and moved is None:
                moved = self.clock
            out += [frame.data for frame in frames]
        self.assertLess(moved - 5 / 60, 0.2)  # aiortc's own buffer waits a full second
        self.assertGreaterEqual(len(self.asked), 2)
        self.assertEqual(out[:7], [b"0", b"1", b"2", b"3", b"4", b"", b"6"])  # b"" marks the hole
        self.assertEqual(out[-1], b"39")

    def test_retransmission_history_covers_a_fast_share(self):
        from aiortc import rtcrtpreceiver, rtcrtpsender
        wn.widen_retransmission()
        self.assertGreaterEqual(rtcrtpsender.RTP_HISTORY_SIZE, 4096)
        self.assertEqual(rtcrtpsender.RTP_HISTORY_SIZE, rtcrtpreceiver.RTP_HISTORY_SIZE)
        self.assertEqual(65536 % rtcrtpsender.RTP_HISTORY_SIZE, 0)


class SmoothnessTests(unittest.TestCase):
    def test_playout_evens_out_clumps(self):
        import random
        noise = random.Random(1)
        playout, shown = wn.Playout(), []
        for frame in range(600):
            sent = frame / 60
            arrival = 100 + sent + (0.030 if frame % 20 == 0 else noise.random() * 0.004)
            shown.append(max(arrival, playout.due(int(sent * 90_000), arrival)))
        gaps = [b - a for a, b in zip(shown[300:], shown[301:])]
        self.assertLess(max(gaps), 0.022)
        self.assertLess(playout.delay, 0.045)

    def test_pacer_spreads_a_keyframe(self):
        import asyncio
        sent = []

        class Transport:
            async def _send_rtp(self, data):
                sent.append(time.perf_counter())
        pacer = wn.Pacer(Transport())
        pacer.frame(200_000, 60, 12_000_000)

        async def frame():
            for _ in range(166):
                await pacer.send_paced(b"x" * 1200)
        asyncio.run(frame())
        self.assertGreater(sent[-1] - sent[0], 0.006)
        self.assertLess(sent[-1] - sent[0], 0.060)


class SinkTests(unittest.TestCase):
    def test_each_viewer_keeps_its_own_stream(self):
        import threading
        from types import SimpleNamespace
        from aiortc import rtcrtpreceiver
        wn.install_receiver_hook()
        codec = SimpleNamespace(name="H264")
        one, two = object(), object()
        got = []

        def decoder():
            made = rtcrtpreceiver.get_decoder(codec)
            got.append(getattr(made, "sink", None))
        for sink in (one, two, None):
            if sink is not None:
                wn.register_sink(sink)
            worker = threading.Thread(target=decoder); worker.start(); worker.join()
        for sink in (one, two):
            wn.unregister_sink(sink)
        self.assertIs(got[0], one)
        self.assertIs(got[1], two)
        self.assertFalse([v for v in wn._SINKS.values() if v in (one, two)])


class NativeTests(unittest.TestCase):
    """Run the plain test functions under `python -m unittest discover` (CI)."""


for _name, _fn in list(globals().items()):
    if _name.startswith("test_") and callable(_fn):
        setattr(NativeTests, _name, lambda self, fn=_fn: fn())
