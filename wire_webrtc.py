"""Cross-platform WebRTC screen-share core.

Windows uses Windows.Graphics.Capture for application windows, prefers DXGI for
monitors, and falls back to MSS. Capture/encode/transport remain isolated so a
future Linux PipeWire backend can replace only LatestFrameCapture.
"""
import asyncio, ctypes, glob, json, logging, multiprocessing, os, platform, queue, shutil, subprocess, threading, time, warnings
from multiprocessing import shared_memory
from fractions import Fraction
import av
import mss
from wire_voice import np  # lazy numpy
from aiortc import AudioStreamTrack, RTCConfiguration, RTCIceServer, RTCPeerConnection, RTCSessionDescription, VideoStreamTrack, MediaStreamError
import aiortc.codecs.h264 as aiortc_h264
import wire_native
from aiortc.rtcrtpsender import RTCRtpSender
from av import VideoFrame
from av import AudioFrame
from av.audio.resampler import AudioResampler
try:
    from av.codec.hwaccel import HWAccel
except ImportError:  # PyAV < 14 has no hardware encode contexts
    HWAccel = None
from av.video.reformatter import Interpolation, VideoReformatter

# Windows capture backends (dxcam, soundcard, windows_capture) all pull in
# numpy (~19 MB RSS) and dxcam probes the GPU, so load them on first use.
_UNLOADED = object()
dxcam = sc = WindowsCapture = _UNLOADED


def _load_capture_modules() -> None:
    """Import the optional capture backends once; keeps values tests patched in."""
    global dxcam, sc, WindowsCapture
    if dxcam is _UNLOADED:
        try:
            import dxcam as _dxcam
        except Exception:  # COMError too: dxcam probes the GPU on import and fails without a desktop (SSH, services)
            _dxcam = None
        else:
            # Access-loss warnings are handled by the bounded fallback below. DXcam
            # can otherwise print the same warning hundreds of times into Wire.
            logging.getLogger("dxcam.dxcam").setLevel(logging.ERROR)
            logging.getLogger("dxcam.core.dxgi_duplicator").setLevel(logging.ERROR)
        dxcam = _dxcam
    if sc is _UNLOADED:
        try:
            import soundcard as _sc
        except ImportError:
            _sc = None
        sc = _sc
    if WindowsCapture is _UNLOADED:
        try:
            from windows_capture import WindowsCapture as _wc
        except (ImportError, OSError):
            _wc = None
        WindowsCapture = _wc


_H264_PROBE_LOCK = threading.Lock()
_H264_PROBE_COMPLETE = False
_H264_HARDWARE_ENCODER = None
_PREFER_H264_HARDWARE = True
_DIRECTORY_TURN = None


def _wgc_capture_process(width, height, fps, window_name, window_hwnd,
                         memory_name, sequence, status, stop, errors):
    """Own WGC in another process so its native wait cannot freeze Wire's GIL."""
    _load_capture_modules()
    memory = shared_memory.SharedMemory(name=memory_name)
    destination = np.ndarray((height, width, 4), dtype=np.uint8, buffer=memory.buf)
    reformatter = VideoReformatter()
    com_initialized = False
    winrt_initialized = False
    try:
        result = ctypes.windll.ole32.CoInitializeEx(None, 0)
        # multiprocessing's Windows bootstrap may already initialize this
        # process in a different COM apartment. RPC_E_CHANGED_MODE means COM
        # is usable, but this worker must not balance the earlier owner's init.
        if result & 0xffffffff == 0x80010106:
            com_initialized = False
        elif result not in (0, 1):
            raise OSError(f"COM initialization failed: 0x{result & 0xffffffff:08x}")
        else:
            com_initialized = True
        winrt_mode = 0 if result & 0xffffffff == 0x80010106 else 1
        winrt_result = ctypes.windll.combase.RoInitialize(winrt_mode)
        if winrt_result not in (0, 1):
            raise OSError(f"WinRT initialization failed: 0x{winrt_result & 0xffffffff:08x}")
        winrt_initialized = True
        capture = WindowsCapture(cursor_capture=True, draw_border=False,
                                 minimum_update_interval=max(1, round(1000 / fps) - 10),
                                 window_name=None if window_hwnd else window_name,
                                 window_hwnd=window_hwnd)

        @capture.event
        def on_frame_arrived(frame, capture_control):
            if stop.is_set():
                capture_control.stop()
                return
            converted = reformatter.reformat(VideoFrame.from_ndarray(frame.frame_buffer, format="bgra"),
                                             width=width, height=height, format="bgra",
                                             interpolation=Interpolation.FAST_BILINEAR)
            with sequence.get_lock():
                np.copyto(destination, converted.to_ndarray(format="bgra"))
                sequence.value += 1
                status.value = 1

        @capture.event
        def on_closed():
            stop.set()

        capture.start()
    except Exception as exc:
        status.value = -1
        try: errors.put_nowait(str(exc))
        except queue.Full: pass
    finally:
        stop.set()
        if winrt_initialized:
            ctypes.windll.combase.RoUninitialize()
        if com_initialized:
            ctypes.windll.ole32.CoUninitialize()
        memory.close()


def configure_turn(value):
    """Accept short-lived TURN credentials only from the authenticated directory."""
    global _DIRECTORY_TURN
    if not isinstance(value, dict):
        _DIRECTORY_TURN = None
        return False
    urls = value.get("urls")
    if isinstance(urls, str):
        urls = [urls]
    username, credential = value.get("username"), value.get("credential")
    if (not isinstance(urls, list) or not urls or len(urls) > 4
            or not all(isinstance(url, str) and url.startswith(("turn:", "turns:")) and len(url) <= 300 for url in urls)
            or not isinstance(username, str) or not 1 <= len(username) <= 200
            or not isinstance(credential, str) or not 1 <= len(credential) <= 300):
        _DIRECTORY_TURN = None
        return False
    _DIRECTORY_TURN = RTCIceServer(urls=urls, username=username, credential=credential)
    return True


# Hardware encoders are tried in this order; software x264 always remains the
# final fallback. VAAPI only appears when the local PyAV build includes it.
_H264_HARDWARE_ORDER = {
    "Windows": ("h264_nvenc", "h264_amf", "h264_qsv"),
    "Linux": ("h264_vaapi", "h264_nvenc", "h264_qsv"),
    "Darwin": ("h264_videotoolbox",),
}
_SHARE_FPS = 30
_ENCODE_MS = None


def h264_encoder_candidates(system=None, available=None):
    """Return hardware H.264 encoders worth probing on this platform."""
    system = system or platform.system()
    available = set(av.codecs_available if available is None else available)
    return [name for name in _H264_HARDWARE_ORDER.get(system, ()) if name in available]


def select_h264_encoder(candidates, probe):
    """First candidate whose probe succeeds, else software libx264."""
    for name in candidates:
        try:
            if probe(name):
                return name
        except Exception:
            continue
    return "libx264"


def _configure_h264_context(name, width, height, bitrate, fps=None):
    """Create one low-latency H.264 context without assuming a GPU vendor.

    Every encoder is set up for interactive use: no B-frames (they add at
    least one frame of delay), a two-second GOP so a lost keyframe heals
    quickly, and each vendor's low-latency rate control.
    """
    fps = int(fps or _SHARE_FPS)
    if name == "h264_vaapi":
        # VAAPI only encodes GPU surfaces; PyAV's hwaccel context uploads the
        # NV12 frames for us. Without it avcodec_open2 fails with EINVAL.
        codec = av.CodecContext.create(name, "w", hwaccel=HWAccel("vaapi", device=vaapi_render_node()))
    else:
        codec = av.CodecContext.create(name, "w")
    codec.width, codec.height = width, height
    codec.bit_rate = bitrate
    codec.pix_fmt = "nv12" if name == "h264_vaapi" else "yuv420p"
    codec.framerate = Fraction(fps, 1)
    codec.time_base = Fraction(1, fps)
    codec.gop_size = max(15, fps * 2)
    codec.max_b_frames = 0
    if name == "h264_nvenc":
        codec.options = {"preset": "p1", "tune": "ull", "rc": "cbr", "zerolatency": "1", "bf": "0", "delay": "0"}
    elif name == "h264_amf":
        codec.options = {"usage": "ultralowlatency", "quality": "speed", "rc": "cbr", "bf": "0"}
    elif name == "h264_qsv":
        codec.options = {"preset": "veryfast", "look_ahead": "0", "async_depth": "1", "bf": "0"}
    elif name == "h264_vaapi":
        codec.options = {"rc_mode": "CBR", "bf": "0"}
    else:
        # bframes/keyint/sliced-threads are x264 settings, not FFmpeg
        # AVOptions: passed directly they were silently ignored.
        codec.options = {"level": "42", "tune": "zerolatency", "preset": "veryfast", "rc-lookahead": "0",
                         "x264-params": f"bframes=0:keyint={max(15, fps * 2)}:sliced-threads=1"}
    codec.profile = "Baseline"
    return codec


def vaapi_render_node():
    """DRM render node for VAAPI: $WIRE_VAAPI_DEVICE, else the first one present."""
    chosen = os.environ.get("WIRE_VAAPI_DEVICE")
    if chosen:
        return chosen
    nodes = sorted(glob.glob("/dev/dri/renderD*"))
    return nodes[0] if nodes else "/dev/dri/renderD128"


def encoder_input(name, frame):
    """VAAPI takes NV12; every other encoder here takes the capture's yuv420p."""
    if name != "h264_vaapi" or frame.format.name == "nv12":
        return frame
    converted = frame.reformat(format="nv12")
    converted.pts, converted.time_base = frame.pts, frame.time_base
    converted.pict_type = frame.pict_type  # keep forced keyframes (PLI)
    return converted


