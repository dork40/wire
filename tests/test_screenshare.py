import json
import unittest

import wire
from wire_webrtc import AdaptiveBitrate, h264_encoder_candidates, parse_hyprland_clients, scaled_size, select_h264_encoder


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
        self.assertEqual(rate.update(0.0, 20, estimate_bps=2_000_000)[0], 8_000_000)  # clean link: ignored
        self.assertEqual(rate.update(0.05, 20, estimate_bps=2_000_000)[0], 2_000_000)

    def test_rising_rtt_backs_off_before_loss(self):
        rate = AdaptiveBitrate(8_000_000)
        rate.update(0.0, 20)
        self.assertLess(rate.update(0.0, 300)[0], 8_000_000)

    def test_scaled_size_is_even_and_bounded(self):
        self.assertEqual(scaled_size(1920, 1080, 0.75), (1440, 810))
        self.assertEqual(scaled_size(641, 361, 0.1), (320, 180))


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
