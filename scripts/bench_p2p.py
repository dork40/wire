"""Local performance bench: idle CPU/RAM, message + file throughput, memory per peer.

Runs a private wire-server and in-process clients on 127.0.0.1 (same harness as
tests/test_p2p.py).  Usage:  python scripts/bench_p2p.py [idle|msg|file|peers|all]
"""
import hashlib
import os
import resource
import sys
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parents[1]))
sys.path.insert(0, str(Path(__file__).parents[1] / "tests"))
import test_p2p  # noqa: E402
import wire  # noqa: E402

H = test_p2p.P2PEndToEndTests


def rss_mb() -> float:
    for line in Path("/proc/self/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) / 1024
    return 0.0


def cpu() -> float:
    usage = resource.getrusage(resource.RUSAGE_SELF)
    return usage.ru_utime + usage.ru_stime


def idle(seconds=20.0):
    time.sleep(3)
    start_cpu, start = cpu(), time.monotonic()
    time.sleep(seconds)
    used = cpu() - start_cpu
    wall = time.monotonic() - start
    print(f"idle: {100 * used / wall:.2f}% CPU (server + 2 connected clients), RSS {rss_mb():.1f} MB")


def messages(count=500):
    peer = H.alice.peers["bob"]
    before = len(H.bob.read_history("alice"))
    start = time.monotonic()
    for index in range(count):
        H.alice.send_message(peer, f"bench message {index}")
    test_p2p.wait_until(lambda: len(H.bob.read_history("alice")) >= before + count, timeout=300, message="messages")
    wall = time.monotonic() - start
    print(f"messages: {count} in {wall:.2f}s = {count / wall:.0f} msg/s")


def file_transfer(size=32 * 1024 * 1024):
    bench = H("test_1_chat_arrives_peer_to_peer")
    start = time.monotonic()
    source, code = bench.offer_file(size)
    H.bob.answer_file_offer(code, True)
    test_p2p.wait_until(lambda: any("file received and verified" in str(line) and source.name in str(line)
                                    for line in H.lines), timeout=600, message="file")
    wall = time.monotonic() - start
    received = wire.DOWNLOADS_DIR / "Files" / source.name
    assert hashlib.sha256(received.read_bytes()).digest() == hashlib.sha256(source.read_bytes()).digest()
    print(f"file: {size / 2**20:.0f} MiB in {wall:.2f}s = {size / 2**20 / wall:.1f} MiB/s")


def peers(count=8):
    """Extra clients each open a room with alice; report RSS growth per peer pair."""
    base = rss_mb()
    apps = []
    for index in range(count):
        app = H.make_app(f"peer{index}")
        app.connect_server("127.0.0.1", H.port)
        apps.append(app)
    connected = rss_mb()
    for app in apps:
        H.alice.requests.clear()
        app.ask_room("alice", {"type": "open", "to": "alice"})
        test_p2p.wait_until(lambda: app.name in H.alice.requests, message="request")
        H.alice.ask_room(app.name, {"type": "accept", "from": app.name})
        test_p2p.wait_until(lambda: app.name in H.alice.peers and "alice" in app.peers, message="room")
    time.sleep(2)
    rooms = rss_mb()
    print(f"peers: +{(connected - base) / count:.2f} MB per connected client, "
          f"+{(rooms - connected) / count:.2f} MB per p2p room (both ends), RSS {rooms:.1f} MB")
    for app in apps:
        app.close()


def main():
    which = sys.argv[1] if len(sys.argv) > 1 else "all"
    H.setUpClass()
    try:
        if which in ("idle", "all"):
            idle()
        if which in ("msg", "all"):
            messages()
        if which in ("file", "all"):
            file_transfer()
        if which in ("peers", "all"):
            peers()
    finally:
        H.tearDownClass()


if __name__ == "__main__":
    unittest.installHandler()
    main()
