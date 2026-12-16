"""Voice over the reliable stream vs the unreliable voice channel.

Two aiortc peer connections in one process (both ends share one clock), one
200-byte frame every 20 ms like a 64 kbit/s Opus call.  Reports one-way
latency percentiles, frames lost and process CPU per second of call.  Run it
inside a network namespace with netem on its loopback to add loss:

    sudo ip netns add wvn && sudo ip -n wvn link set lo up
    sudo tc -n wvn qdisc add dev lo root netem delay 20ms loss 2%
    sudo ip netns exec wvn sudo -u $USER python scripts/bench_voice_dc.py
"""
from __future__ import annotations

import argparse
import asyncio
import os
import struct
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from aiortc import RTCConfiguration, RTCPeerConnection  # noqa: E402

import wire_p2p  # noqa: E402,F401  (installs the delayed-SACK patch)

FRAME_BYTES, TICK = 200, 0.020


async def run(mode: str, seconds: float) -> dict:
    a = RTCPeerConnection(RTCConfiguration(iceServers=[]))
    b = RTCPeerConnection(RTCConfiguration(iceServers=[]))
    if mode == "reliable":
        ch = a.createDataChannel("wire", ordered=True)
    else:
        ch = a.createDataChannel("wire-voice", ordered=False, maxRetransmits=0)
    arrivals: dict[int, float] = {}
    sent: dict[int, float] = {}

    @b.on("datachannel")
    def _dc(channel):
        @channel.on("message")
        def _m(data):
            seq, _ = struct.unpack_from("!Id", data)
            arrivals.setdefault(seq, time.monotonic())

    opened = asyncio.Event()
    ch.on("open", opened.set)
    await a.setLocalDescription(await a.createOffer())
    await b.setRemoteDescription(a.localDescription)
    await b.setLocalDescription(await b.createAnswer())
    await a.setRemoteDescription(b.localDescription)
    await asyncio.wait_for(opened.wait(), 30)
    await asyncio.sleep(0.5)
    cpu0, start = time.process_time(), time.monotonic()
    frames = int(seconds / TICK)
    for seq in range(frames):
        target = start + seq * TICK
        await asyncio.sleep(max(0.0, target - time.monotonic()))
        now = time.monotonic()
        sent[seq] = now
        ch.send(struct.pack("!Id", seq, now) + b"\0" * (FRAME_BYTES - 12))
    await asyncio.sleep(2.0)
    cpu = time.process_time() - cpu0 - 0.0
    await a.close()
    await b.close()
    lat = sorted((arrivals[s] - sent[s]) * 1000 for s in sent if s in arrivals)
    pct = lambda p: lat[min(len(lat) - 1, int(p * len(lat)))] if lat else float("nan")
    # A jitter buffer plays frame N at a fixed deadline; anything later than
    # 60 ms after its send time is effectively lost for a live call.
    late = sum(1 for x in lat if x > 60 + 0)
    return {"mode": mode, "frames": frames, "lost": frames - len(lat), "late>60ms": late,
            "p50": pct(0.5), "p95": pct(0.95), "p99": pct(0.99), "max": lat[-1] if lat else 0,
            "cpu_ms_per_s": 1000 * cpu / (seconds + 2.0)}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--seconds", type=float, default=20)
    args = parser.parse_args()
    for mode in ("reliable", "unreliable"):
        r = asyncio.run(run(mode, args.seconds))
        print(f"{r['mode']:>10}: lost {r['lost']}/{r['frames']}, late>60ms {r['late>60ms']}, "
              f"p50 {r['p50']:.1f} p95 {r['p95']:.1f} p99 {r['p99']:.1f} max {r['max']:.0f} ms, "
              f"CPU {r['cpu_ms_per_s']:.1f} ms/s")


if __name__ == "__main__":
    main()
