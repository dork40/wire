import os
import sys
import unittest

import numpy as np

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import wire_voice as wv  # noqa: E402


def tone(freq=440.0, amp=6000, frames=1):
    t = np.arange(wv.FRAME * frames) / wv.RATE
    return (amp * np.sin(2 * np.pi * freq * t)).astype(np.int16)


class JitterBufferTests(unittest.TestCase):
    def feed(self, jb, seq_ts, t0=0.0, step=0.02):
        for i, (seq, ts) in enumerate(seq_ts):
            jb.push(seq, ts, wv.FLAG_SPEECH, bytes([ts % 256]) * 3, now=t0 + i * step)

    def test_in_order_low_latency(self):
        jb = wv.JitterBuffer()
        kinds = []
        for i in range(1, 20):                    # arrive and play in lockstep
            jb.push(i, i, wv.FLAG_SPEECH, b"a", now=i * 0.02)
            kinds.append(jb.pop()[0])
        self.assertEqual(jb.target, 1)            # clean path => 20 ms buffer
        self.assertEqual(kinds.count("audio"), 19)

    def test_loss_uses_fec_then_plc(self):
        jb = wv.JitterBuffer()
        self.feed(jb, [(1, 1), (2, 2), (4, 4), (5, 5)])  # seq 3 lost
        kinds = [jb.pop() for _ in range(4)]
        self.assertEqual([k for k, _ in kinds], ["audio", "audio", "fec", "audio"])
        self.assertEqual(kinds[2][1], bytes([4]) * 3)   # FEC decodes from the NEXT packet
        self.assertAlmostEqual(jb.loss_percent(), 20.0)
        jb2 = wv.JitterBuffer()
        self.feed(jb2, [(1, 1), (2, 4)])                  # two lost, no following packet for ts 2
        self.assertEqual([jb2.pop()[0] for _ in range(4)], ["audio", "plc", "fec", "audio"])

    def test_reorder_is_not_loss(self):
        jb = wv.JitterBuffer(min_frames=2)
        self.feed(jb, [(1, 1), (3, 3), (2, 2), (4, 4)])
        self.assertEqual(jb.lost, 0)
        self.assertEqual([jb.pop()[0] for _ in range(4)], ["audio"] * 4)

    def test_target_grows_with_jitter(self):
        import random
        rng = random.Random(3)
        jb = wv.JitterBuffer()
        for i in range(1, 100):
            jb.push(i, i, wv.FLAG_SPEECH, b"x", now=i * 0.02 + rng.uniform(0, 0.06))
        self.assertGreaterEqual(jb.target, 3)
        self.assertLessEqual(jb.target, jb.max_frames)

    def test_talkspurt_end_is_silence_not_loss(self):
        jb = wv.JitterBuffer()
        self.feed(jb, [(1, 1), (2, 2)])
        jb.push(3, 3, wv.FLAG_END, b"", now=0.06)
        self.assertEqual([jb.pop()[0] for _ in range(4)], ["audio", "audio", "silence", "silence"])
        self.assertEqual(jb.concealed, 0)
        # Next spurt after DTX gap starts cleanly.
        jb.push(4, 50, wv.FLAG_SPEECH, b"y", now=1.0)
        self.assertEqual(jb.pop(), ("audio", b"y"))

    def test_speech_after_dtx_is_not_dropped_as_late(self):
        jb = wv.JitterBuffer()
        jb.push(1, 1, 0, b"\x08", now=0.0)          # 1-byte DTX packet
        self.assertEqual(jb.pop()[0], "audio")
        for _ in range(5):
            jb.pop()                                 # receiver clock runs on (ahead of sender)
        jb.push(2, 3, wv.FLAG_SPEECH, b"speech", now=0.12)
        self.assertEqual(jb.pop(), ("audio", b"speech"))

    def test_short_spurt_plays_after_target_wait(self):
        jb = wv.JitterBuffer(min_frames=4)
        jb.push(1, 1, wv.FLAG_SPEECH, b"one", now=0.0)
        kinds = [jb.pop()[0] for _ in range(4)]
        self.assertEqual(kinds, ["silence"] * 3 + ["audio"])

    def test_backlog_is_trimmed(self):
        jb = wv.JitterBuffer()
        for i in range(1, 15):     # burst after a stall
            jb.push(i, i, wv.FLAG_SPEECH, b"z", now=1.0)
        for _ in range(5):
            jb.pop()
        self.assertLessEqual(jb.depth(), jb.target + 3)


class CodecAndPlcTests(unittest.TestCase):
    @unittest.skipUnless(wv.libopus(), "libopus not available")
    def test_opus_roundtrip_fec_dtx(self):
        enc, dec = wv.OpusEncoder(48000), wv.OpusDecoder()
        packets = [enc.encode(tone(frames=1)) for _ in range(50)]
        self.assertTrue(all(len(p) < 400 for p in packets))   # ~48 kbps at most, not 768 kbps PCM
        self.assertGreater(sum(map(len, packets)) / len(packets), 20)
        out = dec.decode(packets[10])
        self.assertEqual(out.shape, (wv.FRAME,))
        self.assertGreater(np.abs(out).max(), 1000)
        self.assertGreater(np.abs(dec.decode_fec(packets[11])).max(), 100)
        self.assertEqual(dec.conceal().shape, (wv.FRAME,))
        silent = [enc.encode(np.zeros(wv.FRAME, np.int16)) for _ in range(30)]
        self.assertLessEqual(min(len(p) for p in silent), 3)   # DTX
        enc.set_bitrate(10)
        self.assertEqual(enc.bitrate, wv.MIN_BITRATE)

    def test_pcm_concealment_fades(self):
        plc = wv.PcmConcealer()
        plc.good(tone(amp=10000))
        levels = [np.abs(plc.conceal()).max() for _ in range(4)]
        self.assertTrue(all(b <= a for a, b in zip(levels, levels[1:])))
        self.assertEqual(levels[-1], 0)

    def test_packet_format_and_legacy_detection(self):
        packet = wv.pack(7, 1234, wv.FLAG_SPEECH, b"abc")
        self.assertEqual(wv.unpack(packet), (7, 1234, wv.FLAG_SPEECH, b"abc"))
        legacy = wv.MAGIC + bytes(wv.LEGACY_PCM_BYTES - 3)
        self.assertIsNone(wv.unpack(legacy))
        remote = wv.Remote("old", opus=False)
        for _ in range(3):
            remote.push(tone().tobytes())
        self.assertGreater(np.abs(remote.render()).max(), 1000)


