"""Time Wire.record_history with a full (500 message) chat history.

Every sent or received chat line goes through record_history, so this is the
per-message disk cost.  Run: python scripts/bench_history.py
"""
import os
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import wire  # noqa: E402

tmp = Path(tempfile.mkdtemp(prefix="wire-hist-"))
wire.HISTORY_DIR = tmp
client = wire.Wire.__new__(wire.Wire)
client.history_lock = __import__("threading").Lock()
client.history_key = wire.Fernet.generate_key()
client.name = "bench"
client.token = "x"
client.require_login = lambda: None
for i in range(500):
    client.record_history("peer", "peer", f"warmup message number {i} " * 3)
n = int(os.environ.get("N", "300"))
start = time.perf_counter()
for i in range(n):
    client.record_history("peer", "bench", f"hello there {i} how is it going")
per = (time.perf_counter() - start) / n * 1e6
print(f"record_history with 500 saved: {per:.0f} us/message")
