"""Measure Wire voice latency and quality through the real codec/jitter-buffer path.

Two in-process endpoints (sender VoiceEngine -> network model -> receiver
VoiceEngine) run on a virtual 20 ms clock, so results are reproducible and no
sound devices are needed.  The network model adds base delay, random jitter
and random loss (the same impairments `tc netem` would apply).

Measures:
  * pipeline latency of a quiet click (capture block -> encode -> network ->
    jitter buffer -> playout block), excluding sound-card buffers which are
    reported separately by `/voice stats` on a live call;
  * quality: PESQ (wideband, if the optional `pesq` + `scipy` packages are
    installed) and SNR of the received audio vs the loss-free Opus decode.

    python scripts/voice_loopback.py [--loss 5] [--jitter 20] [--delay 2]
"""
from __future__ import annotations

import argparse
import os
import random
import shutil
import subprocess
import sys
import tempfile
import wave

import numpy as np

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import wire_voice as wv  # noqa: E402

FRAME = wv.FRAME


class PassProcessor:
    speech_probability = 0.9

    def process(self, near, far):
        return near


def speech_reference(seconds: float = 8.0) -> np.ndarray:
    """Real TTS speech when espeak-ng is installed, else a voiced synthetic signal."""
    exe = shutil.which("espeak-ng") or shutil.which("espeak")
    if exe:
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "s.wav")
            text = ("The quick brown fox jumps over the lazy dog. Wire voice calls should sound clear "
                    "even when the network drops a few packets. Testing one two three.")
            subprocess.run([exe, "-w", path, "-s", "150", text], check=True, capture_output=True)
            with wave.open(path) as w:
                rate, data = w.getframerate(), np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16)
            x = np.interp(np.arange(0, len(data) * 48000 // rate), np.arange(len(data)) * 48000 / rate, data.astype(np.float32))
            x = x[: int(seconds * 48000)]
            return (x / max(1.0, np.max(np.abs(x))) * 8000).astype(np.int16)
    t = np.arange(int(seconds * 48000)) / 48000
    f0 = 120 + 30 * np.sin(2 * np.pi * 0.7 * t)
    phase = np.cumsum(2 * np.pi * f0 / 48000)
    voiced = sum(np.sin(k * phase) / k for k in range(1, 30))
    envelope = (np.sin(2 * np.pi * 2.5 * t) > -0.3).astype(np.float32)
    return (voiced * envelope * 2500).astype(np.int16)


def run(signal: np.ndarray, loss: float, jitter_ms: float, delay_ms: float, seed: int = 1, playout_phase_ms: float = 7.0):
    rng = random.Random(seed)
    settings = {"voice_mode": "open"}
    tx = wv.VoiceEngine(settings, PassProcessor, sd=None, notify=lambda _m: None)
    rx = wv.VoiceEngine(settings, PassProcessor, sd=None, notify=lambda _m: None)
    tx.vad.update = lambda frame, probability=None: True   # measure the codec path, not VAD gating
    in_flight: list[tuple[float, bytes]] = []
    tx.add("rx", lambda data: in_flight.append((now_ms + delay_ms + rng.expovariate(1 / jitter_ms) if jitter_ms else now_ms + delay_ms, data)) if rng.random() >= loss / 100 else None, True)
    rx.add("tx", lambda data: None, True)
    remote = rx.remotes["tx"]
    frames = len(signal) // FRAME
    out = []
    now_ms = 0.0
    for k in range(frames + 30):
        # Capture finishes at the end of block k.
        now_ms = (k + 1) * wv.FRAME_MS
        block = signal[k * FRAME:(k + 1) * FRAME] if k < frames else np.zeros(FRAME, dtype=np.int16)
        tx.process_capture(block)
        play_at = now_ms + playout_phase_ms
        for arrival, data in sorted(in_flight):
            if arrival <= play_at:
                remote.push(data, now=arrival / 1000)
        in_flight[:] = [(a, d) for a, d in in_flight if a > play_at]
        out.append(rx.render())
    tx.close(); rx.close()
    stats = dict(loss=remote.jb.loss_percent(), fec=remote.jb.recovered, plc=remote.jb.concealed,
                 jitter=remote.jb.jitter, buffer_ms=remote.jb.delay_ms(), kbps=tx.encoder.bitrate / 1000 if tx.encoder else 768)
    return np.concatenate(out), stats


def click_latency(loss: float, jitter: float, delay: float) -> float:
    sig = np.zeros(48000 * 4, dtype=np.int16)
    clicks = [int(48000 * (0.5 + 0.7 * i)) for i in range(5)]
    for c in clicks:   # quiet 2 ms click (about -20 dBFS)
        sig[c:c + 96] = (3000 * np.sin(np.arange(96) * 2 * np.pi * 1000 / 48000)).astype(np.int16)
    out, _ = run(sig, loss, jitter, delay)
    lat = []
    for c in clicks:
        window = np.abs(out[c:c + 48000 // 2].astype(np.int32))
        hit = np.argmax(window > 800)
        if window[hit] > 800:
            # Latency = when the click leaves the speaker buffer minus when it entered the mic.
            # Output block j is played during [(j+1)*20+phase, ...) ms in this model.
            lat.append(hit / 48 + wv.FRAME_MS + 7.0)
    return float(np.median(lat)) if lat else float("nan")


def _lag(a: np.ndarray, b: np.ndarray, max_lag: int = 48000 // 2) -> int:
    """Samples by which b is delayed relative to a (FFT cross-correlation)."""
    n = 1 << int(np.ceil(np.log2(len(a) + len(b))))
    corr = np.fft.irfft(np.fft.rfft(b.astype(np.float64), n) * np.conj(np.fft.rfft(a.astype(np.float64), n)), n)
    return int(np.argmax(corr[:max_lag]))


def quality(ref: np.ndarray, out: np.ndarray, clean: np.ndarray) -> tuple[float, float]:
    """SNR of the impaired output vs the loss-free decode (each aligned), and PESQ vs the source."""
    c = clean[_lag(ref, clean):][: len(ref)]
    o = out[_lag(ref, out):][: len(ref)]
    n = min(len(c), len(o))
    noise = c[:n].astype(np.float64) - o[:n].astype(np.float64)
    snr = 10 * np.log10(np.sum(c[:n].astype(np.float64) ** 2) / max(np.sum(noise ** 2), 1.0))
    score = float("nan")
    try:
        from pesq import pesq
        from scipy.signal import resample_poly
        r16 = resample_poly(ref[:n].astype(np.float32), 1, 3) / 32768
        o16 = resample_poly(o[:n].astype(np.float32), 1, 3) / 32768
        score = pesq(16000, r16, o16, "wb")
    except Exception:
        pass
    return snr, score


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--loss", type=float, default=None)
    ap.add_argument("--jitter", type=float, default=None)
    ap.add_argument("--delay", type=float, default=1.0)
    a = ap.parse_args()
    print(f"libopus: {wv.opus_version()}")
    cases = [(a.loss, a.jitter)] if a.loss is not None else [(0, 0), (0, 5), (2, 10), (5, 20), (10, 30), (20, 30)]
    ref = speech_reference()
    clean, _ = run(ref, 0, 0, a.delay)
    print("loss%  jitter_ms  buffer_ms  pipeline_latency_ms  SNR_vs_clean_dB  PESQ_wb  (fec/plc frames)")
    for loss, jitter in cases:
        jitter = jitter or 0
        out, st = run(ref, loss, jitter, a.delay)
        snr, score = quality(ref, out, clean)
        lat = click_latency(loss, jitter, a.delay)
        print(f"{loss:5.1f}  {jitter:9.0f}  {st['buffer_ms']:9.0f}  {lat:19.1f}  {snr:15.1f}  {score:7.2f}  ({st['fec']}/{st['plc']})")


if __name__ == "__main__":
    main()