def _probe_encoder(name):
    """Encode three real frames; some drivers only fail on the first packet."""
    codec = _configure_h264_context(name, 640, 360, 1_000_000)
    packets = []
    for index in range(3):
        frame = VideoFrame(640, 360, "yuv420p")
        frame.pts, frame.time_base = index * 3_000, Fraction(1, 90_000)
        packets.extend(codec.encode(encoder_input(name, frame)))
    packets.extend(codec.encode(None))
    return bool(packets)


def probe_h264_hardware():
    """Return an encoder only after it successfully encodes a real test frame."""
    global _H264_PROBE_COMPLETE, _H264_HARDWARE_ENCODER
    with _H264_PROBE_LOCK:
        if _H264_PROBE_COMPLETE:
            return _H264_HARDWARE_ENCODER
        _H264_PROBE_COMPLETE = True
        chosen = select_h264_encoder(h264_encoder_candidates(), _probe_encoder)
        _H264_HARDWARE_ENCODER = None if chosen == "libx264" else chosen
        return _H264_HARDWARE_ENCODER


def _wire_h264_encode_frame(self, frame, force_keyframe):
    """Use a verified hardware H.264 encoder, with transparent x264 fallback."""
    if self.codec and (frame.width != self.codec.width or frame.height != self.codec.height
                       or abs(self.target_bitrate - self.codec.bit_rate) / self.codec.bit_rate > 0.1):
        self.buffer_data = b""
        self.buffer_pts = None
        self.codec = None
    frame.pict_type = av.video.frame.PictureType.I if force_keyframe else av.video.frame.PictureType.NONE
    hardware_name = probe_h264_hardware() if _PREFER_H264_HARDWARE else None
    if self.codec is None and hardware_name:
        try:
            self.codec = _configure_h264_context(hardware_name, frame.width, frame.height, self.target_bitrate)
        except (av.FFmpegError, ValueError):
            self.codec = None
    if self.codec is None:
        self.codec = _configure_h264_context("libx264", frame.width, frame.height, self.target_bitrate)
    began = time.monotonic()
    try:
        data = b"".join(bytes(packet) for packet in self.codec.encode(encoder_input(self.codec.name, frame)))
    except av.FFmpegError:
        # A driver can disappear or reject a resolution after the initial
        # probe. Keep the share alive by switching to aiortc's x264 path.
        self.codec = _configure_h264_context("libx264", frame.width, frame.height, self.target_bitrate)
        data = b"".join(bytes(packet) for packet in self.codec.encode(frame))
    global _ENCODE_MS
    _ENCODE_MS = (time.monotonic() - began) * 1000 if _ENCODE_MS is None else _ENCODE_MS * 0.9 + (time.monotonic() - began) * 100
    if data:
        yield from self._split_bitstream(data)


# aiortc does not yet expose a public per-sender hardware encoder selector.
# Patch only its H.264 frame hook, preserving the stock encoder as fallback.
aiortc_h264.H264Encoder._encode_frame = _wire_h264_encode_frame
def _h264_get_bitrate(self):
    return getattr(self, "_wire_bitrate", None) or aiortc_h264.DEFAULT_BITRATE


def _h264_set_bitrate(self, bitrate):
    # aiortc pushes every REMB packet in here; a changed rate rebuilds the
    # encoder (and forces a keyframe). Keep it as an estimate only and let
    # WebRTCShare._adapt_network decide the real rate once per second.
    self._wire_estimate = int(bitrate)


aiortc_h264.H264Encoder.target_bitrate = property(_h264_get_bitrate, _h264_set_bitrate)


def set_encoder_bitrate(encoder, bitrate):
    if isinstance(encoder, aiortc_h264.H264Encoder):
        encoder._wire_bitrate = max(aiortc_h264.MIN_BITRATE, min(int(bitrate), aiortc_h264.MAX_BITRATE))
    else:
        encoder.target_bitrate = int(bitrate)


# aiortc clamps every encoder to 0.5-3 Mbps, which made 1080p60 targets
# silently ineffective. The setters read these module globals at call time.
aiortc_h264.MIN_BITRATE, aiortc_h264.MAX_BITRATE = 300_000, 50_000_000
try:
    import aiortc.codecs.vpx as aiortc_vpx
    aiortc_vpx.MIN_BITRATE, aiortc_vpx.MAX_BITRATE = 300_000, 50_000_000
except (ImportError, AttributeError):
    pass


def ice_configuration():
    """Use STUN for direct internet candidates; TURN is opt-in by environment.

    The directory only signals encrypted SDP. STUN lets endpoints learn their
    public UDP mapping; media remains DTLS-SRTP encrypted peer-to-peer. A host
    can provide its own TURN service without baking credentials into Wire:
    WIRE_TURN_URL, WIRE_TURN_USERNAME, and WIRE_TURN_CREDENTIAL.
    """
    servers = [RTCIceServer(urls=["stun:stun.l.google.com:19302", "stun:stun1.l.google.com:19302"])]
    turn_url = os.environ.get("WIRE_TURN_URL", "").strip()
    if turn_url:
        servers.append(RTCIceServer(urls=[turn_url], username=os.environ.get("WIRE_TURN_USERNAME"), credential=os.environ.get("WIRE_TURN_CREDENTIAL")))
    elif _DIRECTORY_TURN:
        servers.append(_DIRECTORY_TURN)
    return RTCConfiguration(iceServers=servers)


def network_diagnostics(timeout=20):
    """Gather real ICE candidates and prove whether the configured TURN responds."""
    async def probe():
        pc = RTCPeerConnection(ice_configuration())
        try:
            pc.createDataChannel("wire-diagnostic")
            await pc.setLocalDescription(await pc.createOffer())
            gatherer = pc.sctp.transport.transport.iceGatherer
            candidates = gatherer.getLocalCandidates()
            kinds = sorted({candidate.type for candidate in candidates})
            return {"candidate_types": kinds, "turn_configured": bool(_DIRECTORY_TURN or os.environ.get("WIRE_TURN_URL")),
                    "turn_reachable": "relay" in kinds}
        finally:
            await pc.close()
    return asyncio.run(asyncio.wait_for(probe(), timeout=timeout))


class AdaptiveBitrate:
    """Loss/RTT driven rate control layered on top of aiortc's REMB estimate.

    Called about once per second with receiver-report statistics. Heavy loss
    cuts the rate quickly, a clean link probes back up slowly, and a rate that
    stays far below the target steps the resolution down so a weak Wi-Fi link
    shows a softer picture instead of a frozen one.
    """
    SCALES = (1.0, 0.75, 0.5, 0.375)

    def __init__(self, max_bitrate, min_bitrate=300_000):
        self.max_bitrate = int(max_bitrate)
        self.min_bitrate = min(int(min_bitrate), self.max_bitrate)
        self.bitrate = self.max_bitrate
        self.level = 0
        self.low = self.high = 0
        self.base_rtt = None
        self.congested = False

    @property
    def scale(self):
        return self.SCALES[self.level]

    def update(self, loss_fraction=0.0, rtt_ms=None, estimate_bps=None):
        loss = max(0.0, min(1.0, float(loss_fraction or 0)))
        congested = False
        if rtt_ms is not None and rtt_ms > 0:
            self.base_rtt = rtt_ms if self.base_rtt is None else min(self.base_rtt * 1.01, rtt_ms)
            # A queue building up in the router shows as rising RTT before loss.
            congested = rtt_ms > self.base_rtt * 2 + 40
        self.congested = congested
        if loss > 0.10:
            self.bitrate *= 1 - 0.5 * loss
        elif loss > 0.02 or congested:
            self.bitrate *= 0.92
        else:
            self.bitrate *= 1.08
        # aiortc's REMB estimate starts low and ramps slowly even on a clean
        # LAN, so it only caps the rate once the link shows real trouble.
        if estimate_bps and (loss > 0.02 or congested):
            self.bitrate = min(self.bitrate, float(estimate_bps))
        self.bitrate = int(max(self.min_bitrate, min(self.max_bitrate, self.bitrate)))
        # Resolution follows the bitrate with hysteresis so it doesn't pump.
        ratio = self.bitrate / self.max_bitrate
        self.low = self.low + 1 if ratio < 0.35 else 0
        self.high = self.high + 1 if ratio > 0.70 else 0
        if self.low >= 2 and self.level < len(self.SCALES) - 1:
            self.level += 1
            self.low = 0
        elif self.high >= 4 and self.level > 0:
            self.level -= 1
            self.high = 0
        return self.bitrate, self.scale


# Fewer packets than this in a one-second report window (a static desktop
# sends a few small delta frames) make the loss fraction pure noise: three lost
# packets out of ten looked like 30% loss and shrank a LAN share to 720x404.
_MIN_LOSS_SAMPLE_PACKETS = 60


def interval_loss(lost_delta, sent_delta, reported_fraction=0.0):
    """Loss fraction for one report interval, ignoring statistically tiny samples."""
    if not sent_delta or sent_delta < _MIN_LOSS_SAMPLE_PACKETS:
        return 0.0
    return max(float(reported_fraction or 0), max(0, lost_delta) / sent_delta)


def capture_overloaded(capture_ms, capture_rate, target_fps):
    """True only when capture cannot keep up with the requested frame rate.

    Capture and conversion run on their own thread, so 11-12 ms per 1080p60
    frame (well inside the 16.7 ms budget) is sustainable; the old 75%
    threshold dropped a 60 fps share to 720p30 on an RTX 4080 PC.
    """
    return capture_ms > 1000 / target_fps and capture_rate < target_fps * 0.9


