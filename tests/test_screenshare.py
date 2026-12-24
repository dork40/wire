import json
import unittest
from unittest import mock

import os as _os
import sys as _sys

# Test the checkout, not a wire installed in site-packages.
_sys.path.insert(0, _os.path.join(_os.path.dirname(__file__), ".."))

import wire
import wire_webrtc
from wire_webrtc import QualityLadder, AdaptiveBitrate, capture_overloaded, h264_encoder_candidates, interval_loss, parse_hyprland_clients, scaled_size, select_h264_encoder


class EncoderSelectionTests(unittest.TestCase):
    def test_windows_order_filters_to_available_encoders(self):
        names = h264_encoder_candidates("Windows", ["libx264", "h264_qsv", "h264_amf"])
        self.assertEqual(names, ["h264_amf", "h264_qsv"])

    def test_linux_prefers_vaapi(self):
        self.assertEqual(h264_encoder_candidates("Linux", ["h264_nvenc", "h264_vaapi"]), ["h264_vaapi", "h264_nvenc"])

    def test_first_working_encoder_wins(self):
        self.assertEqual(select_h264_encoder(["h264_nvenc", "h264_amf"], lambda name: name == "h264_amf"), "h264_amf")

    def test_failing_or_raising_probes_fall_back_to_x264(self):
        def probe(name):
            if name == "h264_nvenc":
                raise RuntimeError("no driver")
            return False
        self.assertEqual(select_h264_encoder(["h264_nvenc", "h264_qsv"], probe), "libx264")
        self.assertEqual(select_h264_encoder([], probe), "libx264")


