"""30-minute two-client soak + idle CPU/RAM.  Writes JSON results to argv[1]."""
import json
import os
import re
import sys
import time

import psutil

# Repo root (override with WIRE_ROOT) so "from tests import harness" works from anywhere.
sys.path.insert(0, os.environ.get("WIRE_ROOT") or os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from tests import harness  # noqa: E402

out_path = sys.argv[1]
duration = float(sys.argv[2]) if len(sys.argv) > 2 else 1800
# Pause between messages (argv[3], default 10 s). A file goes on the 1st message and then every
# 10th, so even a short smoke run (e.g. 30 s) checks a file transfer instead of files_ok=0.
interval = float(sys.argv[3]) if len(sys.argv) > 3 else 10.0
s = harness.Server().start()
a = harness.Client("soaka1", s).start()
b = harness.Client("soakb1", s).start()
time.sleep(2)
for c in (a, b):
    c.signup()
a.cmd("/friend add soakb1", "friend request sent")
b.cmd("/friend accept soaka1", "friends with")
m = b.mark()
a.send("/open soakb1")
b.wait("wants to open a room", 60, m)
b.cmd("/accept soaka1", "room open", 90)
procs = {c.name: psutil.Process(c.proc.pid) for c in (a, b)}
procs["server"] = psutil.Process(s.proc.pid)
for p in procs.values():
    p.cpu_percent(None)
time.sleep(5)
for p in procs.values():
    p.cpu_percent(None)
time.sleep(60)  # idle minute
idle = {n: {"cpu_percent": round(p.cpu_percent(None), 2), "rss_mb": round(p.memory_info().rss / 2**20, 1)} for n, p in procs.items()}
print("IDLE", idle, flush=True)
media = harness.Path(harness.tempfile.mkdtemp())
(media / "note.txt").write_text("soak " * 200)
start, sent, received, files, samples, errors = time.time(), 0, 0, 0, [], []
i = 0
while time.time() - start < duration:
    i += 1
    mb = b.mark()
    a.send(f"soak message {i}")
    try:
        b.wait(f"soak message {i}", 30, mb)
        received += 1
    except AssertionError as exc:
        errors.append(f"msg {i}: {str(exc)[-300:]}")
    sent += 1
    if i % 10 == 1:
        mb = b.mark()
        a.send(f"/send {media / 'note.txt'}")
        try:
            t = b.wait("/file accept", 30, mb)
            code = re.findall(r"/file accept (\w+)", t)[-1]
            mb = b.mark()
            b.send(f"/file accept {code}")
            b.wait("received and verified", 60, mb)
            files += 1
        except AssertionError as exc:
            errors.append(f"file {i}: {str(exc)[-300:]}")
    samples.append({n: round(p.memory_info().rss / 2**20, 1) for n, p in procs.items()})
    if any(c.proc.poll() is not None for c in (a, b)) or s.proc.poll() is not None:
        errors.append("a process exited")
        break
    time.sleep(interval)
text = a.output() + b.output()
result = {
    "idle_1min": idle,
    "duration_s": round(time.time() - start), "interval_s": interval,
    "messages_sent": sent, "messages_received": received, "files_ok": files,
    "rss_first": samples[0] if samples else None, "rss_last": samples[-1] if samples else None,
    "tracebacks": text.count("Traceback"), "stopped_unexpectedly": text.count("stopped unexpectedly"),
    "alive": all(c.proc.poll() is None for c in (a, b)) and s.proc.poll() is None,
    "errors": errors[:20],
}
print(json.dumps(result, indent=1))
json.dump(result, open(out_path, "w"), indent=1)
for c in (a, b):
    c.stop()
s.stop()