class VadTests(unittest.TestCase):
    def test_silence_noise_and_speech(self):
        vad = wv.Vad()
        rng = np.random.default_rng(1)
        for _ in range(50):
            self.assertFalse(vad.update((rng.normal(0, 30, wv.FRAME)).astype(np.int16)))
        self.assertTrue(vad.update(tone(amp=5000)))
        self.assertTrue(vad.update(np.zeros(wv.FRAME, np.int16)))  # hangover
        for _ in range(20):
            vad.update(np.zeros(wv.FRAME, np.int16))
        self.assertFalse(vad.active)

    def test_rnn_probability_vetoes_noise_bursts(self):
        vad = wv.Vad(hangover_frames=0)
        for _ in range(20):
            vad.update(np.zeros(wv.FRAME, np.int16))
        self.assertFalse(vad.update(tone(amp=200), probability=0.05))
        self.assertTrue(vad.update(tone(amp=200), probability=0.9))


class MixTests(unittest.TestCase):
    def test_sum_gain_and_limit(self):
        a, b = tone(amp=1000), tone(300, amp=1000)
        self.assertTrue(np.array_equal(wv.mix([a, b]), (a.astype(np.int32) + b).astype(np.int16)))
        self.assertTrue(np.array_equal(wv.mix([a], [0.0]), np.zeros(wv.FRAME, np.int16)))
        self.assertEqual(int(np.abs(wv.mix([a], [0.5]).astype(np.int32) - a // 2).max()) <= 1, True)
        loud = wv.mix([tone(amp=30000)] * 3)
        self.assertLessEqual(int(np.abs(loud.astype(np.int32)).max()), 32767)
        self.assertGreater(int(np.abs(loud.astype(np.int32)).max()), 30000)   # limited, not wrapped
        self.assertEqual(wv.mix([]).shape, (wv.FRAME,))

    def test_bitrate_policy(self):
        self.assertEqual(wv.choose_bitrate(0, 2, 5), 64000)
        self.assertEqual(wv.choose_bitrate(3, 2, 5), 40000)
        self.assertEqual(wv.choose_bitrate(15, 50, 500), 32000)


class EngineLoopbackTests(unittest.TestCase):
    class Pass:
        speech_probability = 0.9

        def process(self, near, far):
            return near

    def test_group_mix_mute_deafen_and_latency(self):
        settings = {"voice_mode": "open", "voice_volumes": {"bob": 50}}
        engines = {n: wv.VoiceEngine(settings, self.Pass, sd=None, notify=lambda _m: None) for n in ("ann", "bob", "cat")}
        for name, engine in engines.items():
            for other in engines:
                if other != name:
                    engine.add(other, lambda data, o=other, me=name: engines[o].receive(me, data), opus=True)
        click = np.zeros(wv.FRAME, np.int16); click[100:196] = tone(1000, 3000)[:96]
        engines["ann"].process_capture(tone(amp=4000))
        engines["bob"].process_capture(tone(300, amp=4000))
        first = engines["cat"].render()            # both arrive, mixed, 1-frame buffer
        self.assertGreater(np.abs(first).max(), 1000)
        self.assertEqual(engines["cat"].remotes["bob"].volume, 0.5)
        self.assertIn("ann", engines["cat"].speaking_names())
        engines["ann"].muted = True
        self.assertIsNone(engines["ann"].process_capture(tone(amp=4000)))
        engines["cat"].deafened = True
        engines["bob"].process_capture(tone(amp=4000))
        self.assertEqual(int(np.abs(engines["cat"].render()).max()), 0)
        self.assertTrue(any("opus" in line for line in engines["cat"].stats_lines()))
        for e in engines.values():
            e.close()

    def test_measured_sound_delay_survives_a_settings_change(self):
        """The echo canceller needs the delay measured when the devices were opened."""
        class Stream:
            latency, active = 0.05, True

            def __init__(self, **_options):
                pass

            start = abort = close = lambda self: None

        class Sound:
            RawInputStream = RawOutputStream = Stream

        class Processor(self.Pass):
            stream_delay_ms = 40

        engine = wv.VoiceEngine({"voice_mode": "open"}, Processor, sd=Sound, notify=lambda _m: None)
        self.addCleanup(engine.close)
        self.assertEqual(engine.processor.stream_delay_ms, 120)
        before = engine.processor
        engine.apply_settings()
        self.assertIsNot(engine.processor, before)
        self.assertEqual(engine.processor.stream_delay_ms, 120)


if __name__ == "__main__":
    unittest.main()