class AdaptiveBitrateTests(unittest.TestCase):
    def test_clean_link_stays_at_target(self):
        rate = AdaptiveBitrate(8_000_000)
        for _ in range(10):
            bitrate, scale = rate.update(0.0, 20)
        self.assertEqual((bitrate, scale), (8_000_000, 1.0))

    def test_heavy_loss_cuts_rate_then_resolution(self):
        rate = AdaptiveBitrate(8_000_000)
        scales = [rate.update(0.3, 30)[1] for _ in range(12)]
        self.assertLess(rate.bitrate, 8_000_000 * 0.35)
        self.assertGreaterEqual(rate.bitrate, rate.min_bitrate)
        self.assertLess(scales[-1], 1.0)

    def test_recovers_slowly_after_loss(self):
        rate = AdaptiveBitrate(8_000_000)
        for _ in range(12):
            rate.update(0.3, 30)
        low = rate.bitrate
        rate.update(0.0, 30)
        self.assertGreater(rate.bitrate, low)
        self.assertLess(rate.bitrate, low * 1.2)
        for _ in range(60):
            rate.update(0.0, 30)
        self.assertEqual((rate.bitrate, rate.scale), (8_000_000, 1.0))

    def test_bandwidth_estimate_caps_rate(self):
        rate = AdaptiveBitrate(8_000_000)
        for _ in range(3):
            rate.update(0.0, 20)
        self.assertEqual(rate.update(0.0, 20, estimate_bps=2_000_000)[0], 8_000_000)  # clean link: ignored
        self.assertEqual(rate.update(0.05, 20, estimate_bps=2_000_000)[0], 2_000_000)

    def test_rising_rtt_backs_off_before_loss(self):
        rate = AdaptiveBitrate(8_000_000)
        rate.update(0.0, 20)
        self.assertLess(rate.update(0.0, 300)[0], 8_000_000)

    def test_begins_low_and_doubles_until_something_is_too_much(self):
        rate = AdaptiveBitrate(20_000_000)
        self.assertEqual(rate.bitrate, 1_000_000)
        self.assertEqual([rate.update(0.0, 20)[0] // 1_000_000 for _ in range(5)], [2, 4, 8, 16, 20])
        weak = AdaptiveBitrate(20_000_000)
        weak.update(0.0, 90)
        weak.update(0.0, 95)
        self.assertEqual(weak.update(0.0, 900)[0], 1_000_000)  # 4 Mbit/s was too much, and so was 2
        self.assertLess(weak.update(0.0, 95)[0], 1_100_000)  # no more doubling
        self.assertEqual(AdaptiveBitrate(600_000).bitrate, 600_000)

    def test_scaled_size_is_even_and_bounded(self):
        self.assertEqual(scaled_size(1920, 1080, 0.75), (1440, 810))
        self.assertEqual(scaled_size(641, 361, 0.1), (320, 180))


class ShareStartTests(unittest.TestCase):
    def share(self):
        share = wire_webrtc.WebRTCShare(lambda _: None, lambda _: None, lambda _: None, 1920, 1080, 60, bitrate=8_000_000, hardware=False, adaptive=True)
        self.addCleanup(share.close)
        return share

    def test_the_automatic_size_begins_small_and_goes_along_with_the_bitrate(self):
        share = self.share()
        self.assertEqual((share.width, share.height, share.fps), (960, 540, 30))
        self.assertEqual(share.offered, (1920, 1080, 60))  # what the other side is told
        share.capture = mock.Mock(fps=30)
        sizes = []
        for _ in range(5):
            share._step_ladder(0.0, share.rate.update(0.0, 20)[0])
            sizes.append((share.width, share.height, share.fps))
        self.assertEqual(sizes, [(960, 540, 30), (1280, 720, 30), (1600, 900, 30), (1920, 1080, 60), (1920, 1080, 60)])

    def test_the_size_falls_back_at_once_when_the_climb_was_too_much(self):
        share = self.share()
        share.capture = mock.Mock(fps=30)
        for rtt in (90, 95, 95):
            share._step_ladder(0.0, share.rate.update(0.0, rtt)[0])
        self.assertEqual(share.height, 900)
        share._step_ladder(0.0, share.rate.update(0.0, 900)[0])
        self.assertEqual(share.height, 540)

    def test_the_video_engine_gets_no_small_pictures_and_no_little_bitrate(self):
        asked = []

        def configure(name, width, height, bitrate, fps=None):
            asked.append(name)
            raise KeyboardInterrupt  # far enough

        frame = lambda width, height: wire_webrtc.VideoFrame(width, height, "yuv420p")
        with mock.patch.object(wire_webrtc, "_configure_h264_context", configure), \
                mock.patch.object(wire_webrtc, "probe_h264_hardware", lambda: "h264_vaapi"), \
                mock.patch.object(wire_webrtc, "_PREFER_H264_HARDWARE", True):
            for bitrate, size in ((1_000_000, (1920, 1080)), (8_000_000, (960, 540)), (8_000_000, (1920, 1080))):
                encoder = wire_webrtc.aiortc_h264.H264Encoder()
                wire_webrtc.set_encoder_bitrate(encoder, bitrate)
                with self.assertRaises(KeyboardInterrupt):
                    list(encoder._encode_frame(frame(*size), True))
        self.assertEqual(asked, ["libx264", "libx264", "h264_vaapi"])


class WindowListingTests(unittest.TestCase):
    def test_hyprland_clients_parse_titles_and_geometry(self):
        text = json.dumps([
            {"title": "Firefox", "at": [10, 20], "size": [800, 600], "mapped": True, "hidden": False},
            {"title": "Firefox", "at": [0, 0], "size": [100, 100]},
            {"title": "", "at": [0, 0], "size": [100, 100]},
            {"title": "hidden", "at": [0, 0], "size": [100, 100], "hidden": True},
            {"title": "Wire screen share - ann", "at": [0, 0], "size": [100, 100]},
            {"title": "broken", "at": [0], "size": [100, 100]},
        ])
        self.assertEqual(parse_hyprland_clients(text), {"Firefox": "10,20 800x600", "Firefox (2)": "0,0 100x100"})

    def test_bad_json_is_empty(self):
        self.assertEqual(parse_hyprland_clients("not json"), {})
        self.assertEqual(parse_hyprland_clients("{}"), {})

    def test_share_options(self):
        windows = lambda: ["Notepad", "Steam - Library"]
        self.assertEqual(wire.parse_share_options("--fps 60 --window 2 --audio", windows),
                         {"fps": 60, "window": "Steam - Library", "audio": True})
        self.assertEqual(wire.parse_share_options('--window "note"', windows), {"window": "Notepad"})
        self.assertEqual(wire.parse_share_options("--monitor 2 --no-audio"), {"monitor": 2, "audio": False})
        for bad in ("--fps 45", "--window nothing", "--monitor x", "--bogus"):
            with self.assertRaises(ValueError):
                wire.parse_share_options(bad, windows)


class HelpTests(unittest.TestCase):
    def test_help_groups_and_details(self):
        text = wire.render_help()
        for title in ("CHAT", "FILES & MEDIA", "CALLS & SCREEN SHARE", "GROUPS", "PEOPLE & SECURITY", "ACCOUNT & SETTINGS"):
            self.assertIn(title, text)
        self.assertIn("--fps 60", wire.render_help("share"))
        self.assertIn("/send", wire.render_help("/sendfile"))
        self.assertIn("/ping", wire.render_help("ping"))
        self.assertIn("no help", wire.render_help("zzz"))


if __name__ == "__main__":
    unittest.main()


class ShareAdaptationNoiseTests(unittest.TestCase):
    def test_static_desktop_loss_sample_is_ignored(self):
        self.assertEqual(interval_loss(3, 10, 0.3), 0.0)
        self.assertAlmostEqual(interval_loss(30, 300, 0.0), 0.1)

    def test_sustainable_1080p60_capture_is_not_overloaded(self):
        self.assertFalse(capture_overloaded(11.6, 59.9, 60))
        self.assertTrue(capture_overloaded(25.0, 38.0, 60))


class ShareViewerBackendTests(unittest.TestCase):
    def test_accept_refuses_when_no_viewer_toolkit(self):
        from unittest import mock
        app = wire.Wire.__new__(wire.Wire)
        app.pending_shares = {"abc123": {"from": "bob", "offer": {"id": "abc123"}}}
        with mock.patch.object(wire, "screen_viewer_backend", return_value=None):
            with self.assertRaisesRegex(ValueError, "pygame-ce"):
                app.answer_share_offer("abc123", True)
        self.assertIn("abc123", app.pending_shares)


class QualityLadderTests(unittest.TestCase):
    def test_initial_level_follows_bandwidth_and_encoder(self):
        self.assertEqual(QualityLadder().initial(30_000_000, True)[:3], (2560, 1440, 60))
        self.assertEqual(QualityLadder().initial(30_000_000, False)[:3], (1920, 1080, 60))
        self.assertEqual(QualityLadder().initial(7_000_000, True)[:3], (1600, 900, 30))
        self.assertEqual(QualityLadder().initial(100_000, True)[:3], (960, 540, 30))
        # A slow software encoder (20 ms per 720p frame) cannot do 1080p60.
        self.assertEqual(QualityLadder().initial(30_000_000, False, encode_ms=20)[:3], (1280, 720, 30))

    def test_caps_to_source_size(self):
        ladder = QualityLadder(1920, 1080)
        self.assertEqual(ladder.initial(50_000_000, True)[:3], (1920, 1080, 60))

    def test_steps_down_on_sustained_trouble_only(self):
        ladder = QualityLadder()
        ladder.initial(20_000_000, True)
        self.assertEqual(ladder.label, "1080p60")
        self.assertIsNone(ladder.update(loss=0.2))
        self.assertIsNone(ladder.update())  # one bad second is not sustained
        self.assertIsNone(ladder.update(encode_overrun=True))
        self.assertEqual(ladder.update(congested=True)[:3], (1920, 1080, 30))
        self.assertEqual(ladder.label, "1080p30")

    def test_steps_up_after_stable_period_with_headroom(self):
        ladder = QualityLadder()
        ladder.initial(9_000_000, True)
        self.assertEqual(ladder.label, "1080p30")
        for _ in range(QualityLadder.UP_AFTER - 1):
            self.assertIsNone(ladder.update(bitrate_bps=20_000_000))
        self.assertEqual(ladder.update(bitrate_bps=20_000_000)[:3], (1920, 1080, 60))
        for _ in range(QualityLadder.UP_AFTER):
            ladder.update(bitrate_bps=16_000_000)  # not enough for 1440p60
        self.assertEqual(ladder.label, "1080p60")


class ShareOptionTests(unittest.TestCase):
    def test_quality_and_resolution_options(self):
        self.assertEqual(wire.parse_share_options("--quality auto"), {"quality": "auto"})
        self.assertEqual(wire.parse_share_options("--res 1080p --fps 60"), {"res": (1920, 1080), "fps": 60})
        self.assertEqual(wire.parse_share_options("--res 2560x1440")["res"], (2560, 1440))
        with self.assertRaises(ValueError):
            wire.parse_share_options("--quality best")

    def test_failed_step_up_backs_off_instead_of_pumping(self):
        ladder = QualityLadder()
        ladder.initial(9_000_000, True)
        changes = 0
        for second in range(200):
            # 1080p60 overruns the encoder; 1080p30 is fine.
            overrun = ladder.label == "1080p60"
            if ladder.update(encode_overrun=overrun, bitrate_bps=20_000_000):
                changes += 1
        self.assertLessEqual(changes, 8)


class ScreenTrackPacingTests(unittest.TestCase):
    def test_jittered_60fps_capture_is_not_decimated(self):
        import random
        from wire_webrtc import next_send_time
        rng = random.Random(1)
        interval = 1 / 60
        arrivals = [i * interval + rng.uniform(0, 0.006) for i in range(600)]
        sent, next_at, index = 0, 0.0, 0
        now = 0.0
        while index < len(arrivals):
            # The track polls every 2 ms and takes the newest frame.
            now = max(now + 0.002, next_at)
            newest = None
            while index < len(arrivals) and arrivals[index] <= now:
                newest = index
                index += 1
            if newest is not None:
                sent += 1
                next_at = next_send_time(now, interval)
        self.assertGreater(sent / len(arrivals), 0.95)