# Automatic quality ladder, best first: (width, height, fps, bitrate it needs).
QUALITY_LADDER = (
    (2560, 1440, 60, 25_000_000),
    (1920, 1080, 60, 15_000_000),
    (1920, 1080, 30, 9_000_000),
    (1600, 900, 30, 6_000_000),
    (1280, 720, 30, 4_000_000),
    (960, 540, 30, 2_000_000),
)


def quality_label(width, height, fps):
    return f"{height}p{fps}"


class QualityLadder:
    """Pick and keep adjusting the best resolution/fps for the link and machine.

    The start level comes from a short probe (bandwidth estimate and whether
    a hardware encoder works); afterwards one call per second steps down on
    sustained loss, queueing delay or encoder overrun, and back up only
    after a long clean period so the picture doesn't pump.
    """
    DOWN_AFTER = 2
    UP_AFTER = 10

    def __init__(self, max_width=2560, max_height=1440, max_fps=60, levels=QUALITY_LADDER):
        allowed = [level for level in levels if level[0] <= max_width and level[1] <= max_height and level[2] <= max_fps]
        self.levels = allowed or [levels[-1]]
        self.index = 0
        self.bad = self.good = 0
        self.up_after = self.UP_AFTER
        self.since_up = None  # intervals since the last step up

    @property
    def level(self):
        return self.levels[self.index]

    @property
    def label(self):
        return quality_label(*self.level[:3])

    def initial(self, bandwidth_bps, hardware, encode_ms=None):
        """Highest level the link can carry and the encoder can keep up with."""
        for index, (width, height, fps, need) in enumerate(self.levels):
            if bandwidth_bps is not None and need > bandwidth_bps:
                continue
            # Software x264 tops out around 1080p60 on a modern laptop CPU.
            if not hardware and width * height > 1920 * 1080:
                continue
            if encode_ms is not None and encode_ms * (width * height) / (1280 * 720) > 1000 / fps * 0.8:
                continue
            self.index = index
            break
        else:
            self.index = len(self.levels) - 1
        self.bad = self.good = 0
        return self.level

    def update(self, loss=0.0, congested=False, encode_overrun=False, bitrate_bps=None):
        """Feed one interval; returns the new level when it changes, else None."""
        if self.since_up is not None:
            self.since_up += 1
        need = self.level[3]
        starved = bitrate_bps is not None and bitrate_bps < need * 0.6
        if loss > 0.05 or congested or encode_overrun or starved:
            self.bad += 1
            self.good = 0
        else:
            self.bad = 0
            self.good += 1
        if self.bad >= self.DOWN_AFTER and self.index < len(self.levels) - 1:
            # Falling straight back after a step up means the upper level is
            # not sustainable: wait twice as long before trying it again.
            if self.since_up is not None and self.since_up <= self.up_after:
                self.up_after = min(self.up_after * 2, 160)
            self.since_up = None
            self.index += 1
            self.bad = self.good = 0
            return self.level
        if self.good >= self.up_after and self.index > 0:
            up_need = self.levels[self.index - 1][3]
            if bitrate_bps is None or bitrate_bps >= up_need * 0.9:
                self.since_up = 0
                self.index -= 1
                self.bad = self.good = 0
                return self.level
            self.good = 0
        return None


def scaled_size(width, height, scale):
    """Even dimensions for yuv420p, never below 320x180."""
    w = max(320, int(width * scale)) // 2 * 2
    h = max(180, int(height * scale)) // 2 * 2
    return w, h


def parse_hyprland_clients(text):
    """Map window titles to "x,y wxh" geometry from `hyprctl clients -j`."""
    try:
        clients = json.loads(text)
    except (TypeError, ValueError):
        return {}
    windows = {}
    if not isinstance(clients, list):
        return windows
    for client in clients:
        if not isinstance(client, dict) or client.get("hidden") or not client.get("mapped", True):
            continue
        title = str(client.get("title") or "").strip()
        at, size = client.get("at"), client.get("size")
        if (not title or title.startswith("Wire screen share -") or not isinstance(at, list) or not isinstance(size, list)
                or len(at) != 2 or len(size) != 2 or size[0] < 2 or size[1] < 2):
            continue
        name, number = title, 2
        while name in windows:
            name = f"{title} ({number})"; number += 1
        windows[name] = f"{int(at[0])},{int(at[1])} {int(size[0])}x{int(size[1])}"
    return windows


def wayland_windows():
    """Visible Hyprland windows; empty on other compositors."""
    if not os.environ.get("HYPRLAND_INSTANCE_SIGNATURE") or not shutil.which("hyprctl"):
        return {}
    try:
        output = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True, text=True, timeout=3).stdout
    except (OSError, subprocess.SubprocessError):
        return {}
    return parse_hyprland_clients(output)


def wayland_capture_available():
    return bool(os.environ.get("WAYLAND_DISPLAY")) and shutil.which("wf-recorder") is not None


class _WindowsCursor:
    """Real cursor image (with alpha) rendered through GDI and cached per handle.

    DXGI duplication omits the pointer. The image is drawn twice, on black and
    on white, which recovers alpha for colour, monochrome and inverting cursors.
    """
    def __init__(self):
        self.cache = {}

    def _render(self, handle):
        user32, gdi32 = ctypes.windll.user32, ctypes.windll.gdi32
        class IconInfo(ctypes.Structure):
            _fields_ = [("fIcon", ctypes.c_bool), ("xHotspot", ctypes.c_ulong), ("yHotspot", ctypes.c_ulong),
                        ("hbmMask", ctypes.c_void_p), ("hbmColor", ctypes.c_void_p)]
        info = IconInfo()
        if not user32.GetIconInfo(ctypes.c_void_p(handle), ctypes.byref(info)):
            return None
        for bitmap in (info.hbmMask, info.hbmColor):
            if bitmap: gdi32.DeleteObject(ctypes.c_void_p(bitmap))
        size = max(32, user32.GetSystemMetrics(13))
        V = ctypes.c_void_p
        for function in (user32.GetDC, gdi32.CreateCompatibleDC, gdi32.CreateDIBSection, gdi32.SelectObject, gdi32.CreateSolidBrush):
            function.restype = V
        class BitmapInfoHeader(ctypes.Structure):
            _fields_ = [("biSize", ctypes.c_uint32), ("biWidth", ctypes.c_int32), ("biHeight", ctypes.c_int32),
                        ("biPlanes", ctypes.c_uint16), ("biBitCount", ctypes.c_uint16), ("biCompression", ctypes.c_uint32),
                        ("biSizeImage", ctypes.c_uint32), ("biXPelsPerMeter", ctypes.c_int32), ("biYPelsPerMeter", ctypes.c_int32),
                        ("biClrUsed", ctypes.c_uint32), ("biClrImportant", ctypes.c_uint32)]
        header = BitmapInfoHeader(ctypes.sizeof(BitmapInfoHeader), size, -size, 1, 32, 0, 0, 0, 0, 0, 0)
        screen = V(user32.GetDC(None))
        dc = V(gdi32.CreateCompatibleDC(screen))
        images = []
        try:
            for background in (0x00000000, 0x00FFFFFF):
                bits = ctypes.c_void_p()
                bitmap = V(gdi32.CreateDIBSection(dc, ctypes.byref(header), 0, ctypes.byref(bits), None, 0))
                old = V(gdi32.SelectObject(dc, bitmap))
                brush = V(gdi32.CreateSolidBrush(background))
                class Rect(ctypes.Structure):
                    _fields_ = [("l", ctypes.c_long), ("t", ctypes.c_long), ("r", ctypes.c_long), ("b", ctypes.c_long)]
                user32.FillRect(dc, ctypes.byref(Rect(0, 0, size, size)), brush)
                gdi32.DeleteObject(brush)
                user32.DrawIconEx(dc, 0, 0, ctypes.c_void_p(handle), size, size, 0, None, 3)
                buffer = (ctypes.c_uint8 * (size * size * 4)).from_address(bits.value)
                images.append(np.frombuffer(buffer, dtype=np.uint8).reshape(size, size, 4)[:, :, :3].astype(np.int16).copy())
                gdi32.SelectObject(dc, old)
                gdi32.DeleteObject(bitmap)
        finally:
            gdi32.DeleteDC(dc)
            user32.ReleaseDC(None, screen)
        on_black, on_white = images
        alpha = np.clip(255 - (on_white - on_black).max(axis=2), 0, 255).astype(np.float32) / 255
        color = np.where(alpha[..., None] > 0, on_black / np.maximum(alpha[..., None], 1 / 255), 0)
        ys, xs = np.nonzero(alpha > 0.02)
        if not len(ys):
            return None
        bottom, right = ys.max() + 1, xs.max() + 1
        return (np.clip(color[:bottom, :right], 0, 255).astype(np.float32), alpha[:bottom, :right, None],
                int(info.xHotspot), int(info.yHotspot))

    def draw(self, frame, monitor):
        class Point(ctypes.Structure): _fields_ = [("x", ctypes.c_long), ("y", ctypes.c_long)]
        class CursorInfo(ctypes.Structure):
            _fields_ = [("cbSize", ctypes.c_uint32), ("flags", ctypes.c_uint32), ("hCursor", ctypes.c_void_p), ("pt", Point)]
        info = CursorInfo(); info.cbSize = ctypes.sizeof(CursorInfo)
        if not ctypes.windll.user32.GetCursorInfo(ctypes.byref(info)) or not info.flags & 1 or not info.hCursor:
            return False
        if info.hCursor not in self.cache:
            if len(self.cache) > 64: self.cache.clear()
            self.cache[info.hCursor] = self._render(info.hCursor)
        image = self.cache[info.hCursor]
        if image is None:
            return False
        color, alpha, hot_x, hot_y = image
        x, y = info.pt.x - monitor["left"] - hot_x, info.pt.y - monitor["top"] - hot_y
        top, left = max(0, y), max(0, x)
        bottom, right = min(frame.shape[0], y + color.shape[0]), min(frame.shape[1], x + color.shape[1])
        if bottom <= top or right <= left:
            return True
        source = (slice(top - y, bottom - y), slice(left - x, right - x))
        region = frame[top:bottom, left:right, :3]
        a = alpha[source]
        region[:] = (color[source] * a + region * (1 - a)).astype(np.uint8)
        return True


