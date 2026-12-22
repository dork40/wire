#!/usr/bin/env python3
"""Laptop -> laptop screen-share benchmark: legacy vs native engine.

Runs a private wire-server and two headless wire clients on this machine (the
sharer captures the real screen, the viewer window shows it), then measures:
  * capture/encode fps (sharer /share stats) and receive fps (viewer)
  * CPU of each client's process tree (incl. wf-recorder / gpu-screen-recorder /
    mpv helpers) and GPU busy % from /sys/class/drm/card*/device/gpu_busy_percent
  * sharer impact: glxgears fps without and with the share running
  * glass-to-glass latency: scripts/ms_clock.py overlay + its copy in the viewer,
    decoded from grim screenshots by scripts/latency_decode.py
Everything happens on Hyprland workspace 9 (floating windows placed by rules);
no audio is captured or played.

    python scripts/share_bench.py <wire-checkout> <out.json> [legacy native]
"""
import glob
import json
import os
import re
import statistics
import subprocess
import sys
import time
from pathlib import Path

import psutil

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from tests import harness  # noqa: E402
sys.path.insert(0, str(HERE))
import latency_decode  # noqa: E402

ROOT = Path(sys.argv[1]).resolve()
OUT = Path(sys.argv[2])
ENGINES = sys.argv[3:] or ["legacy", "native"]
SHOTS = Path(os.environ.get("TMPDIR", "/tmp")) / "wire-bench-shots"
SHOTS.mkdir(parents=True, exist_ok=True)
WS = 9


def hypr(lua):
    return subprocess.run(["hyprctl", "eval", lua], capture_output=True, text=True).stdout.strip()


def rules():
    hypr('hl.window_rule({ name = "wire-msclock", match = { title = "^wire-ms-clock$" }, float = true, size = "700 50", move = "0 0", workspace = "9 silent" })')
    hypr('hl.window_rule({ name = "wire-viewer", match = { title = "^Wire screen share.*" }, float = true, size = "1100 700", move = "420 200", workspace = "9 silent" })')
    hypr('hl.window_rule({ name = "wire-gears", match = { class = "^(glxgears|Glxgears)$" }, float = true, size = "300 300", move = "0 600", workspace = "9 silent" })')


def gpu_busy_files():
    return sorted(glob.glob("/sys/class/drm/card*/device/gpu_busy_percent"))


def tree(pid):
    try:
        root = psutil.Process(pid)
        return [root] + root.children(recursive=True)
    except psutil.NoSuchProcess:
        return []


def sample_usage(pids, seconds=20.0):
    """Average CPU % (100 = one core) per pid tree and GPU busy % per card."""
    procs = {name: tree(pid) for name, pid in pids.items()}
    for group in procs.values():
        for p in group:
            try:
                p.cpu_percent(None)
            except psutil.Error:
                pass
    gpu = {f: [] for f in gpu_busy_files()}
    end = time.time() + seconds
    while time.time() < end:
        for f in gpu:
            try:
                gpu[f].append(int(open(f).read()))
            except (OSError, ValueError):
                pass
        time.sleep(0.2)
    cpu = {}
    for name, group in procs.items():
        total, names = 0.0, []
        for p in group:
            try:
                total += p.cpu_percent(None)
                names.append(p.name())
            except psutil.Error:
                pass
        cpu[name] = {"cpu_percent": round(total, 1), "procs": sorted(set(names))}
    return cpu, {Path(f).parts[4]: round(statistics.mean(v), 1) for f, v in gpu.items() if v}


