"""Where does an idle wire client's RSS go?

Imports wire's heavy dependencies one at a time and prints the RSS and
tracemalloc (Python-heap) growth of each step, then imports wire itself.
Native libraries (libav, numpy BLAS, aiortc codecs) show up as RSS without
tracemalloc growth.

    python scripts/mem_imports.py          # import breakdown
    python scripts/mem_imports.py peers 10 # RSS per extra connected peer

Result on Linux/py3.14 (run 26): ~118 MB total, of which aiortc 35, numpy 19,
av 18, prompt_toolkit 15, cryptography 9; a connected aiortc data-channel peer
costs ~0.25 MB. wire_p2p needs aiortc (and so av) as soon as the client is
online, so lazy imports only help startup, not resident memory. Run 27: numpy
and prompt_toolkit are now lazy; bare `import wire` RSS 88.6 -> 70.0 MB.
"""
from __future__ import annotations

import importlib
import os
import sys
import tracemalloc

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, ROOT)

STEPS = ["cryptography.hazmat.primitives.ciphers.aead", "numpy", "pywebrtc_audio",
         "mss", "av", "aiortc", "prompt_toolkit", "wire_voice", "wire_webrtc",
         "wire_p2p", "wire"]


def rss_kb() -> int:
    if not os.path.exists("/proc/self/status"):  # Windows/macOS
        if os.name == "nt":
            import ctypes
            from ctypes import wintypes

            class Counters(ctypes.Structure):
                _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + \
                           [(n, ctypes.c_size_t) for n in ("Peak", "WorkingSet", "a", "b", "c", "d", "e", "f")]
            c = Counters(cb=ctypes.sizeof(Counters))
            psapi, kernel = ctypes.WinDLL("psapi"), ctypes.WinDLL("kernel32")
            kernel.GetCurrentProcess.restype = wintypes.HANDLE
            psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD]
            psapi.GetProcessMemoryInfo(kernel.GetCurrentProcess(), ctypes.byref(c), c.cb)
            return c.WorkingSet // 1024
        import resource
        return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024  # macOS: bytes, peak only
    with open("/proc/self/status") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    return 0


def measure(steps=STEPS):
    tracemalloc.start()
    rows = []
    for name in steps:
        r0, (t0, _) = rss_kb(), tracemalloc.get_traced_memory()
        importlib.import_module(name)
        r1, (t1, _) = rss_kb(), tracemalloc.get_traced_memory()
        rows.append((name, (r1 - r0) / 1024, (t1 - t0) / 2**20))
    return rows, rss_kb() / 1024


async def _pair():
    import asyncio
    from aiortc import RTCConfiguration, RTCPeerConnection
    a = RTCPeerConnection(RTCConfiguration(iceServers=[]))
    b = RTCPeerConnection(RTCConfiguration(iceServers=[]))
    opened = asyncio.Event()
    a.createDataChannel("wire").on("open", opened.set)
    await a.setLocalDescription(await a.createOffer())
    await b.setRemoteDescription(a.localDescription)
    await b.setLocalDescription(await b.createAnswer())
    await a.setRemoteDescription(b.localDescription)
    await asyncio.wait_for(opened.wait(), 20)
    return a, b


async def peer_cost(n: int = 10) -> float:
    """MB of RSS per connected peer (one side of an in-process pair)."""
    import gc
    pairs = [await _pair()]
    gc.collect()
    r0 = rss_kb()
    for _ in range(n):
        pairs.append(await _pair())
    gc.collect()
    cost = (rss_kb() - r0) / 1024 / n / 2
    for a, b in pairs:
        await a.close()
        await b.close()
    return cost


def main():
    if sys.argv[1:2] == ["peers"]:
        import asyncio
        n = int(sys.argv[2]) if len(sys.argv) > 2 else 10
        print(f"RSS per connected peer: {asyncio.run(peer_cost(n)):.2f} MB")
        return
    rows, total = measure()
    print(f"{'module':45} {'RSS MB':>8} {'py heap MB':>10}")
    for name, rss, heap in rows:
        print(f"{name:45} {rss:8.1f} {heap:10.1f}")
    print(f"{'total RSS':45} {total:8.1f}")


if __name__ == "__main__":
    main()
