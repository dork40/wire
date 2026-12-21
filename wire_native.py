"""Native (zero-copy) screen-share engine.

Capture and H.264 encode run in a native helper process that keeps frames on
the GPU: FFmpeg ``ddagrab`` (Desktop Duplication, cursor drawn by the GPU) into
NVENC/AMF/QSV on Windows, gpu-screen-recorder (KMS/PipeWire dmabuf -> VA-API,
cursor embedded) on Linux. Python only splits the Annex-B byte stream into
access units and hands them to aiortc as pre-encoded packets, so no raw frame
ever crosses into Python. The receiver pipes the depacketized H.264 straight
into a native low-latency player (mpv or ffplay) that decodes on the GPU.
"""
from __future__ import annotations

import os
import queue
import shutil
import subprocess
import sys
import threading
import time
from fractions import Fraction
from typing import Iterable, Iterator, Optional

NAL_SLICE, NAL_IDR, NAL_SEI, NAL_SPS, NAL_PPS, NAL_AUD = 1, 5, 6, 7, 8, 9
START = b"\x00\x00\x00\x01"
VIDEO_CLOCK = 90_000


def split_nals(data: bytes) -> list[bytes]:
    """Split an Annex-B buffer into NAL units (without start codes)."""
    nals, index, length = [], 0, len(data)
    starts = []
    while True:
        pos = data.find(b"\x00\x00\x01", index)
        if pos < 0:
            break
        starts.append(pos)
        index = pos + 3
    for number, pos in enumerate(starts):
        begin = pos + 3
        end = starts[number + 1] if number + 1 < len(starts) else length
        if number + 1 < len(starts) and end > begin and data[end - 1] == 0:
            end -= 1  # 4-byte start code of the next NAL
        nal = data[begin:end]
        if nal:
            nals.append(nal)
    return nals


def nal_type(nal: bytes) -> int:
    return nal[0] & 0x1F


def is_keyframe(data: bytes) -> bool:
    """True when an access unit holds an IDR slice (SPS/PPS/SEI come first)."""
    return any(nal_type(nal) == NAL_IDR for nal in split_nals(data[:4096]) if nal)


def first_slice(nal: bytes) -> bool:
    """True for a VCL NAL whose first_mb_in_slice is 0 (ue(v) '1' bit)."""
    return nal_type(nal) in (NAL_SLICE, NAL_IDR) and len(nal) > 1 and bool(nal[1] & 0x80)


class AccessUnitParser:
    """Turn an arbitrary chunked Annex-B stream into complete access units.

    Every IDR is emitted with SPS/PPS in front (some encoders only write them
    once, which leaves a late joiner or a receiver recovering from loss unable
    to decode)."""

    def __init__(self):
        self.buffer = b""
        self.current: list[bytes] = []
        self.has_vcl = False
        self.sps: Optional[bytes] = None
        self.pps: Optional[bytes] = None

    def _finish(self) -> Optional[tuple[bytes, bool]]:
        if not self.has_vcl:
            return None
        nals = [nal for nal in self.current if nal_type(nal) != NAL_AUD]
        types = {nal_type(nal) for nal in nals}
        key = NAL_IDR in types
        if key:
            prefix = []
            if NAL_SPS not in types and self.sps:
                prefix.append(self.sps)
            if NAL_PPS not in types and self.pps:
                prefix.append(self.pps)
            nals = prefix + nals
        self.current, self.has_vcl = [], False
        return b"".join(START + nal for nal in nals), key

    def _push(self, nal: bytes) -> Optional[tuple[bytes, bool]]:
        kind = nal_type(nal)
        done = None
        boundary = kind in (NAL_AUD, NAL_SPS, NAL_PPS, NAL_SEI) or first_slice(nal)
        if boundary and self.has_vcl:
            done = self._finish()
        if kind == NAL_SPS:
            self.sps = nal
        elif kind == NAL_PPS:
            self.pps = nal
        self.current.append(nal)
        if kind in (NAL_SLICE, NAL_IDR):
            self.has_vcl = True
        return done

    def feed(self, chunk: bytes) -> list[tuple[bytes, bool]]:
        self.buffer += chunk
        # Keep the tail after the last start code: that NAL may be incomplete.
        last = self.buffer.rfind(b"\x00\x00\x01")
        if last <= 0:
            return []
        complete, self.buffer = self.buffer[:last], self.buffer[last:]
        if complete.endswith(b"\x00"):
            complete = complete[:-1]
            self.buffer = b"\x00" + self.buffer
        units = []
        for nal in split_nals(complete):
            unit = self._push(nal)
            if unit:
                units.append(unit)
        return units

    def flush(self) -> list[tuple[bytes, bool]]:
        units = []
        for nal in split_nals(self.buffer):
            unit = self._push(nal)
            if unit:
                units.append(unit)
        self.buffer = b""
        unit = self._finish()
        if unit:
            units.append(unit)
        return units