_CURSOR = _WindowsCursor()


def draw_windows_cursor(frame: "np.ndarray", monitor: dict) -> None:
    """Composite the real pointer; fall back to a plain arrow if GDI fails."""
    if os.name != "nt": return
    try:
        if not frame.flags.writeable:
            return
        if _CURSOR.draw(frame, monitor):
            return
    except Exception:
        pass
    class Point(ctypes.Structure): _fields_ = [("x", ctypes.c_long), ("y", ctypes.c_long)]
    point = Point()
    if not ctypes.windll.user32.GetCursorPos(ctypes.byref(point)): return
    x, y = point.x - monitor["left"], point.y - monitor["top"]
    if not (0 <= x < frame.shape[1] and 0 <= y < frame.shape[0]): return
    for offset, color in ((0, (0, 0, 0, 255)), (1, (255, 255, 255, 255))):
        for row in range(18):
            width = min(row // 2 + 1, 7)
            left, right = x + offset, x + width + offset
            yy = y + row + offset
            if 0 <= yy < frame.shape[0]: frame[yy, max(0, left):min(frame.shape[1], right)] = color


class LatestFrameCapture:
    """One-slot capture queue: slow encoders always receive the newest frame."""
    def __init__(self, width, height, fps, stats, monitor_index=1, window_name=None, window_hwnd=None):
        self.width, self.height, self.fps = width, height, fps
        self.stats = stats
        self.monitor_index = monitor_index
        self.window_name = window_name
        self.window_hwnd = window_hwnd
        self.frame = None; self.sequence = 0; self.lock = threading.Lock(); self.stop = threading.Event()
        self.paused = threading.Event()
        self.ready = threading.Event()
        self.reformatter = VideoReformatter()
        self.backend = "mss"
        self.backend_error = None
        self.captured_at = 0.0
        self.thread = threading.Thread(target=self._run, daemon=True)
    def start(self):
        self.thread.start()
        if self.window_name or self.window_hwnd:
            if not self.ready.wait(7) or self.frame is None:
                self.close()
                raise RuntimeError(self.backend_error or "application capture startup timed out")
    def _publish(self, raw, monitor, capture_cursor=True):
        began = time.monotonic()
        if capture_cursor:
            draw_windows_cursor(raw, monitor)
        with self.lock:
            width, height = self.width, self.height
        # Resize and convert on the capture worker.  Doing this in
        # ScreenTrack.recv serialized CPU preprocessing with WebRTC/NVENC and
        # capped a 1080p60 share well below its requested frame rate.  The
        # converted AV frame owns its buffers, so DXcam's ring-buffer image no
        # longer needs another full-resolution numpy copy either.
        frame = VideoFrame.from_ndarray(raw, format="bgra")
        frame = self.reformatter.reformat(
            frame, width=width, height=height, format="yuv420p",
            interpolation=Interpolation.FAST_BILINEAR,
        )
        with self.lock:
            self.sequence += 1
            self.frame = (frame, self.sequence)
            self.captured_at = began
            self.ready.set()
        self.stats.record_capture(time.monotonic() - began)

    def _run_wgc(self):
        """Capture one application through Windows.Graphics.Capture."""
        _load_capture_modules()
        if WindowsCapture is None or not (self.window_name or self.window_hwnd):
            raise RuntimeError("Windows.Graphics.Capture is unavailable")
        self.backend = "windows-graphics-capture"
        context = multiprocessing.get_context("spawn")
        memory = shared_memory.SharedMemory(create=True, size=self.width * self.height * 4)
        raw = np.ndarray((self.height, self.width, 4), dtype=np.uint8, buffer=memory.buf)
        sequence = context.Value("Q", 0)
        status = context.Value("i", 0)
        worker_stop = context.Event()
        errors = context.Queue(maxsize=1)
        process = context.Process(target=_wgc_capture_process,
                                  args=(self.width, self.height, self.fps, self.window_name,
                                        self.window_hwnd, memory.name, sequence, status, worker_stop, errors),
                                  name="wire-wgc", daemon=True)
        try:
            process.start()
            last_sequence = 0
            deadline = time.monotonic() + 4
            while not self.stop.is_set():
                if status.value < 0 or not process.is_alive():
                    try: detail = errors.get_nowait()
                    except queue.Empty: detail = "capture worker exited"
                    raise RuntimeError(f"Windows.Graphics.Capture failed: {detail}")
                with sequence.get_lock():
                    current = sequence.value
                    if current != last_sequence and not self.paused.is_set():
                        self._publish(raw, {"left": 0, "top": 0}, capture_cursor=False)
                        last_sequence = current
                if current:
                    deadline = float("inf")
                elif time.monotonic() > deadline:
                    raise RuntimeError("Windows.Graphics.Capture startup timed out")
                time.sleep(0.001)
        finally:
            worker_stop.set()
            if process.pid:
                process.join(timeout=3)
                if process.is_alive():
                    process.terminate()
                    process.join(timeout=1)
            memory.close()
            memory.unlink()
            errors.close()

    def _run_dxcam(self):
        _load_capture_modules()
        # DXcam uses Windows Desktop Duplication. It is much faster than a GDI
        # screenshot on high-refresh displays, but may be unavailable on older
        # drivers / remote desktop sessions, where MSS remains the fallback.
        with mss.mss() as cap:
            monitors = cap.monitors
            monitor_index = min(max(1, self.monitor_index), len(monitors) - 1)
            region = None
            if self.window_hwnd:
                class Rect(ctypes.Structure):
                    _fields_ = [("left", ctypes.c_long), ("top", ctypes.c_long),
                                ("right", ctypes.c_long), ("bottom", ctypes.c_long)]
                rect = Rect()
                if not ctypes.windll.user32.GetWindowRect(self.window_hwnd, ctypes.byref(rect)):
                    raise RuntimeError("selected application window is unavailable")
                center_x, center_y = (rect.left + rect.right) // 2, (rect.top + rect.bottom) // 2
                for index, candidate in enumerate(monitors[1:], 1):
                    if (candidate["left"] <= center_x < candidate["left"] + candidate["width"]
                            and candidate["top"] <= center_y < candidate["top"] + candidate["height"]):
                        monitor_index = index
                        break
                mon = monitors[monitor_index]
                left = max(0, rect.left - mon["left"]); top = max(0, rect.top - mon["top"])
                right = min(mon["width"], rect.right - mon["left"])
                bottom = min(mon["height"], rect.bottom - mon["top"])
                if right - left < 2 or bottom - top < 2:
                    raise RuntimeError("selected application window is outside the captured display")
                region = (left, top, right, bottom)
                publish_area = {"left": mon["left"] + left, "top": mon["top"] + top}
            else:
                mon = monitors[monitor_index]
                publish_area = mon
        camera = dxcam.create(output_idx=max(0, monitor_index - 1), output_color="BGRA", max_buffer_len=2)
        try:
            # A selected application may be completely static when sharing
            # starts. DXcam's change-only mode then returns no first frame and
            # makes a valid window look unavailable. Window sharing needs a
            # paced current frame; monitor sharing remains change-driven to
            # avoid wasting encode work on an idle desktop.
            camera.start(region=region, target_fps=min(self.fps, 120),
                         video_mode=bool(self.window_hwnd))
            timestamp = None
            last_frame_available = time.monotonic()
            while not self.stop.is_set():
                if self.paused.is_set():
                    time.sleep(0.02)
                    continue
                # Conversion completes synchronously before DXcam can reuse
                # its ring slot, so a borrowed view avoids a 14 MB copy for a
                # 2560x1440 BGRA desktop on every frame.
                item = camera.get_latest_frame(copy=False, with_timestamp=True)
                if item is None:
                    # DXGI access loss can leave DXcam retrying forever without
                    # raising. Fall back before it floods stderr or hangs /share.
                    if time.monotonic() - last_frame_available > 0.75:
                        raise RuntimeError("DXGI capture stopped producing frames")
                    time.sleep(0.001)
                    continue
                raw, next_timestamp = item
                last_frame_available = time.monotonic()
                if next_timestamp == timestamp:
                    time.sleep(0.001)
                    continue
                timestamp = next_timestamp
                self._publish(raw, publish_area)
        finally:
            try:
                camera.stop()
                camera.release()
            except Exception:
                pass

    def _run_mss(self):
        interval = 1 / self.fps
        with mss.mss() as cap:
            # mss index 0 is the virtual desktop; real displays start at 1.
            mon = cap.monitors[min(max(1, self.monitor_index), len(cap.monitors) - 1)]
            while not self.stop.is_set():
                if self.paused.is_set():
                    time.sleep(0.02)
                    continue
                began = time.monotonic()
                shot = cap.grab(mon)
                # BGRA buffer is passed straight to PyAV; no Pillow/JPEG/base64 step.
                raw = np.asarray(shot)
                self._publish(raw, mon)
                time.sleep(max(0, interval - (time.monotonic() - began)))

    def _run_wayland(self):
        """wlroots screencopy through wf-recorder; no portal dialog on Hyprland/Sway.

        wf-recorder scales and letterboxes to the share size, so every raw
        frame has a known length and the pointer is already composited.
        """
        self.backend = "wayland-screencopy"
        monitors = []
        try:
            monitors = json.loads(subprocess.run(["hyprctl", "monitors", "-j"], capture_output=True, text=True, timeout=3).stdout)
        except Exception:
            pass
        while not self.stop.is_set():
            with self.lock:
                width, height, fps = self.width, self.height, self.fps
            command = ["wf-recorder", "-y", "-c", "rawvideo", "-m", "rawvideo", "-x", "bgr0", "-r", str(fps),
                       "-F", f"scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2",
                       "-f", "/dev/stdout"]
            if self.window_name:
                geometry = wayland_windows().get(self.window_name)
                if not geometry:
                    raise RuntimeError("selected window is no longer open")
                command[1:1] = ["-g", geometry]
            elif monitors:
                index = min(max(1, self.monitor_index), len(monitors)) - 1
                command[1:1] = ["-o", str(monitors[index].get("name"))]
            process = subprocess.Popen(["nice", "-n", "5", *command] if shutil.which("nice") else command,
                                       stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0)
            size = width * height * 4
            buffer = bytearray(size)
            view = memoryview(buffer)
            try:
                while not self.stop.is_set():
                    with self.lock:
                        if (self.width, self.height, self.fps) != (width, height, fps):
                            break  # restart at the new adaptive size
                    filled = 0
                    while filled < size:
                        count = process.stdout.readinto(view[filled:])
                        if not count:
                            raise RuntimeError("wf-recorder stopped (is this a wlroots/Hyprland session?)")
                        filled += count
                    if self.paused.is_set():
                        continue
                    self._publish(np.frombuffer(buffer, dtype=np.uint8).reshape(height, width, 4), {}, capture_cursor=False)
            finally:
                process.terminate()
                try: process.wait(timeout=2)
                except subprocess.TimeoutExpired: process.kill()

    def _run(self):
        _load_capture_modules()
        lower_current_thread_priority()
        if os.name != "nt" and wayland_capture_available():
            try:
                self._run_wayland()
            except Exception as exc:
                self.backend_error = str(exc)
                self.stop.set()
                self.ready.set()
            return
        if os.name == "nt" and (self.window_name or self.window_hwnd):
            try:
                self._run_wgc()
                return
            except Exception as exc:
                self.backend_error = str(exc)
                # A full-monitor fallback would violate the user's explicit
                # window selection. DXGI may capture occlusion, but crops to
                # the selected HWND and never exposes the rest of the desktop.
                if dxcam is not None and self.window_hwnd:
                    try:
                        self.backend = "dxgi-window"
                        self._run_dxcam()
                        return
                    except Exception as fallback_exc:
                        self.backend_error += f"; DXGI window fallback failed: {fallback_exc}"
                self.stop.set()
                self.ready.set()
                return
        if os.name == "nt" and dxcam is not None:
            try:
                self.backend = "dxgi"
                self._run_dxcam()
                return
            except Exception as exc:
                # A capture backend must never prevent sharing on a low-end
                # PC, virtual machine, RDP session, or unsupported adapter.
                self.backend_error = str(exc)
                self.backend = "mss"
        self._run_mss()
    def latest(self):
        with self.lock: return self.frame
    def set_paused(self, paused):
        self.paused.set() if paused else self.paused.clear()
    def set_quality(self, width, height, fps):
        with self.lock:
            self.width, self.height, self.fps = width, height, fps
    def close(self):
        self.stop.set()
        if self.thread.is_alive() and threading.current_thread() is not self.thread:
            self.thread.join(timeout=2)


class ShareStats:
    """Thread-safe, low-overhead measurements for /share stats."""
    def __init__(self):
        self.started = time.monotonic(); self.lock = threading.Lock()
        self.capture_frames = self.sent_frames = self.received_frames = 0
        self.capture_ms = self.encode_ms = 0.0
        self.age_ms = None
        self.state = "new"

    def record_capture(self, elapsed):
        with self.lock:
            self.capture_frames += 1; self.capture_ms += elapsed * 1000

    def record_sent(self, elapsed):
        with self.lock:
            self.sent_frames += 1; self.encode_ms += elapsed * 1000

    def record_age(self, elapsed):
        with self.lock:
            self.age_ms = elapsed * 1000 if self.age_ms is None else self.age_ms * 0.9 + elapsed * 100

    def record_received(self):
        with self.lock: self.received_frames += 1

    def reset(self):
        with self.lock:
            self.started = time.monotonic()
            self.capture_frames = self.sent_frames = self.received_frames = 0
            self.capture_ms = self.encode_ms = 0.0

    def snapshot(self):
        with self.lock:
            seconds = max(0.001, time.monotonic() - self.started)
            return {
                "seconds": seconds, "state": self.state,
                "capture_fps": self.capture_frames / seconds,
                "send_fps": self.sent_frames / seconds,
                "receive_fps": self.received_frames / seconds,
                "capture_ms": self.capture_ms / max(1, self.capture_frames),
                "encode_ms": self.encode_ms / max(1, self.sent_frames),
                "queue_ms": self.age_ms or 0.0,
                "h264_ms": _ENCODE_MS or 0.0,
            }


def lower_current_thread_priority():
    """Run share capture below normal priority so the sharer's game stays smooth."""
    try:
        if os.name == "nt":
            kernel32 = ctypes.windll.kernel32
            kernel32.SetThreadPriority(kernel32.GetCurrentThread(), -1)  # THREAD_PRIORITY_BELOW_NORMAL
        elif hasattr(os, "setpriority"):
            # On Linux a thread id is a valid PRIO_PROCESS target.
            os.setpriority(os.PRIO_PROCESS, threading.get_native_id(), 5)
    except (OSError, AttributeError):
        pass


def next_send_time(taken_at, interval):
    """Earliest time ScreenTrack may take the next captured frame.

    Capture already runs at the target rate, so this only guards against
    bursts. Enforcing a full interval after a slightly late pick-up made two
    captures land between picks whenever capture jittered, and silently
    dropped ~18% of frames (60 fps capture, 49 fps sent).
    """
    return taken_at + interval * 0.75


class ScreenTrack(VideoStreamTrack):
    kind = "video"
    def __init__(self, capture):
        super().__init__()
        self.capture = capture
        self.last_sequence = -1
        self.next_frame_at = time.monotonic()
        self.timestamp = 0
    async def recv(self):
        # Do not encode the same desktop frame repeatedly when capture is the
        # bottleneck. Repeated frames consumed CPU/GPU without making motion
        # smoother and made weak PCs fall further behind.
        interval = 1 / self.capture.fps
        while True:
            now = time.monotonic()
            if now < self.next_frame_at:
                await asyncio.sleep(self.next_frame_at - now)
            began = time.monotonic()
            item = self.capture.latest()
            if item is None or item[1] == self.last_sequence:
                await asyncio.sleep(min(0.002, interval))
                continue
            frame, sequence = item
            self.last_sequence = sequence
            captured_at = getattr(self.capture, "captured_at", 0)
            if captured_at:
                self.capture.stats.record_age(time.monotonic() - captured_at)
            self.next_frame_at = next_send_time(time.monotonic(), interval)
            # RTP timestamps must be a small, monotonic media timeline. Using
            # Unix wall-clock values made FFmpeg/WebRTC pace some shares at a
            # few FPS despite capture and encode being fast enough.
            self.timestamp += round(90_000 / self.capture.fps)
            frame.pts = self.timestamp; frame.time_base = Fraction(1, 90_000)
            self.capture.stats.record_sent(time.monotonic() - began)
            return frame


class SystemAudioCapture:
    """Bounded WASAPI loopback capture; a slow sender drops old audio blocks."""
    def __init__(self):
        _load_capture_modules()
        if os.name != "nt":
            # Linux: record the default sink's monitor through PulseAudio or
            # pipewire-pulse. parec ships with both; no Python dependency.
            if not shutil.which("parec") or not shutil.which("pactl"):
                raise RuntimeError("system audio sharing needs parec/pactl (PipeWire or PulseAudio)")
            sink = subprocess.run(["pactl", "get-default-sink"], capture_output=True, text=True, timeout=3).stdout.strip()
            if not sink:
                raise RuntimeError("no default audio output to capture")
            self.error = None
            self.blocks = queue.Queue(maxsize=3)
            self.stop = threading.Event()
            self.process = subprocess.Popen(["parec", "-d", f"{sink}.monitor", "--format=s16le", "--rate=48000",
                                             "--channels=2", "--latency-msec=20", "--raw"],
                                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0)
            self.thread = threading.Thread(target=self._run_pulse, name="wire-system-audio", daemon=True)
            self.thread.start()
            return
        self.process = None
        if sc is None:
            raise RuntimeError("system audio sharing is unavailable on this computer")
        self.error = None
        self.ready = threading.Event()
        self.blocks = queue.Queue(maxsize=3)
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._run, name="wire-system-audio", daemon=True)
        self.thread.start()
        if not self.ready.wait(3) or self.error:
            self.stop.set()
            raise RuntimeError(f"Windows system audio capture failed: {self.error or 'startup timed out'}")

    def _run(self):
        _load_capture_modules()
        com_initialized = False
        try:
            result = ctypes.windll.ole32.CoInitializeEx(None, 0)
            if result not in (0, 1):
                raise OSError(f"COM initialization failed: 0x{result & 0xffffffff:08x}")
            com_initialized = True
            # Resolve and activate the WASAPI endpoint on its owning thread;
            # COM-backed audio objects must not be created on one thread and
            # then used from another.
            speaker = sc.default_speaker()
            if speaker is None:
                raise RuntimeError("no default Windows speaker is available")
            loopback = sc.get_microphone(speaker.id, include_loopback=True)
            if loopback is None or not loopback.isloopback:
                raise RuntimeError("Windows WASAPI loopback capture is unavailable")
            with warnings.catch_warnings():
                # A bounded queue intentionally drops late loopback blocks.
                # Soundcard reports that recoverable condition per block; do
                # not flood the terminal while WebRTC continues normally.
                warnings.simplefilter("ignore", sc.SoundcardRuntimeWarning)
                with loopback.recorder(samplerate=48_000, channels=2, blocksize=960) as recorder:
                    self.ready.set()
                    while not self.stop.is_set():
                        block = recorder.record(numframes=960)
                        try:
                            while self.blocks.full():
                                self.blocks.get_nowait()
                            self.blocks.put_nowait(block)
                        except queue.Empty:
                            pass
        except Exception as exc:
            self.error = exc
            self.stop.set()
            self.ready.set()
        finally:
            if com_initialized:
                ctypes.windll.ole32.CoUninitialize()

    def _run_pulse(self):
        size = 960 * 4
        try:
            while not self.stop.is_set():
                data = b""
                while len(data) < size:
                    chunk = self.process.stdout.read(size - len(data))
                    if not chunk:
                        raise RuntimeError("parec stopped")
                    data += chunk
                block = np.frombuffer(data, dtype=np.int16).reshape(-1, 2).astype(np.float32) / 32768
                try:
                    while self.blocks.full():
                        self.blocks.get_nowait()
                    self.blocks.put_nowait(block)
                except queue.Empty:
                    pass
        except Exception as exc:
            self.error = exc
            self.stop.set()

    def get(self):
        while not self.stop.is_set():
            try:
                return self.blocks.get(timeout=0.1)
            except queue.Empty:
                continue
        raise MediaStreamError from self.error

    def close(self):
        self.stop.set()
        if self.process:
            self.process.terminate()
        if self.thread.is_alive() and threading.current_thread() is not self.thread:
            self.thread.join(timeout=2)


