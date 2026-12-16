"""Voice part 2 benchmarks: Opus complexity, Wi-Fi-like jitter, group mixing.

    python scripts/bench_voice2.py [complexity|wifi|mix|all]

* complexity: encode CPU (us/frame) and SNR of decode vs source for 0..10.
* wifi: the real jitter buffer under bursty Wi-Fi-like delay (small random
  jitter plus occasional 60-200 ms stalls where packets queue up and arrive in
  a burst, like power-save / channel scans / retries).  Reports added delay,
  underruns/PLC, late drops and SNR.
* mix: cost of VoiceEngine.render() with 1, 2 and 3 remote speakers
  (decode + mix), per 20 ms tick.
"""
from __future__ import annotations

import os
import random
import sys
import time

import numpy as np

sys.path.insert(0, os.path.join(os.path.dirname(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import wire_voice as wv  # noqa: E402
import voice_loopback as vl  # noqa: E402

FRAME = wv.FRAME


def snr(ref: np.ndarray, out: np.ndarray) -> float:
    lag = vl._lag(ref, out, 4800)
    o = out[lag:][: len(ref)].astype(np.float64)
    r = ref[: len(o)].astype(np.float64)
    return float(10 * np.log10(np.sum(r ** 2) / max(np.sum((r - o) ** 2), 1.0)))


def lsd(ref: np.ndarray, out: np.ndarray) -> float:
    """Log-spectral distance in dB over 20 ms frames with speech (phase-blind,
    so it suits a perceptual codec; lower is better)."""
    lag = vl._lag(ref, out, 4800)
    o = out[lag:][: len(ref)].astype(np.float64)
    r = ref[: len(o)].astype(np.float64)
    n = len(o) // FRAME * FRAME
    win = np.hanning(FRAME)
    R = np.abs(np.fft.rfft(r[:n].reshape(-1, FRAME) * win, axis=1)) + 1.0
    O = np.abs(np.fft.rfft(o[:n].reshape(-1, FRAME) * win, axis=1)) + 1.0
    keep = (R ** 2).sum(axis=1) > 0.01 * (R ** 2).sum(axis=1).max()
    d = 20 * np.log10(R[keep] / O[keep])
    return float(np.mean(np.sqrt(np.mean(d ** 2, axis=1))))


def bench_complexity() -> None:
    sig = vl.speech_reference(8.0)
    frames = [sig[i:i + FRAME] for i in range(0, len(sig) - FRAME + 1, FRAME)]
    print("complexity  encode_us/frame  lsd_dB  bytes/frame")
    for c in range(11):
        enc, dec = wv.OpusEncoder(32000, complexity=c), wv.OpusDecoder()
        packets = []
        t = time.perf_counter()
        for _ in range(3):
            packets = [enc.encode(f) for f in frames]
        us = (time.perf_counter() - t) / (3 * len(frames)) * 1e6
        out = np.concatenate([dec.decode(p) for p in packets])
        print(f"{c:10d}  {us:15.1f}  {lsd(sig, out):6.2f}  {np.mean([len(p) for p in packets]):11.1f}")


def wifi_delays(n: int, seed: int, stall_p: float = 0.01, base_ms: float = 3.0):
    """Arrival delay per packet: exp(base) jitter; with prob stall_p a stall of
    60-200 ms begins and every packet sent during it arrives when it ends."""
    rng = random.Random(seed)
    out, stall_end = [], -1.0
    for k in range(n):
        sent = (k + 1) * wv.FRAME_MS
        if sent >= stall_end and rng.random() < stall_p:
            stall_end = sent + rng.uniform(60, 200)
        d = 2.0 + rng.expovariate(1 / base_ms)
        if sent < stall_end:
            d = max(d, stall_end - sent + rng.uniform(0, 2))
        out.append(d)
    return out


def run_wifi(signal: np.ndarray, delays, loss: float = 0.5, seed: int = 1):
    rng = random.Random(seed)
    settings = {"voice_mode": "open"}
    tx = wv.VoiceEngine(settings, vl.PassProcessor, sd=None, notify=lambda _m: None)
    rx = wv.VoiceEngine(settings, vl.PassProcessor, sd=None, notify=lambda _m: None)
    tx.vad.update = lambda frame, probability=None: True
    in_flight: list = []
    state = {"k": 0}

    def send(data):
        k = state["k"]
        if rng.random() >= loss / 100:
            in_flight.append(((k + 1) * wv.FRAME_MS + delays[k], data))
    tx.add("rx", send, True)
    rx.add("tx", lambda d: None, True)
    remote = rx.remotes["tx"]
    nframes = len(signal) // FRAME
    out, targets = [], []
    for k in range(nframes + 30):
        state["k"] = k
        now = (k + 1) * wv.FRAME_MS
        block = signal[k * FRAME:(k + 1) * FRAME] if k < nframes else np.zeros(FRAME, dtype=np.int16)
        tx.process_capture(block)
        play_at = now + 7.0
        for arrival, data in sorted(in_flight, key=lambda x: x[0]):
            if arrival <= play_at:
                remote.push(data, now=arrival / 1000)
        in_flight[:] = [(a, d) for a, d in in_flight if a > play_at]
        out.append(rx.render())
        targets.append(remote.jb.target * wv.FRAME_MS)
    jb = remote.jb
    tx.close(); rx.close()
    return np.concatenate(out), dict(late=jb.late, plc=jb.concealed, fec=jb.recovered, underruns=jb.underruns,
                                     dropped=jb.dropped, mean_target_ms=float(np.mean(targets)))


def bench_wifi(seconds: float = 30.0) -> None:
    sig = vl.speech_reference(8.0)
    sig = np.tile(sig, int(seconds // 8) + 1)[: int(seconds * 48000)]
    print("profile             stall%  late  plc%  underruns  dropped  buffer_ms")
    for name, sp, base in (("lan", 0.0, 1.0), ("wifi-good", 0.005, 3.0), ("wifi-busy", 0.02, 6.0), ("wifi-bad", 0.05, 10.0)):
        res = []
        for seed in (1, 2, 3):
            delays = wifi_delays(len(sig) // FRAME + 40, seed, sp, base)
            out, st = run_wifi(sig, delays, loss=0.5, seed=seed)
            st["plc"] = 100.0 * st["plc"] / (len(sig) // FRAME)
            res.append(st)
        avg = {k: float(np.mean([r[k] for r in res])) for k in res[0]}
        print(f"{name:18s}  {sp * 100:6.1f}  {avg['late']:4.0f}  {avg['plc']:4.2f}  {avg['underruns']:9.0f}  "
              f"{avg['dropped']:7.0f}  {avg['mean_target_ms']:9.1f}")


def bench_mix(ticks: int = 1500) -> None:
    sig = vl.speech_reference(8.0)
    frames = [sig[i:i + FRAME] for i in range(0, len(sig) - FRAME + 1, FRAME)]
    print("speakers  render_us/tick  mix_only_us  cpu_%_of_20ms")
    for n in (1, 2, 3, 4):
        rx = wv.VoiceEngine({"voice_mode": "open"}, vl.PassProcessor, sd=None, notify=lambda _m: None)
        encs, remotes = [], []
        for i in range(n):
            rx.add(f"p{i}", lambda d: None, True)
            encs.append(wv.OpusEncoder(32000))
            remotes.append(rx.remotes[f"p{i}"])
        packets = [[e.encode(f) for f in frames] for e in encs]
        elapsed = 0.0
        for k in range(ticks):
            for i, r in enumerate(remotes):
                p = packets[i][k % len(frames)]
                r.jb.push(k & 0xFFFF, k, wv.FLAG_SPEECH, p, now=k * 0.02)
            t = time.perf_counter()
            rx.render()
            elapsed += time.perf_counter() - t
        rx.close()
        fr = [frames[i % len(frames)] for i in range(n)]
        t = time.perf_counter()
        for _ in range(ticks):
            wv.mix(fr, [1.0] * n)
        mix_us = (time.perf_counter() - t) / ticks * 1e6
        us = elapsed / ticks * 1e6
        print(f"{n:8d}  {us:14.1f}  {mix_us:11.1f}  {us / 200:13.2f}")


if __name__ == "__main__":
    what = sys.argv[1] if len(sys.argv) > 1 else "all"
    if what in ("complexity", "all"):
        bench_complexity()
    if what in ("wifi", "all"):
        bench_wifi()
    if what in ("mix", "all"):
        bench_mix()