# ---------------------------------------------------------------- capture

def find_ffmpeg() -> Optional[str]:
    found = shutil.which("ffmpeg")
    if found or os.name != "nt":
        return found
    # winget's Gyan.FFmpeg links into %LOCALAPPDATA%\Microsoft\WinGet\Links,
    # which older shells started before the install do not have on PATH.
    base = os.path.join(os.environ.get("LOCALAPPDATA", ""), "Microsoft", "WinGet")
    link = os.path.join(base, "Links", "ffmpeg.exe")
    if os.path.exists(link):
        return link
    packages = os.path.join(base, "Packages")
    if os.path.isdir(packages):
        for root, _dirs, files in os.walk(packages):
            if "ffmpeg.exe" in files:
                return os.path.join(root, "ffmpeg.exe")
    return None


def find_mpv() -> Optional[str]:
    found = shutil.which("mpv")
    if found or os.name != "nt":
        return found
    # winget's shinchiro.mpv installs to Program Files without touching PATH
    # for shells that are already open.
    for base in (os.environ.get("ProgramFiles", r"C:\Program Files"), os.environ.get("LOCALAPPDATA", "")):
        for sub in ("MPV Player", "mpv", os.path.join("Programs", "mpv")):
            path = os.path.join(base, sub, "mpv.exe")
            if base and os.path.exists(path):
                return path
    return None


def find_player() -> Optional[list[str]]:
    """A native low-latency H.264 player reading raw Annex-B from stdin."""
    mpv = find_mpv()
    if mpv:
        return [mpv, "--no-config", "--profile=low-latency", "--untimed", "--no-cache",
                "--demuxer-lavf-format=h264", "--demuxer-lavf-o-add=fflags=+nobuffer",
                # Raw H.264 has no timestamps; the demuxer assumes 25 fps and
                # paced a 60 fps share down to ~25. A huge rate = show at once.
                "--demuxer-lavf-o-add=framerate=1000",
                "--demuxer-lavf-probe-info=nostreams", "--demuxer-lavf-analyzeduration=0",
                # Measured glass-to-glass on the laptop: hwdec with default queues
                # 255 ms, these latency settings 92 ms (software decode 125 ms).
                "--hwdec=auto-safe", "--hwdec-extra-frames=0", "--vd-queue-enable=no",
                "--video-latency-hacks=yes", "--vd-lavc-o=flags=+low_delay",
                "--demuxer-lavf-probesize=32", "--video-sync=desync", "--vd-lavc-threads=1",
                "--keep-open=no", "--force-window=immediate", "--no-audio",
                # Presenting on vsync capped an unfocused Hyprland window at
                # ~49 fps, so a 60 fps share fell further behind every second.
                # dmabuf-wayland hands VA-API frames to the compositor
                # (152 fps max); elsewhere present without waiting for vsync.
                *(["--vo=dmabuf-wayland,gpu-next", "--hwdec=vaapi"] if os.environ.get("WAYLAND_DISPLAY") else
                  ["--vulkan-swap-mode=immediate", "--opengl-swapinterval=0", "--d3d11-sync-interval=0"])]
    ffmpeg = find_ffmpeg()
    ffplay = shutil.which("ffplay") or (os.path.join(os.path.dirname(ffmpeg), "ffplay.exe") if ffmpeg else None)
    if ffplay and os.path.exists(ffplay):
        return [ffplay, "-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay",
                "-framedrop", "-probesize", "32", "-analyzeduration", "0", "-sync", "ext", "-framerate", "1000", "-f", "h264"]
    return None