class SystemAudioTrack(AudioStreamTrack):
    def __init__(self, capture):
        super().__init__()
        self.capture = capture
        self.timestamp = 0

    async def recv(self):
        samples = await asyncio.to_thread(self.capture.get)
        pcm = np.clip(samples, -1, 1)
        pcm = (pcm * 32767).astype(np.int16, copy=False)
        frame = AudioFrame.from_ndarray(pcm.reshape(1, -1), format="s16", layout="stereo")
        frame.sample_rate = 48_000
        frame.pts = self.timestamp
        frame.time_base = Fraction(1, 48_000)
        self.timestamp += len(samples)
        return frame


class SystemAudioPlayback:
    """Dedicated COM/WASAPI output worker with a bounded low-latency queue."""
    def __init__(self):
        _load_capture_modules()
        self.blocks = queue.Queue(maxsize=5)
        self.stop = threading.Event()
        self.ready = threading.Event()
        self.error = None
        self.thread = threading.Thread(target=self._run, name="wire-system-audio-playback", daemon=True)
        self.thread.start()
        if not self.ready.wait(3) or self.error:
            self.stop.set()
            raise RuntimeError(f"system audio playback failed: {self.error or 'startup timed out'}")

    def _run(self):
        _load_capture_modules()
        if os.name != "nt":
            return self._run_sounddevice()
        com_initialized = False
        try:
            result = ctypes.windll.ole32.CoInitializeEx(None, 0)
            if result not in (0, 1):
                raise OSError(f"COM initialization failed: 0x{result & 0xffffffff:08x}")
            com_initialized = True
            speaker = sc.default_speaker()
            if speaker is None:
                raise RuntimeError("no default Windows speaker is available")
            with speaker.player(samplerate=48_000, channels=2, blocksize=960) as player:
                self.ready.set()
                while not self.stop.is_set():
                    try:
                        player.play(self.blocks.get(timeout=0.1))
                    except queue.Empty:
                        continue
        except Exception as exc:
            self.error = exc
            self.stop.set()
            self.ready.set()
        finally:
            if com_initialized:
                ctypes.windll.ole32.CoUninitialize()

    def _run_sounddevice(self):
        try:
            import sounddevice
            with sounddevice.OutputStream(samplerate=48_000, channels=2, dtype="float32", blocksize=960, latency="low") as stream:
                self.ready.set()
                while not self.stop.is_set():
                    try:
                        stream.write(np.ascontiguousarray(self.blocks.get(timeout=0.1), dtype=np.float32))
                    except queue.Empty:
                        continue
        except Exception as exc:
            self.error = exc
            self.stop.set()
            self.ready.set()

    def put(self, block):
        try:
            while self.blocks.full():
                self.blocks.get_nowait()
            self.blocks.put_nowait(block)
        except queue.Empty:
            pass

    def close(self):
        self.stop.set()
        if self.thread.is_alive() and threading.current_thread() is not self.thread:
            self.thread.join(timeout=2)