def gears_fps(seconds=16):
    env = dict(os.environ, vblank_mode="0")
    proc = subprocess.Popen(["glxgears"], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    values = []
    end = time.time() + seconds
    try:
        for line in proc.stdout:
            found = re.search(r"= ([\d.]+) FPS", line)
            if found:
                values.append(float(found.group(1)))
            if time.time() > end:
                break
    finally:
        proc.terminate()
    return round(statistics.mean(values[1:] or values), 1) if values else None


def latency(n=24):
    values = []
    for i in range(n):
        shot = SHOTS / f"shot-{i}.png"
        subprocess.run(["grim", "-o", "eDP-1", str(shot)], check=True)
        value = latency_decode.decode(shot)
        if value is not None and value < 2000:
            values.append(value)
        time.sleep(0.37)
    if not values:
        return None
    return {"median_ms": statistics.median(values), "min_ms": min(values), "max_ms": max(values), "n": len(values)}


def run(engine, server):
    sn, vn = f"share{engine[:3]}1", f"view{engine[:3]}1"
    sharer = harness.Client(sn, server, root=ROOT).start()
    viewer = harness.Client(vn, server, root=ROOT).start()
    result = {"engine": engine}
    try:
        time.sleep(2)
        sharer.signup(), viewer.signup()
        sharer.cmd(f"/friend add {vn}", "friend request sent")
        viewer.cmd(f"/friend accept {sn}", "friends with")
        mark = viewer.mark()
        sharer.send(f"/open {vn}")
        viewer.wait("wants to open a room", 60, mark)
        viewer.cmd(f"/accept {sn}", "room open", 90)
        sharer.wait("room open", 60)
        time.sleep(2)
        result["idle"], _ = sample_usage({"sharer": sharer.proc.pid, "viewer": viewer.proc.pid}, 8)
        mark = viewer.mark()
        sharer.send(f"/share --engine {engine} --quality manual --res 1080p --fps 60 --no-audio")
        text = viewer.wait("/share accept", 60, mark)
        code = re.findall(r"/share accept (\w+)", text)[-1]
        viewer.send(f"/share accept {code}")
        time.sleep(15)
        result["usage"], result["gpu_busy"] = sample_usage({"sharer": sharer.proc.pid, "viewer": viewer.proc.pid}, 20)
        result["gears_with_share"] = gears_fps()
        result["latency"] = latency()
        result["sharer_stats"] = sharer.cmd("/share stats", "share ", 15).strip().splitlines()[-1]
        result["viewer_stats"] = viewer.cmd("/share stats", "share ", 15).strip().splitlines()[-1]
        for side in ("sharer_stats", "viewer_stats"):
            line = result[side]
            for key in ("capture", "encode", "receive"):
                found = re.search(rf"{key} ([\d.]+) fps", line)
                if found:
                    result.setdefault("fps", {})[f"{side.split('_')[0]}_{key}"] = float(found.group(1))
        sharer.cmd("/share stop")
        time.sleep(2)
    finally:
        result["errors"] = [l for l in (sharer.output() + "\n" + viewer.output()).splitlines()
                            if "Traceback" in l or "error" in l.lower() or "failed" in l.lower()][:10]
        sharer.stop(), viewer.stop()
    return result


def main():
    rules()
    home_ws = json.loads(subprocess.run(["hyprctl", "activeworkspace", "-j"], capture_output=True, text=True).stdout)["id"]
    hypr(f'hl.dispatch(hl.dsp.focus({{workspace={WS}}}))')
    clock = subprocess.Popen(["/usr/bin/python3", str(HERE / "ms_clock.py")])
    server = harness.Server().start()
    results = {"machine": "laptop eDP-1 1920x1200@165 (scale 1.25), laptop->laptop over 127.0.0.1"}
    try:
        time.sleep(2)
        results["gears_baseline"] = gears_fps()
        results["gpu_idle"] = sample_usage({}, 5)[1]
        for engine in ENGINES:
            results[engine] = run(engine, server)
            OUT.write_text(json.dumps(results, indent=1))
    finally:
        server.stop()
        clock.terminate()
        hypr(f'hl.dispatch(hl.dsp.focus({{workspace={home_ws}}}))')
    OUT.write_text(json.dumps(results, indent=1))
    print(json.dumps(results, indent=1))


if __name__ == "__main__":
    main()