def windows_encoders(ffmpeg: str) -> list[str]:
    try:
        out = subprocess.run([ffmpeg, "-hide_banner", "-encoders"], capture_output=True, text=True, timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return []
    return [name for name in ("h264_nvenc", "h264_amf", "h264_qsv") if name in out]


def windows_command(ffmpeg: str, encoder: str, monitor: int, width: int, height: int,
                    fps: int, bitrate: int, scale="gpu") -> list[str]:
    """FFmpeg ddagrab -> GPU H.264 encoder; frames never leave the GPU.

    scale: "gpu" (scale_d3d11), "none" (encode at the monitor's resolution, still
    zero-copy) or "cpu" (download + swscale). Some driver/FFmpeg combinations
    cannot create the scale_d3d11 output texture (seen with FFmpeg 8.1 on an RTX
    4080: "Could not create the texture (80070057)"), so the encoder process
    tries the next windows_candidates() entry when FFmpeg exits without a frame.
    """
    if scale is True:
        scale = "gpu"
    elif scale is False:
        scale = "none"
    graph = f"ddagrab=output_idx={max(0, monitor - 1)}:framerate={fps}:draw_mouse=1"
    if scale == "cpu":
        # Keep the display's shape: a 16:10 screen in a 16:9 box is not stretched.
        size = f",scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear" if width and height else ""
        graph += f",hwdownload,format=bgra{size},format=nv12"
    if encoder in ("h264_nvenc", "h264_amf") and scale == "gpu":
        # Scale and convert BGRA->NV12 on the GPU; the encoder reads the D3D11
        # texture directly (format is required or the filter cannot configure).
        graph += f",scale_d3d11=width={width or 'iw'}:height={height or 'ih'}:format=nv12"
    kbps = max(300, bitrate // 1000)
    common = ["-b:v", f"{kbps}k", "-maxrate", f"{kbps}k", "-bufsize", f"{max(kbps // 4, 200)}k",
              "-g", str(fps), "-bf", "0"]
    if encoder == "h264_nvenc":
        codec = ["-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull", "-rc", "cbr", "-zerolatency", "1",
                 "-delay", "0", "-forced-idr", "1", "-profile:v", "high"]
    elif encoder == "h264_amf":
        codec = ["-c:v", "h264_amf", "-usage", "ultralowlatency", "-quality", "speed", "-rc", "cbr"]
    elif encoder == "h264_qsv":
        if scale != "cpu":
            graph += ",hwmap=derive_device=qsv,format=qsv"
        codec = ["-c:v", "h264_qsv", "-preset", "veryfast", "-low_delay_brc", "1", "-async_depth", "1"]
    else:
        if scale != "cpu":
            graph += ",hwdownload,format=bgra"
        codec = ["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-pix_fmt", "yuv420p"]
    return [ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin", "-fflags", "nobuffer",
            "-filter_complex", graph, *codec, *common,
            "-bsf:v", "h264_metadata=aud=insert", "-flush_packets", "1", "-f", "h264", "-"]


def monitor_size(monitor: int) -> Optional[tuple[int, int]]:
    """Pixel size of display N (1-based, clamped), or None when unknown."""
    try:
        import mss
        with mss.mss() as capture:
            displays = capture.monitors[1:]
            chosen = displays[min(max(1, monitor), len(displays)) - 1]
            return int(chosen["width"]), int(chosen["height"])
    except Exception:
        return None


def windows_candidates(encoders: list[str], width: int, height: int,
                       display: Optional[tuple[int, int]] = None) -> list[tuple[str, str]]:
    """(encoder, scale mode) pairs to try in order; the first that yields a frame wins.

    FFmpeg lists every encoder it was BUILT with, not the ones this GPU has, so
    an AMD/Intel PC must be able to move past NVENC."""
    scaling = bool(width and height) and (width, height) != display
    plan = []
    for encoder in encoders:
        if encoder == "h264_qsv":
            plan.append((encoder, "cpu" if scaling else "none"))
        else:
            plan += [(encoder, mode) for mode in (("gpu", "cpu") if scaling else ("none", "cpu"))]
    return plan + [("libx264", "cpu")]


def fit_height(display: Optional[tuple[int, int]], height: int) -> tuple[int, int]:
    """Even size with the display's shape, at most `height` lines ((0, 0) = native)."""
    wide, high = display or (1920, 1080)
    if not height or height >= high:
        return (0, 0)
    return (round(wide * height / high / 2) * 2, height // 2 * 2)


def auto_level(bitrate: int) -> tuple[int, int]:
    """(max lines, fps) that still looks sharp at this bitrate; 0 lines = native size."""
    for floor, level in ((5_000_000, (0, 60)), (2_500_000, (1080, 60)), (1_200_000, (720, 60))):
        if bitrate >= floor:
            return level
    return (540, 30)


class NativeRate:
    """Next bitrate from one second of loss/RTT: down fast, up slowly."""
    FLOOR = 700_000

    def __init__(self, ceiling: int, lan: bool = True):
        self.ceiling, self.lan = ceiling, lan
        self.bad = self.good = 0
        self.best_rtt: Optional[float] = None
        self.hold = 0

    def update(self, current: int, loss: float, rtt: Optional[float]) -> Optional[int]:
        if rtt:
            self.best_rtt = min(rtt, self.best_rtt or rtt)
        # A growing queue (mobile data, a busy uplink) shows as delay before loss.
        delayed = bool(rtt and self.best_rtt and rtt > max(2.5 * self.best_rtt, self.best_rtt + 150))
        heavy = loss > 0.10
        self.bad = self.bad + 1 if loss > 0.03 or delayed else 0
        self.good = self.good + 1 if loss < 0.005 and not delayed else 0
        self.hold = max(0, self.hold - 1)
        if self.hold:
            return None  # reports still describe the previous rate
        if (self.bad >= 2 or heavy) and current > self.FLOOR:
            self.bad, self.hold = 0, 3
            return max(self.FLOOR, int(current * (0.5 if heavy else 0.7)))
        if self.good >= (6 if self.lan else 12) and current < self.ceiling:
            self.good, self.hold = 0, 2
            return min(self.ceiling, int(current * 1.35))
        return None


def linux_monitors() -> list[str]:
    try:
        out = subprocess.run(["gpu-screen-recorder", "--list-capture-options"], capture_output=True,
                             text=True, timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return []
    return [line.split("|", 1)[0] for line in out.splitlines()
            if "|" in line and not line.startswith("/dev/")]


def linux_command(monitor: int, width: int, height: int, fps: int, bitrate: int,
                  source: Optional[str] = None) -> list[str]:
    """gpu-screen-recorder: KMS/PipeWire dmabuf capture -> VA-API/NVENC, cursor embedded."""
    if source is None:
        monitors = linux_monitors()
        source = monitors[min(max(monitor, 1), len(monitors)) - 1] if monitors else "portal"
    command = ["gpu-screen-recorder", "-w", source, "-c", "h264", "-k", "h264", "-f", str(fps),
               "-fm", "cfr", "-keyint", "1", "-cursor", "yes", "-bm", "cbr", "-q", str(max(300, bitrate // 1000)),
               "-tune", "performance", "-encoder", "gpu", "-fallback-cpu-encoding", "yes", "-v", "no"]
    if width and height:
        command += ["-s", f"{width}x{height}"]
    return command + ["-o", "/dev/stdout"]


def native_available() -> Optional[str]:
    """Return why the native engine cannot run, or None when it can."""
    if os.name == "nt":
        return None if find_ffmpeg() else "FFmpeg not found (winget install Gyan.FFmpeg)"
    return None if shutil.which("gpu-screen-recorder") else "gpu-screen-recorder not installed"


class NativeEncoderProcess:
    """Run the native capture+encode helper and expose complete access units.

    New settings and crashes both start a fresh helper; the running one keeps
    feeding the share until the new one delivers its first keyframe, so a
    bitrate step does not freeze the picture."""

    def __init__(self, width, height, fps, bitrate, monitor=1, command=None):
        self.width, self.height, self.fps, self.bitrate, self.monitor = width, height, fps, bitrate, monitor
        self.units: "queue.Queue[tuple[bytes, bool, float]]" = queue.Queue(maxsize=120)
        self.encoder = "pending"
        self.frames = self.bytes = self.dropped = self.restarts = 0
        self.started_at = time.monotonic()
        self.error = ""
        self.process: Optional[subprocess.Popen] = None  # feeding the share
        self.pending: Optional[subprocess.Popen] = None  # started, no frame yet
        self.closed = threading.Event()
        self.ready = threading.Event()   # first frame arrived
        self.failed = threading.Event()  # nothing works here: use the built-in engine
        self.override = command
        self.lock = threading.RLock()
        self.waiting_for_key = False
        self.choice: tuple[str, str] = ("", "")
        self.broken: set[tuple[str, str]] = set()  # combinations that never gave a frame
        self.worked: set[tuple[str, str]] = set()
        self._ffmpeg = self._encoders = self._display = None

    def command(self) -> Optional[list[str]]:
        if self.override:
            self.encoder = "custom"
            return None if ("custom", "") in self.broken else list(self.override)
        if os.name == "nt":
            if not self._ffmpeg:
                self._ffmpeg = find_ffmpeg()
                if not self._ffmpeg:
                    raise RuntimeError("FFmpeg not found")
                self._encoders = windows_encoders(self._ffmpeg)
                self._display = monitor_size(self.monitor)
            plan = [item for item in windows_candidates(self._encoders, self.width, self.height, self._display)
                    if item not in self.broken]
            if not plan:
                return None
            self.choice = plan[0]
            self.encoder = self.choice[0]
            return windows_command(self._ffmpeg, self.encoder, self.monitor, self.width, self.height, self.fps,
                                   self.bitrate, scale=self.choice[1])
        self.choice = ("gpu-screen-recorder", "")
        self.encoder = "gpu-screen-recorder"
        return None if self.choice in self.broken else linux_command(self.monitor, self.width, self.height, self.fps, self.bitrate)

    def start(self):
        with self.lock:
            if self.closed.is_set():
                return self
            command = self.command()
            if command is None:
                self.failed.set()
                return self
            if self.override:
                self.choice = ("custom", "")
            flags = 0
            if os.name == "nt":
                flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) | getattr(subprocess, "ABOVE_NORMAL_PRIORITY_CLASS", 0)
            superseded = self.pending
            process = self.pending = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                                      stdin=subprocess.DEVNULL, bufsize=0, creationflags=flags)
            choice = self.choice
        if superseded:
            stop_process(superseded)
        threading.Thread(target=self._read, args=(process, choice), daemon=True).start()
        threading.Thread(target=self._errors, args=(process,), daemon=True).start()
        return self

    def wait_ready(self, timeout=8.0) -> bool:
        """True once a frame was encoded; False when every candidate failed or time ran out."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline and not self.failed.is_set():
            if self.ready.wait(0.05):
                return True
        return self.ready.is_set()

    def restart(self, width=None, height=None, fps=None, bitrate=None):
        """Apply new settings with a fresh helper (it cannot be reconfigured live)."""
        with self.lock:
            self.width = self.width if width is None else width
            self.height = self.height if height is None else height
            self.fps = fps or self.fps; self.bitrate = bitrate or self.bitrate
        self.start()

    def _errors(self, process):
        for line in iter(process.stderr.readline, b""):
            text = line.decode(errors="replace").strip()
            if text:
                self.error = text[-300:]

    def _promote(self, process, choice) -> bool:
        """The new helper delivers: switch the share to it and stop the old one."""
        with self.lock:
            if process is not self.pending or self.closed.is_set():
                return False
            old, self.process, self.pending = self.process, process, None
            self.worked.add(choice)
        self.error = ""
        self.ready.set()
        if old:
            threading.Thread(target=stop_process, args=(old,), daemon=True).start()
        return True

    def _read(self, process, choice):
        parser = AccessUnitParser()
        got_frame = False
        read = getattr(process.stdout, "read1", process.stdout.read)
        while not self.closed.is_set():
            try:
                chunk = read(1 << 16)
            except (OSError, ValueError):
                chunk = b""
            if not chunk:
                break
            now = time.monotonic()
            for unit, key in parser.feed(chunk):
                if not got_frame:
                    if not key:
                        continue
                    if not self._promote(process, choice):
                        stop_process(process)
                        return
                    got_frame = True
                elif process is not self.process:
                    return
                self._deliver(unit, key, now)
        self._ended(process, choice, got_frame)

    def _deliver(self, unit, key, now):
        self.frames += 1
        self.bytes += len(unit)
        with self.lock:
            if self.waiting_for_key and not key:
                self.dropped += 1
                return
            self.waiting_for_key = False
            try:
                self.units.put_nowait((unit, key, now))
            except queue.Full:
                # The network side stalled: drop the backlog and resume at
                # the next keyframe so the picture stays live, not late.
                self._clear()
                self.waiting_for_key = not key
                if key:
                    self.units.put_nowait((unit, key, now))

    def _clear(self):
        while True:
            try: self.units.get_nowait(); self.dropped += 1
            except queue.Empty: return

    def _ended(self, process, choice, got_frame):
        """The helper exited: try the next candidate, or bring a working one back."""
        try: process.wait(2)
        except subprocess.TimeoutExpired: stop_process(process)
        with self.lock:
            if self.closed.is_set() or process not in (self.process, self.pending):
                return
            if not got_frame and choice not in self.worked:
                self.broken.add(choice)
                retry = 0.0
            else:
                # Worked before: a fullscreen switch, the lock screen, a UAC
                # prompt or a display change took the desktop away for a moment.
                retry = 0.2 if got_frame else 1.0
                self.restarts += 1
        if retry and self.closed.wait(retry):
            return
        with self.lock:
            if self.closed.is_set() or (process is not self.pending and (process is not self.process or self.pending)):
                return
        try:
            self.start()
        except (OSError, RuntimeError) as exc:
            self.error = str(exc)
            self.failed.set()

    def get(self, timeout=0.5):
        return self.units.get(timeout=timeout)

    def resync(self):
        """Resume at a fresh keyframe (after a pause) instead of undecodable leftovers."""
        with self.lock:
            self._clear()
            self.waiting_for_key = True

    def drop_backlog(self):
        """Forget frames queued while the other side was still answering."""
        with self.lock:
            held = []
            while True:
                try: held.append(self.units.get_nowait())
                except queue.Empty: break
            keys = [index for index, item in enumerate(held) if item[1]]
            for item in held[keys[-1]:] if keys else []:
                self.units.put_nowait(item)
            self.waiting_for_key = not keys

    def snapshot(self) -> dict:
        elapsed = max(time.monotonic() - self.started_at, 1e-6)
        encoder = self.encoder + (f" (scale {self.choice[1]})" if self.choice[1] in ("gpu", "cpu") else "")
        return {"encode_fps": round(self.frames / elapsed, 1), "bitrate_out": round(self.bytes * 8 / elapsed),
                "dropped": self.dropped, "encoder": encoder, "error": self.error, "restarts": self.restarts}

    def reset_stats(self):
        self.frames = self.bytes = self.dropped = 0
        self.started_at = time.monotonic()

    def close(self):
        self.closed.set()
        with self.lock:
            running = [item for item in (self.process, self.pending) if item]
        for process in running:
            stop_process(process)


def stop_process(process: subprocess.Popen):
    if process.poll() is not None:
        return
    try:
        if os.name == "nt":
            process.kill()
        else:
            process.send_signal(2)  # gpu-screen-recorder finalizes on SIGINT
        process.wait(timeout=3)
    except (OSError, subprocess.TimeoutExpired):
        process.kill()


try:  # aiortc glue is optional so the parser stays unit-testable without it
    import av
    from aiortc.mediastreams import MediaStreamTrack, MediaStreamError

    class NativeH264Track(MediaStreamTrack):
        """Hands pre-encoded access units to aiortc's H.264 packetizer."""
        kind = "video"

        def __init__(self, source: NativeEncoderProcess):
            super().__init__()
            self.source = source
            self.first_at: Optional[float] = None
            self.sent = 0
            self.last_pts = -1

        async def recv(self):
            import asyncio
            loop = asyncio.get_running_loop()
            while True:
                if self.readyState != "live":
                    raise MediaStreamError
                try:
                    unit, _key, at = await loop.run_in_executor(None, self.source.get, 0.5)
                    break
                except queue.Empty:
                    continue
            if self.first_at is None:
                self.first_at = at
            packet = av.Packet(unit)
            # Several access units often arrive in one pipe read and would share
            # an arrival time; equal RTP timestamps make the receiver merge
            # them into one frame. Keep timestamps unique and roughly spaced.
            pts = int((at - self.first_at) * VIDEO_CLOCK)
            minimum = self.last_pts + VIDEO_CLOCK // (2 * max(1, self.source.fps)) if self.last_pts >= 0 else 0
            packet.pts = self.last_pts = max(pts, minimum)
            packet.time_base = Fraction(1, VIDEO_CLOCK)
            self.sent += 1
            return packet
except ImportError:  # pragma: no cover
    NativeH264Track = None  # type: ignore


# ---------------------------------------------------------------- receiver

class NativeViewer:
    """Pipe received H.264 access units into a native GPU-decoding player."""

    def __init__(self, title: str):
        self.title = title
        self.process: Optional[subprocess.Popen] = None
        self.frames = self.received = 0
        self.closed = threading.Event()
        self.waiting_key = True
        self.pending: list = []
        self.cond = threading.Condition()
        self.skipped = 0

    def start(self):
        command = find_player()
        if not command:
            raise RuntimeError("no native player (install mpv or ffplay)")
        if os.path.basename(command[0]).startswith("mpv"):
            command += [f"--title={self.title}", "-"]
        else:
            command += ["-window_title", self.title, "-i", "-"]
        self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                                        stderr=subprocess.DEVNULL)
        threading.Thread(target=self._writer, daemon=True).start()
        return self

    MAX_BACKLOG = 12  # frames (~200 ms at 60 fps) before skipping to a keyframe

    def write(self, data: bytes):
        """Called from aiortc's decoder thread; never blocks on the player."""
        self.received += 1
        if self.closed.is_set() or not self.process:
            return
        key = is_keyframe(data)
        if self.waiting_key and not key:
            return
        self.waiting_key = False
        with self.cond:
            self.pending.append((data, key))
            if len(self.pending) > self.MAX_BACKLOG:
                # The player fell behind: jump to the newest keyframe rather
                # than letting latency grow without bound.
                keys = [i for i, (_d, k) in enumerate(self.pending) if k]
                if keys and keys[-1] > 0:
                    self.skipped += keys[-1]
                    del self.pending[:keys[-1]]
            self.cond.notify()

    def _writer(self):
        while not self.closed.is_set():
            with self.cond:
                while not self.pending and not self.closed.is_set():
                    self.cond.wait(0.5)
                if self.closed.is_set():
                    return
                data, _key = self.pending.pop(0)
            try:
                self.process.stdin.write(data)
                self.process.stdin.flush()
                self.frames += 1
            except (OSError, ValueError):
                self.closed.set()

    def alive(self) -> bool:
        return bool(self.process) and self.process.poll() is None

    def close(self):
        self.closed.set()
        if self.process:
            try: self.process.stdin.close()
            except OSError: pass
            stop_process(self.process)


class PassthroughDecoder:
    """aiortc decoder stand-in: forwards depacketized H.264 instead of decoding."""

    def __init__(self, sink: NativeViewer):
        self.sink = sink

    def decode(self, encoded_frame) -> list:
        self.sink.write(encoded_frame.data)
        return []


def enlarge_socket_buffers(pc, size=4 * 1024 * 1024) -> int:
    """Give the ICE UDP sockets room for a keyframe burst.

    aiortc sends every packet of a frame back to back; with the default
    ~200 KB receive buffer a 1080p keyframe overflowed it even on loopback,
    losing hundreds of packets per second. Returns the buffer size granted."""
    import socket
    granted = 0
    for transceiver in pc.getTransceivers():
        for side in (transceiver.sender, transceiver.receiver):
            dtls = getattr(side, "transport", None)
            ice = getattr(getattr(dtls, "transport", None), "_connection", None)
            for protocol in getattr(ice, "_protocols", []) or []:
                sock = getattr(getattr(protocol, "transport", None), "get_extra_info", lambda _n: None)("socket")
                if sock is None:
                    continue
                for option in (socket.SO_RCVBUF, socket.SO_SNDBUF):
                    try:
                        sock.setsockopt(socket.SOL_SOCKET, option, size)
                    except OSError:
                        pass
                try:
                    granted = max(granted, sock.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF))
                except OSError:
                    pass
    return granted


_SINKS: dict = {}
_HOOK_LOCK = threading.Lock()


def install_receiver_hook():
    """Route H.264 decoding for registered receivers to a native viewer.

    aiortc creates decoders inside its receiver thread via get_decoder(); we
    wrap it once and consult a registry, so the legacy (Python decode) path is
    untouched for every other connection."""
    from aiortc import rtcrtpreceiver
    with _HOOK_LOCK:
        if getattr(rtcrtpreceiver.get_decoder, "_wire_native", False):
            return
        original = rtcrtpreceiver.get_decoder

        def get_decoder(codec):
            # The first decoder created after register_sink() belongs to it;
            # remember its thread so a second incoming share keeps its own.
            me = threading.current_thread()
            sink = _SINKS.get(me)
            if sink is None and codec.name.lower() == "h264":
                sink = _SINKS.pop("next", None)
                if sink is not None:
                    _SINKS[me] = sink
            if sink is not None and codec.name.lower() == "h264":
                return PassthroughDecoder(sink)
            return original(codec)
        get_decoder._wire_native = True
        rtcrtpreceiver.get_decoder = get_decoder


def register_sink(sink: NativeViewer):
    _SINKS["next"] = sink


def unregister_sink(sink: NativeViewer):
    for key in [key for key, value in list(_SINKS.items()) if value is sink]:
        _SINKS.pop(key, None)
