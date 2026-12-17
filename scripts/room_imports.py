"""Which modules does opening a P2P room load, and what does it cost?

Starts a private wire-server and two in-process clients (tests/test_p2p.py
harness), connects both, snapshots sys.modules + RSS, opens a room, sends one
chat line, then prints the newly imported top-level packages and the RSS delta.

    python scripts/room_imports.py

Run 29 result (Linux/py3.14): a room open + chat line imports nothing new
(only concurrent.futures.thread), +2 MB RSS, and numpy/prompt_toolkit stay
unloaded. The ~10 MB "missing" from the run-28 soak is prompt_toolkit, which
the interactive terminal client loads at startup for its UI (main() calls
load_prompt_toolkit), not anything the room pulls in. Exit status 1 if a
room open loads a module from HEAVY.
"""
from __future__ import annotations

import os
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tests"))
import test_p2p  # noqa: E402

H = test_p2p.P2PEndToEndTests
HEAVY = ("numpy", "prompt_toolkit")


def rss_mb() -> float:
    if not os.path.exists("/proc/self/status"):  # Windows/macOS: imports only
        return 0.0
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) / 1024
    return 0.0


def main() -> None:
    snap: dict = {}
    original = H.open_room.__func__

    def measured_open(cls):
        snap["mods"], snap["rss"] = set(sys.modules), rss_mb()
        original(cls)
        cls.alice.send_message(cls.alice.peers["bob"], "probe")
        time.sleep(1.0)

    H.open_room = classmethod(measured_open)
    H.setUpClass()
    try:
        new = sorted(set(sys.modules) - snap["mods"])
        tops: dict[str, int] = {}
        for name in new:
            tops[name.split(".")[0]] = tops.get(name.split(".")[0], 0) + 1
        print(f"RSS before room {snap['rss']:.1f} MB, after {rss_mb():.1f} MB")
        print(f"{len(new)} new modules:")
        for top, count in sorted(tops.items(), key=lambda kv: -kv[1]):
            print(f"  {top:30} {count}")
        if os.environ.get("ROOM_IMPORTS_ALL"):
            print("\n".join(new))
        loaded = [name for name in HEAVY if name in sys.modules]
        if loaded:
            print("heavy modules loaded by a room open: " + ", ".join(loaded))
            sys.exit(1)
    finally:
        H.tearDownClass()


if __name__ == "__main__":
    main()
