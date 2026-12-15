"""Real-time two-process voice test over UDP (use with scripts/voice_netem.sh).

    python scripts/voice_realtime.py --recv 47900 &
    python scripts/voice_realtime.py --send 127.0.0.1:47900

Both sides use the real wire_voice engine on wall-clock 20 ms ticks.  Latency is
measured from when a quiet click enters the sender's mic block to when the
receiver hands it to the sound card (sound-card buffers excluded; /voice stats
adds them on a live call).  Both processes share CLOCK_MONOTONIC on one host.
"""
from __future__ import annotations

import argparse
import os
import socket
import struct
import sys
import threading
import time

import numpy as np

sys.path.insert(0, os.path.dirname(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import voice_loopback as vl  # noqa: E402
import wire_voice as wv  # noqa: E402

FRAME = wv.FRAME
TEMPLATE = np.sin(np.arange(96) * 2 * np.pi * 1000 / 48000).astype(np.float32)


def test_signal(seconds: float) -> np.ndarray:
    """Speech reference plus a quiet 2 ms click (-20 dBFS) every 0.5 s."""
    sig = vl.speech_reference(seconds).astype(np.int32) // 2
    for c in range(24000, len(sig) - 960, 24000):
        sig[c:c + 96] += (3000 * TEMPLATE).astype(np.int32)
    return np.clip(sig, -32768, 32767).astype(np.int16)


def engine() -> wv.VoiceEngine:
    e = wv.VoiceEngine({"voice_mode": "open"}, vl.PassProcessor, sd=None, notify=lambda _m: None)
    e.vad.update = lambda frame, probability=None: True
    return e


def send(addr: str, seconds: float) -> None:
    host, port = addr.rsplit(":", 1)
    target = (host, int(port))
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    signal = test_signal(seconds)
    e = engine()
    e.add("rx", lambda data: sock.sendto(data, target), True)
    t0 = time.monotonic() + 0.5
    for _ in range(5):   # the veth link may still be coming up
        sock.sendto(b"T0" + struct.pack(">d", t0), target)
        time.sleep(0.05)
    for k in range(len(signal) // FRAME):
        delay = t0 + (k + 1) * 0.02 - time.monotonic()   # block k complete
        if delay > 0:
            time.sleep(delay)
        e.process_capture(signal[k * FRAME:(k + 1) * FRAME])
    for _ in range(3):
        sock.sendto(b"BYE", target)
    e.close()


def receive(port: int, seconds: float) -> None:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("0.0.0.0", port))
    e = engine()
    e.add("tx", lambda data: None, True)
    remote = e.remotes["tx"]
    state: dict = {"t0": None, "done": False}

    def reader() -> None:
        while True:
            data, _ = sock.recvfrom(4000)
            if data[:2] == b"T0":
                state["t0"] = struct.unpack(">d", data[2:10])[0]
            elif data == b"BYE":
                state["done"] = True
            else:
                remote.push(data)
    threading.Thread(target=reader, daemon=True).start()
    while state["t0"] is None:
        time.sleep(0.001)
    start = state["t0"] + 0.007        # arbitrary playout phase, like real hardware
    out, times = [], []
    j = 0
    while j * 0.02 < seconds + 1.0:
        delay = start + (j + 1) * 0.02 - time.monotonic()
        if delay > 0:
            time.sleep(delay)
        times.append(time.monotonic())
        out.append(e.render())
        j += 1
    audio = np.concatenate(out)
    ref = test_signal(seconds)
    lat = []
    for c in range(24000, len(ref) - 960, 24000):
        mic_time = state["t0"] + c / 48000
        lo = max(0, int((mic_time - start) * 48000))
        seg = audio[lo:lo + 48000 // 4].astype(np.float32)
        if len(seg) < 200:
            continue
        m = lo + int(np.argmax(np.correlate(seg, TEMPLATE, mode="valid")))
        lat.append((times[m // FRAME] + (m % FRAME) / 48000 - mic_time) * 1000)
    _snr, score = vl.quality(ref, audio, ref)
    jb = remote.jb
    print(f"recv {jb.received} pkts, loss {jb.loss_percent():.1f}%, jitter {jb.jitter:.1f} ms, "
          f"fec {jb.recovered}, plc {jb.concealed}, buffer target {jb.delay_ms():.0f} ms")
    if lat:
        print(f"latency mic-block->playout: median {np.median(lat):.1f} ms, p95 {np.percentile(lat, 95):.1f} ms (n={len(lat)})")
    print(f"PESQ-WB vs source: {score:.2f}")


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--send")
    ap.add_argument("--recv", type=int)
    ap.add_argument("--seconds", type=float, default=8.0)
    a = ap.parse_args()
    send(a.send, a.seconds) if a.send else receive(a.recv, a.seconds)