class WebRTCShare:
    def __init__(self, signal, on_frame, on_state, width, height, fps, monitor_index=1, codec="auto", bitrate=8_000_000, hardware=True, adaptive=False, system_audio=False, window_name=None, window_hwnd=None, engine="legacy", maximum=False):
        self.maximum = bool(maximum)
        self.engine = engine if engine in ("native", "legacy") else "legacy"
        self.native = None; self.native_viewer = None; self.display = None; self.pli_count = 0
        self.signal, self.on_frame, self.on_state = signal, on_frame, on_state
        self.width, self.height, self.fps = width, height, fps
        self.monitor_index = monitor_index
        self.window_name = window_name
        self.window_hwnd = window_hwnd
        self.codec_requested = str(codec).upper()
        self.hardware_requested = bool(hardware)
        self.adaptive = bool(adaptive)
        self.system_audio = bool(system_audio)
        self.adaptation = "none"
        self.codec_used = "auto"
        # aiortc's bundled video encoders cap their validated operating range
        # at 0.5-20 Mbps. WebRTC congestion control can lower this as needed.
        self.target_bitrate = max(500_000, min(int(bitrate), 50_000_000))
        self.sender = None
        self.encoder_used = "pending"
        self.loop = asyncio.new_event_loop(); self.pc = None; self.capture = None; self.audio_capture = None
        self.stats = ShareStats()
        self.audio_frames = 0
        if self.adaptive:
            # Start high and let loss/RTT pull the rate down: aiortc's REMB
            # estimate ramps far too slowly to find a LAN's capacity itself.
            self.target_bitrate = max(self.target_bitrate, 20_000_000)
        self.rate = AdaptiveBitrate(self.target_bitrate)
        # The "auto" profile hands resolution and fps to the quality ladder.
        self.ladder = QualityLadder(max(width, 1920), max(height, 1080), 60) if self.adaptive else None
        if self.ladder:
            hardware = probe_h264_hardware() if self.hardware_requested else None
            self.width, self.height, self.fps, _ = self.ladder.initial(self.target_bitrate, bool(hardware))
            self.adaptation = f"auto: {self.ladder.label}"
        self.network = {}
        self.closed = threading.Event(); self.close_lock = threading.Lock()
        self.thread = threading.Thread(target=self._run, daemon=True); self.thread.start()
    def _run(self):
        asyncio.set_event_loop(self.loop)
        self.loop.run_forever()
        self.loop.run_until_complete(self.loop.shutdown_asyncgens())
        self.loop.close()
    def call(self, coro): return asyncio.run_coroutine_threadsafe(coro, self.loop)

    def codec_preferences(self):
        """Return only codecs the local aiortc/PyAV stack can actually use."""
        try:
            codecs = [item for item in RTCRtpSender.getCapabilities("video").codecs
                      if item.mimeType.lower() not in ("video/rtx", "video/red", "video/ulpfec")]
        except Exception:
            return []
        requested = self.codec_requested
        available = {item.mimeType.rsplit("/", 1)[-1].upper() for item in codecs}
        # H.264 is broadly interoperable and, in this packaged stack, probes
        # NVENC then falls back to x264. Never require a GPU to share.
        preferred = "H264" if requested == "AUTO" and "H264" in available else requested
        selected = [item for item in codecs if item.mimeType.rsplit("/", 1)[-1].upper() == preferred]
        if not selected and "H264" in available:
            # An unavailable choice (e.g. AV1 in this aiortc build) falls back
            # to H.264 so the GPU encoder can still be used.
            preferred = "H264"
            selected = [item for item in codecs if item.mimeType.rsplit("/", 1)[-1].upper() == "H264"]
        if not selected:
            selected = codecs
            preferred = selected[0].mimeType.rsplit("/", 1)[-1].upper() if selected else "auto"
        self.codec_used = preferred
        return selected
    async def _pc(self):
        if self.pc: return self.pc
        self.pc = RTCPeerConnection(ice_configuration())
        @self.pc.on("connectionstatechange")
        async def state():
            self.stats.state = self.pc.connectionState
            if self.pc.connectionState == "connected":
                # ICE setup can take several seconds; /share stats should
                # describe the active share, not the connection wait.
                self.stats.reset()
                if self.native: self.native.reset_stats(); self.native.drop_backlog()
                self.socket_buffer = wire_native.enlarge_socket_buffers(self.pc)
                if self.native_viewer: self.native_viewer.frames = 0
            self.on_state(self.pc.connectionState)
        @self.pc.on("track")
        def track(track):
            if track.kind == "video": asyncio.create_task(self._receive(track))
            elif track.kind == "audio": asyncio.create_task(self._receive_audio(track))
        return self.pc
    async def _receive(self, track):
        try:
            while True:
                frame = await track.recv()
                self.stats.record_received()
                self.on_frame(frame.to_ndarray(format="rgb24"))
            # (native viewer: frames go straight to the player; recv() blocks)
        except (MediaStreamError, asyncio.CancelledError):
            self.on_state("stream ended")
    async def _receive_audio(self, track):
        _load_capture_modules()
        if os.name == "nt" and sc is None:
            return
        resampler = AudioResampler(format="flt", layout="stereo", rate=48_000)
        playback = None
        try:
            playback = SystemAudioPlayback()
            while True:
                frame = await track.recv()
                self.audio_frames += 1
                for converted in resampler.resample(frame):
                    playback.put(converted.to_ndarray().reshape(-1, 2))
        except (MediaStreamError, asyncio.CancelledError):
            return
        except Exception:
            self.on_state("system audio unavailable")
        finally:
            if playback:
                playback.close()
    async def offer(self):
        global _PREFER_H264_HARDWARE, _SHARE_FPS
        _PREFER_H264_HARDWARE = self.hardware_requested
        _SHARE_FPS = self.fps
        pc = await self._pc()
        if self.engine == "native" and not await self._start_native():
            self.engine = "legacy"
        if self.native:
            transceiver = pc.addTransceiver(wire_native.NativeH264Track(self.native), direction="sendonly")
        else:
            self.fps = min(self.fps or 60, 60)  # the built-in engine cannot sustain more
            self.capture = LatestFrameCapture(self.width, self.height, self.fps, self.stats, self.monitor_index, self.window_name, self.window_hwnd); self.capture.start()
            transceiver = pc.addTransceiver(ScreenTrack(self.capture), direction="sendonly")
        self.sender = transceiver.sender
        if self.native:
            if "hist" in wire_native.TUNE: wire_native.widen_retransmission()
            if "pace" in wire_native.TUNE: self.sender.track.pacer = wire_native.Pacer(self.sender.transport)
        self._hook_keyframes()
        preferences = self.codec_preferences()
        if preferences:
            transceiver.setCodecPreferences(preferences)
        if self.system_audio:
            self.audio_capture = SystemAudioCapture()
            pc.addTransceiver(SystemAudioTrack(self.audio_capture), direction="sendonly")
        offer = await pc.createOffer(); await pc.setLocalDescription(offer)
        return {"sdp": pc.localDescription.sdp, "type": pc.localDescription.type, "resolution": [self.width, self.height], "fps": self.fps, "codec": self.codec_used, "bitrate": self.target_bitrate, "system_audio": self.system_audio, "source": "window" if self.window_name else "monitor", "engine": self.engine}
    async def _start_native(self):
        """Start the GPU helper; False = share with the built-in engine instead."""
        if self.window_name or self.window_hwnd:
            return False  # single windows are captured by the built-in engine
        reason = wire_native.native_available()
        if reason:
            self.on_state(f"{reason}; using the built-in engine")
            return False
        # Auto shares the display at its own size and 60 fps, then follows the link.
        width, height, fps = (0, 0, 60) if self.ladder else (self.width, self.height, self.fps)
        # Hardware H.264 at 1080p60 looks clean at ~12 Mbps (Discord Nitro
        # uses ~6-8); more only adds keyframe bursts that cost loss on Wi-Fi.
        bitrate = min(self.target_bitrate, int(os.environ.get("WIRE_NATIVE_MAX_BITRATE", 12_000_000)))
        if self.maximum:
            width = height = 0
            fps = self.fps or min(165, wire_native.refresh_rate(self.monitor_index))
            bitrate = int(os.environ.get("WIRE_NATIVE_MAX_BITRATE", 40_000_000 if fps <= 60 else 50_000_000))
        native = wire_native.NativeEncoderProcess(width, height, fps, bitrate, self.monitor_index)
        try:
            await asyncio.get_running_loop().run_in_executor(None, native.start)
            working = await asyncio.get_running_loop().run_in_executor(None, native.wait_ready, 12)
        except Exception as exc:
            working, native.error = False, str(exc)
        if not working or self.closed.is_set():
            native.close()
            self.on_state(f"GPU capture unavailable ({native.error or 'no picture'}); using the built-in engine")
            return False
        self.native, self.target_bitrate, self.fps = native, bitrate, fps
        self.display = await asyncio.get_running_loop().run_in_executor(None, wire_native.monitor_size, self.monitor_index)
        if self.maximum:
            self.width, self.height = self.display or (1920, 1080)
        if self.ladder:
            self.width, self.height = self.display or (1920, 1080)
            self.adaptation = f"auto: {self.height}p{fps}"
        self.codec_requested = "H264"
        self.encoder_used = native.encoder
        return True

    def _hook_keyframes(self):
        """Count PLI/FIR; the native helper answers with its 1 s GOP / forced IDR."""
        sender, original = self.sender, getattr(self.sender, "_send_keyframe", None)
        if not original:
            return
        def send_keyframe():
            self.pli_count += 1
            original()
        sender._send_keyframe = send_keyframe

    def start_native_viewer(self, title):
        """Decode on the GPU in mpv/ffplay instead of converting frames in Python."""
        if not wire_native.find_player():
            return False
        wire_native.install_receiver_hook()
        self.native_viewer = wire_native.NativeViewer(title).start()
        wire_native.register_sink(self.native_viewer)
        return True

    async def answer(self, offer):
        pc = await self._pc(); await pc.setRemoteDescription(RTCSessionDescription(offer["sdp"], offer["type"]))
        if self.native_viewer:
            if "hist" in wire_native.TUNE: wire_native.widen_retransmission()
            for transceiver in pc.getTransceivers():
                if transceiver.kind == "video" and "jit" in wire_native.TUNE:
                    wire_native.shorten_jitter_wait(transceiver.receiver)
        answer = await pc.createAnswer(); await pc.setLocalDescription(answer)
        return {"sdp": pc.localDescription.sdp, "type": pc.localDescription.type}
    async def remote(self, answer):
        await self.pc.setRemoteDescription(RTCSessionDescription(answer["sdp"], answer["type"]))
        if self.native:
            asyncio.create_task(self._adapt_native())
            return
        asyncio.create_task(self._apply_encoder_bitrate())
        asyncio.create_task(self._adapt_network())

    def _direct_lan(self):
        """True when both ends of the chosen route are private addresses."""
        import ipaddress
        try:
            for transceiver in self.pc.getTransceivers():
                connection = transceiver.sender.transport.transport._connection
                for pair in connection._nominated.values():
                    return all(item.type != "relay" and ipaddress.ip_address(item.host).is_private
                               for item in (pair.local_candidate, pair.remote_candidate))
        except (AttributeError, TypeError, ValueError):
            pass
        return False

    def _set_native(self, bitrate):
        """Move the helper to a bitrate; auto quality also picks size and fps for it."""
        size = {}
        label = f"{bitrate / 1e6:.1f} Mbps"
        if self.ladder:
            lines, fps = wire_native.auto_level(bitrate)
            display = self.display or (1920, 1080)
            width, height = wire_native.fit_height(self.display, lines)
            size = {"width": width, "height": height, "fps": fps}
            self.width, self.height, self.fps = width or display[0], height or display[1], fps
            self.adaptation = f"auto: {self.height}p{fps}"
            label = f"{self.height}p{fps}, {label}"
        else:
            self.adaptation = f"native {label}"
        self.on_state(f"network quality adjusted to {label}")
        return asyncio.get_running_loop().run_in_executor(None, lambda: self.native.restart(bitrate=bitrate, **size))

    async def _adapt_native(self):
        """Bitrate (and in auto, size) steps: down fast on loss or delay, up slowly."""
        while not self.closed.is_set() and self.pc and self.pc.connectionState != "connected":
            await asyncio.sleep(0.1)
        if self.closed.is_set() or not self.pc:
            return
        lan = self._direct_lan()
        if self.ladder and not lan and self.native.bitrate > 4_000_000:
            # Internet uplinks are often 5-20 Mbps: start low and climb.
            await self._set_native(4_000_000)
        policy = wire_native.NativeRate(self.target_bitrate, lan)
        last_lost = last_sent = None
        while not self.closed.is_set() and self.pc and self.native:
            await asyncio.sleep(1)
            try:
                report = await self.pc.getStats()
            except Exception:
                continue
            lost = sent = None; rtt = None; fraction_reported = 0.0
            for entry in report.values():
                if entry.type == "remote-inbound-rtp" and getattr(entry, "kind", None) == "video":
                    lost = getattr(entry, "packetsLost", 0) or 0
                    fraction_reported = getattr(entry, "fractionLost", 0) or 0
                    rtt = (getattr(entry, "roundTripTime", 0) or 0) * 1000 or None
                if entry.type == "outbound-rtp" and getattr(entry, "kind", None) == "video":
                    sent = getattr(entry, "packetsSent", 0) or 0
            fraction = 0.0
            if lost is not None and last_lost is not None and sent and last_sent is not None:
                fraction = interval_loss(lost - last_lost, sent - last_sent, fraction_reported)
            if lost is not None: last_lost = lost
            last_sent = sent
            self.network = {"loss": fraction, "rtt_ms": rtt, "bitrate": self.native.bitrate, "scale": 1.0}
            if self.sender and not self.sender._enabled:
                continue  # paused: nothing is being measured
            target = policy.update(self.native.bitrate, fraction, rtt)
            if target:
                await self._set_native(target)

    async def _adapt_network(self):
        """Follow receiver reports: lower bitrate, then resolution, on a bad link."""
        base_width, base_height = self.width, self.height
        applied = self.target_bitrate
        last_lost = last_sent = None
        while not self.closed.is_set() and self.pc and self.capture:
            await asyncio.sleep(1)
            encoder = getattr(self.sender, "_RTCRtpSender__encoder", None) if self.sender else None
            if not encoder or not hasattr(encoder, "target_bitrate"):
                continue
            # aiortc writes REMB estimates straight into the encoder; anything
            # other than our last value is a fresh bandwidth estimate.
            estimate = getattr(encoder, "_wire_estimate", None)
            if not isinstance(encoder, aiortc_h264.H264Encoder):
                estimate = encoder.target_bitrate if encoder.target_bitrate != applied else None
            try:
                report = await self.pc.getStats()
            except Exception:
                continue
            loss = rtt = None
            sent = None
            for entry in report.values():
                if entry.type == "remote-inbound-rtp" and getattr(entry, "kind", None) == "video":
                    lost = getattr(entry, "packetsLost", 0) or 0
                    rtt = (getattr(entry, "roundTripTime", 0) or 0) * 1000 or None
                    loss = (lost, getattr(entry, "fractionLost", 0) or 0)
                if entry.type == "outbound-rtp" and getattr(entry, "kind", None) == "video":
                    sent = getattr(entry, "packetsSent", 0) or 0
            fraction = 0.0
            if loss:
                if last_lost is not None and sent and last_sent is not None:
                    fraction = interval_loss(loss[0] - last_lost, sent - last_sent, loss[1])
                last_lost = loss[0]
            last_sent = sent
            bitrate, scale = self.rate.update(fraction, rtt, estimate)
            set_encoder_bitrate(encoder, bitrate)
            applied = encoder.target_bitrate
            self.network = {"loss": fraction, "rtt_ms": rtt, "bitrate": bitrate, "scale": scale}
            if self.ladder:
                self._step_ladder(fraction, bitrate)
                continue
            width, height = scaled_size(base_width, base_height, scale)
            if (width, height) != (self.capture.width, self.capture.height) and not self.adaptation.endswith("cpu"):
                self.capture.set_quality(width, height, self.capture.fps)
                self.width, self.height = width, height
                self.adaptation = f"{width}x{height}@{self.capture.fps} network"
                self.on_state(f"network quality adjusted to {width}x{height}, {bitrate / 1_000_000:.1f} Mbps")

    def _step_ladder(self, loss, bitrate):
        """One automatic-quality step from this second's network and encoder stats."""
        # The first seconds after connecting have no steady send rate yet and
        # used to read as encoder overrun, dropping every share to 1080p30.
        self._ladder_warmup = getattr(self, "_ladder_warmup", 0) + 1
        with self.stats.lock:
            captured, sent = self.stats.capture_frames, self.stats.sent_frames
        previous = getattr(self, "_ladder_counts", (captured, sent))
        self._ladder_counts = (captured, sent)
        capture_rate, send_rate = captured - previous[0], sent - previous[1]
        target = self.capture.fps
        # Encoder overrun: frames arrive but the encoder can't send them in time.
        overrun = capture_rate >= target * 0.75 and send_rate < target * 0.70
        if self._ladder_warmup <= 3:
            return
        level = self.ladder.update(loss, self.rate.congested, overrun, bitrate)
        if level:
            width, height, fps, _ = level
            self.capture.set_quality(width, height, fps)
            self.width, self.height, self.fps = width, height, fps
            self.adaptation = f"auto: {self.ladder.label}"
            self.on_state(f"automatic quality: {self.ladder.label}")

    async def _adapt_quality(self):
        """Lower an unsustainable automatic profile without reacting to a static desktop."""
        previous_capture = previous_sent = 0
        slow_intervals = 0
        while not self.closed.is_set() and self.capture:
            await asyncio.sleep(5)
            with self.stats.lock:
                captured, sent = self.stats.capture_frames, self.stats.sent_frames
                capture_ms = self.stats.capture_ms / max(1, captured)
            capture_rate = (captured - previous_capture) / 5
            send_rate = (sent - previous_sent) / 5
            previous_capture, previous_sent = captured, sent
            target = self.capture.fps
            # Low frame counts with cheap capture generally mean the desktop
            # is static, not that the machine is overloaded.
            overloaded = capture_overloaded(capture_ms, capture_rate, target)
            encoder_slow = capture_rate >= target * 0.75 and send_rate < target * 0.70
            slow_intervals = slow_intervals + 1 if overloaded or encoder_slow else 0
            if slow_intervals < 2:
                continue
            width, height, fps = self.capture.width, self.capture.height, self.capture.fps
            if fps > 30:
                fps = 30
            elif width > 1920:
                width, height = (1920, 1080)
            elif width > 1280:
                width, height = (1280, 720)
            else:
                return
            self.capture.set_quality(width, height, fps)
            self.width, self.height, self.fps = width, height, fps
            self.adaptation = f"{width}x{height}@{fps} cpu"
            self.on_state(f"automatic quality adjusted to {self.adaptation}")
            slow_intervals = 0

    async def _apply_encoder_bitrate(self):
        """Apply the chosen starting rate once aiortc creates its encoder."""
        for _ in range(100):
            if self.closed.is_set():
                return
            encoder = getattr(self.sender, "_RTCRtpSender__encoder", None) if self.sender else None
            if encoder and hasattr(encoder, "target_bitrate"):
                set_encoder_bitrate(encoder, self.target_bitrate)
                self._update_encoder_name(encoder)
                return
            await asyncio.sleep(0.05)

    def _update_encoder_name(self, encoder=None):
        encoder = encoder or (getattr(self.sender, "_RTCRtpSender__encoder", None) if self.sender else None)
        context = getattr(encoder, "codec", None)
        if context and getattr(context, "name", None):
            self.encoder_used = str(context.name)
    async def _stats(self):
        self._update_encoder_name()
        result = self.stats.snapshot()
        if not self.pc:
            return result
        report = await self.pc.getStats()
        result["adaptation"] = self.adaptation
        result["audio_frames"] = self.audio_frames
        result["engine"] = self.engine
        result["pli"] = self.pli_count
        result["socket_buffer"] = getattr(self, "socket_buffer", 0)
        if self.native:
            native = self.native.snapshot()
            result.update({"encoder": native["encoder"], "encode_fps": native["encode_fps"], "send_fps": native["encode_fps"],
                           "capture_fps": native["encode_fps"], "native_dropped": native["dropped"], "recent": self.sender.track.meter.read(), "native_restarts": native["restarts"]})
            if native["error"]: result["native_error"] = native["error"]
        if self.native_viewer:
            result["recent"] = self.native_viewer.meter.read(); result["gaps"] = self.native_viewer.gaps
            result["viewer"] = "native"; result["viewer_frames"] = self.native_viewer.frames; result["viewer_received"] = self.native_viewer.received; result["viewer_skipped"] = self.native_viewer.skipped
            result["receive_fps"] = self.native_viewer.frames / max(result.get("seconds", 1), 0.001)
        if self.network:
            result["loss_pct"] = round(self.network["loss"] * 100, 1)
            result["live_bitrate"] = self.network["bitrate"]
        for entry in report.values():
            if entry.type in ("inbound-rtp", "outbound-rtp") and getattr(entry, "kind", None) == "video":
                result["bitrate_bytes"] = getattr(entry, "bytesSent", getattr(entry, "bytesReceived", 0))
                result["packets_lost"] = getattr(entry, "packetsLost", 0)
            if entry.type == "remote-inbound-rtp" and getattr(entry, "kind", None) == "video":
                result["rtt_ms"] = round((getattr(entry, "roundTripTime", 0) or 0) * 1000)
            if entry.type == "remote-outbound-rtp" and getattr(entry, "kind", None) == "video":
                result.setdefault("rtt_ms", round((getattr(entry, "roundTripTime", 0) or 0) * 1000))
        if "rtt_ms" in result and self.capture:
            # One-way glass-to-glass estimate: capture + queue + encode + half RTT
            # + one frame of receive/decode. Clocks are not shared, so this is
            # an estimate built from measured parts, not a wall-clock diff.
            result["latency_ms"] = round(result["capture_ms"] + result["queue_ms"] + result["h264_ms"]
                                         + result["rtt_ms"] / 2 + 1000 / max(1, self.fps))
        try:
            transports = [item.sender.transport.transport for item in self.pc.getTransceivers() if item.sender.transport]
            pairs = [pair for transport in transports for pair in getattr(transport._connection, "_nominated", {}).values()]
            if pairs:
                local_type = pairs[0].local_candidate.type
                remote_type = pairs[0].remote_candidate.type
                result["route"] = "TURN RELAY" if "relay" in (local_type, remote_type) else "DIRECT"
                result["candidate_types"] = f"{local_type}/{remote_type}"
        except (AttributeError, TypeError):
            pass
        return result

    def snapshot(self):
        if self.loop.is_closed():
            return self.stats.snapshot()
        try:
            return self.call(self._stats()).result(timeout=1)
        except Exception:
            return self.stats.snapshot()

    def set_paused(self, paused):
        if self.native and self.sender:
            if not paused:
                self.native.resync()
            self.sender._enabled = not paused
            return True
        if not self.capture:
            return False
        self.capture.set_paused(paused)
        return True

    async def _shutdown(self):
        if self.native:
            self.native.close()
        if self.native_viewer:
            wire_native.unregister_sink(self.native_viewer); self.native_viewer.close()
        if self.capture:
            self.capture.close()
        if self.audio_capture:
            self.audio_capture.close()
        if self.pc:
            await self.pc.close()

    def close(self):
        """Drain aiortc transports before closing the owning asyncio loop."""
        with self.close_lock:
            if self.closed.is_set(): return
            self.closed.set()
            completed = True
            if self.pc and not self.loop.is_closed():
                try: self.call(self._shutdown()).result(timeout=8)
                except Exception: completed = False
            if self.capture: self.capture.close()
            if self.native: self.native.close()
            if self.native_viewer: wire_native.unregister_sink(self.native_viewer); self.native_viewer.close()
            # Do not tear down an event loop while aiortc is still draining its
            # ICE/DTLS tasks. That was the source of the pending-task warnings.
            if completed and not self.loop.is_closed(): self.loop.call_soon_threadsafe(self.loop.stop)
        if self.thread.is_alive() and threading.current_thread() is not self.thread:
            self.thread.join(timeout=9)
