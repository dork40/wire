"""wire: a small direct encrypted terminal chat for Windows."""

from __future__ import annotations

import base64
import binascii
import ctypes
import multiprocessing as mp
import queue
import getpass
import hashlib
import hmac
import ipaddress
import json
import os
import platform
import re
import shlex
import socket
import ssl
import struct
import subprocess
import shutil
import sys
import threading
import time
import types
import uuid
import zipfile
from collections import deque
from dataclasses import dataclass, field
from importlib.metadata import PackageNotFoundError, version as package_version
from pathlib import Path
from typing import Callable, Optional

from cryptography.exceptions import InvalidTag
from cryptography.fernet import Fernet, InvalidToken
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ed25519, x25519
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF
from importlib.util import find_spec as _find_spec

# Heavy/optional modules are imported on first use to keep `wire --version`
# and chat startup fast (PIL, tkinter, x509 and urllib.request cost ~45 ms).
_HAS_TK = _find_spec("tkinter") is not None


def _pil_image():
    from PIL import Image
    Image.MAX_IMAGE_PIXELS = 50_000_000
    return Image


def _tk_modules():
    """Return (tkinter, PIL.ImageTk) or (None, None) on minimal installs."""
    try:
        import tkinter as tk
        from PIL import ImageTk
    except ImportError:
        return None, None
    return tk, ImageTk
from wire_voice import np  # lazy: numpy loads on first use
import wire_voice
import mss
from wire_webrtc import WebRTCShare, configure_turn, ice_configuration, network_diagnostics, probe_h264_hardware, wayland_capture_available, wayland_windows
import wire_p2p

# prompt_toolkit (~15 MB RSS) is only needed by the interactive terminal loop;
# main() loads it, so importing wire (web/GUI paths, tests) stays lighter.
PromptSession = None
Condition = ConditionalContainer = Window = FormattedTextControl = None
patch_stdout = None
is_dumb_terminal = None


def load_prompt_toolkit() -> bool:
    global PromptSession, Condition, ConditionalContainer, Window, FormattedTextControl, patch_stdout, is_dumb_terminal
    try:
        from prompt_toolkit import PromptSession as _ps
        from prompt_toolkit.filters import Condition as _c
        from prompt_toolkit.layout.containers import ConditionalContainer as _cc, Window as _w
        from prompt_toolkit.layout.controls import FormattedTextControl as _f
        from prompt_toolkit.patch_stdout import patch_stdout as _p
        from prompt_toolkit.utils import is_dumb_terminal as _d
    except ImportError:
        return False
    PromptSession, Condition, ConditionalContainer, Window, FormattedTextControl, patch_stdout, is_dumb_terminal = _ps, _c, _cc, _w, _f, _p, _d
    return True

try:
    import msvcrt
except ImportError:
    msvcrt = None
try:
    import fcntl
except ImportError:
    fcntl = None

_AUDIO_MODULES: Optional[tuple] = None


def _audio_modules() -> tuple:
    """Lazily import (sounddevice, pynput.keyboard); ~95 ms, voice-only."""
    global _AUDIO_MODULES
    if _AUDIO_MODULES is None:
        try:
            import sounddevice as sd
        except Exception:
            sd = None
        try:
            from pynput import keyboard
        except Exception:  # needs an X server on Linux; only push-to-talk depends on it
            keyboard = None
        _AUDIO_MODULES = (sd, keyboard)
    return _AUDIO_MODULES


def _sd():
    return _audio_modules()[0]


def _keyboard():
    return _audio_modules()[1]

APP = "wire"
PORT = 46565
DEFAULT_DIRECTORY_HOST = "wirecmd.ddns.net"
CALL_WAIT = 90  # seconds a caller waits for an answer, as in wire-rs
CALL_ANSWER = 85  # a little less, so an answer in the last moment is not on its way too long
DEFAULT_DIRECTORY_PORT = 47666
LOCAL_HOSTS = ("localhost", "127.0.0.1", "::1")
RELEASE_MANIFEST_URL = "https://api.github.com/repos/dork40/wire/contents/release-manifest.json?ref=main"
RELEASE_SIGNING_PUBLIC_KEY = "BRO0YhoJwdmaB3ezYutx7VVbaSI205xR2x0pjS+H53M="
# Account data must never live beside a versioned package/executable.  Updates,
# pipx environments and portable builds can be replaced without losing users.
if os.name == "nt":
    DATA = Path(os.environ.get("LOCALAPPDATA", Path.home() / "AppData" / "Local")) / "Wire"
else:
    DATA = Path(os.environ.get("XDG_DATA_HOME", Path.home() / ".local" / "share")) / "wire"
USERS = DATA / "users.json"
SERVER_CONFIG = DATA / "server.json"
HISTORY_DIR = DATA / "history"
CONTACTS_DIR = DATA / "contacts"
SETTINGS_FILE = DATA / "settings.json"
DIRECTORY_KEYS_FILE = DATA / "directory-keys.json"
DOWNLOADS_DIR = Path.home() / "Downloads" / "Wire"
DIAGNOSTIC_LOG = DATA / "wire-diagnostics.log"


def parse_directory_endpoint(value: str) -> tuple[str, int]:
    """Parse a private Wire host without accepting URLs or shell-like input."""
    raw = value.strip()
    if not raw:
        raise ValueError("use: /private <server-ip-or-name>[:port]")
    if "://" in raw or any(char.isspace() for char in raw) or any(char in raw for char in "/\\@?#"):
        raise ValueError("enter only a server IP or DNS name, optionally followed by :port")
    host, port = raw, DEFAULT_DIRECTORY_PORT
    if raw.startswith("["):
        closing = raw.find("]")
        if closing < 0:
            raise ValueError("invalid IPv6 address")
        host = raw[1:closing]
        suffix = raw[closing + 1:]
        if suffix:
            if not suffix.startswith(":"):
                raise ValueError("invalid private server address")
            port = int(suffix[1:])
    elif raw.count(":") == 1:
        possible_host, possible_port = raw.rsplit(":", 1)
        if possible_port.isdigit():
            host, port = possible_host, int(possible_port)
    try:
        ipaddress.ip_address(host)
    except ValueError:
        if (len(host) > 253 or not re.fullmatch(
                r"(?=.{1,253}\.?$)(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)*[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.?", host)):
            # The pattern above intentionally excludes spaces, underscores and
            # punctuation that cannot occur in a normal DNS hostname.
            raise ValueError("invalid private server IP or DNS name")
    if not 1 <= port <= 65535:
        raise ValueError("server port must be between 1 and 65535")
    return host.rstrip("."), port


def load_directory_config() -> dict:
    try:
        saved = json.loads(SERVER_CONFIG.read_text(encoding="utf-8"))
        host, port = str(saved["host"]), int(saved["port"])
        if not 1 <= port <= 65535:
            raise ValueError
        inferred_mode = "public" if host.lower() == DEFAULT_DIRECTORY_HOST and port == DEFAULT_DIRECTORY_PORT else "private"
        mode = saved.get("mode") if saved.get("mode") in ("public", "private") else inferred_mode
        return {"mode": mode, "host": host, "port": port}
    except (OSError, ValueError, TypeError, KeyError, json.JSONDecodeError):
        return {"mode": "public", "host": DEFAULT_DIRECTORY_HOST, "port": DEFAULT_DIRECTORY_PORT}


def save_directory_config(mode: str, host: str, port: int) -> None:
    replace_private_bytes(SERVER_CONFIG, json.dumps({"mode": mode, "host": host, "port": port}).encode("utf-8"))
IMAGE_EXTENSIONS = {".png", ".jpg", ".jpeg", ".gif", ".bmp", ".webp"}
MAX_IMAGE_BYTES = 20 * 1024 * 1024
IMAGE_CHUNK_BYTES = 40 * 1024
MAX_FILE_BYTES = 2 * 1024 * 1024 * 1024
MAX_MESSAGE_CHARS = 32_000
FILE_CHUNK_BYTES = 64 * 1024
# The directory accepts up to 1 MB frames, but small chunks avoid making text,
# voice, and control packets wait behind a huge encoded video/file packet.
# Peer-to-peer attachments travel over a WebRTC data channel, so they are not
# bound by the directory's relay budget: bigger chunks, each with its own hash.
P2P_FILE_CHUNK_BYTES = 128 * 1024
P2P_CONNECT_SECONDS = 45
P2P_RING_SECONDS = 5  # how long to wait for a call before asking for it
# What the directory answers to an /open or /accept that cannot work.
ROOM_ERRORS = ("user is offline or does not exist", "cannot open a room with yourself", "requester is no longer online")
GROUP_RETRY_SECONDS = 20
DEVICE_LOCAL_SETTINGS = ("voice_input", "voice_output", "voice_input_name", "voice_output_name",
                         "stream_monitor", "stream_window", "stream_source")
GROUP_MISSED_LIMIT = 500
# Directories refuse clients older than this: 1.6 is peer-to-peer only.
PROTOCOL_VERSION = "1.6.0"
# Images at least this large are re-encoded to WebP when that saves space;
# "/send --original <path>" always sends the file untouched.
WEBP_MIN_BYTES = 256 * 1024
# Conservative fallback for older directories that do not advertise their
# relay capacity. Newer directories negotiate a much higher safe pace.
VIDEO_EXTENSIONS = {".mp4", ".mkv", ".webm", ".avi", ".mov", ".m4v"}
TRANSFER_TEMP_DIR = DATA / "transfer-temp"
STREAM_RESOLUTIONS = [(640, 360), (854, 480), (1280, 720), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)]
# The Python/aiortc path cannot honestly sustain 90/120 FPS across supported
# hardware. Keep the menu to targets it can reasonably measure and report.
STREAM_FPS = [15, 24, 30, 60]
# This is a target, not a promise: actual FPS also depends on the PC and LAN.
STREAM_BITRATES = [1, 2, 4, 8, 12, 20, 35, 50]
STREAM_PROFILES = ("auto", "low-resource", "balanced", "smooth", "gaming", "ultra")
TRANSFER_ID_RE = re.compile(r"^[0-9a-f]{32}$")
# OWASP-equivalent scrypt work factor with modest RAM use for older laptops.
CURRENT_KDF = {"name": "scrypt", "n": 2**14, "r": 8, "p": 5}
PRINT_LOCK = threading.Lock()
ACTIVE_PROMPT = "wire"
SAFE_PROMPT_ACTIVE = False
PROMPT_APPLICATION = None
PROMPT_WAITING = False
PENDING_OUTPUT: list[str] = []
PROMPT_REFRESH_LOCK = threading.Lock()
PROMPT_REFRESH_TIMER: Optional[threading.Timer] = None


def migrate_portable_data() -> None:
    """One-time migration from old project / portable locations; never overwrites data."""
    if USERS.exists():
        return
    candidates = [Path(__file__).with_name("wire-data"), Path(sys.executable).parent / "wire-data"]
    for legacy in candidates:
        if not (legacy / "users.json").exists():
            continue
        DATA.mkdir(parents=True, exist_ok=True)
        for source in legacy.iterdir():
            destination = DATA / source.name
            if destination.exists(): continue
            if source.is_dir(): shutil.copytree(source, destination)
            else: shutil.copy2(source, destination)
        break


migrate_portable_data()


def b64(raw: bytes) -> str:
    return base64.b64encode(raw).decode("ascii")


def unb64(value: str) -> bytes:
    return base64.b64decode(value.encode("ascii"), validate=True)


def derive(password: str, salt: bytes, parameters: Optional[dict] = None) -> bytes:
    """Derive an account key; untagged accounts retain their legacy settings."""
    params = parameters if isinstance(parameters, dict) else {"n": 2**14, "r": 8, "p": 1}
    n, r, p = int(params.get("n", 2**14)), int(params.get("r", 8)), int(params.get("p", 1))
    if n not in (2**14, 2**15, 2**16, 2**17) or r != 8 or not 1 <= p <= 5:
        raise ValueError("unsupported password protection parameters")
    return hashlib.scrypt(password.encode("utf-8"), salt=salt, n=n, r=r, p=p, dklen=32)


def safe_terminal_text(value: object) -> str:
    """Remove terminal commands while preserving ordinary Unicode and newlines."""
    text = str(value)
    return "".join(char for char in text if char in "\n\t" or (ord(char) >= 32 and not 127 <= ord(char) <= 159))


def valid_transfer_id(value: object) -> bool:
    return isinstance(value, str) and TRANSFER_ID_RE.fullmatch(value) is not None


def valid_share_offer(offer: object, expected_id: object = None) -> bool:
    """Reject malformed WebRTC metadata before it reaches native media code."""
    if not isinstance(offer, dict) or not valid_transfer_id(offer.get("id")):
        return False
    if expected_id is not None and offer["id"] != expected_id:
        return False
    resolution = offer.get("resolution")
    if (not isinstance(resolution, (list, tuple)) or len(resolution) != 2
            or any(isinstance(value, bool) or not isinstance(value, int) or not 240 <= value <= 8192
                   for value in resolution)):
        return False
    fps = offer.get("fps")
    if isinstance(fps, bool) or not isinstance(fps, int) or not 1 <= fps <= 240:
        return False
    codec = offer.get("codec", "auto")
    return (isinstance(offer.get("sdp"), str) and 0 < len(offer["sdp"]) <= 2_000_000
            and isinstance(offer.get("type", "offer"), str)
            and isinstance(codec, str) and len(codec) <= 16)


def protect_private_path(path: Path, directory: bool = False) -> None:
    """Use owner-only permissions where POSIX permissions are meaningful."""
    if os.name == "nt":
        return
    try:
        path.chmod(0o700 if directory else 0o600)
    except OSError:
        pass


def replace_private_bytes(target: Path, payload: bytes) -> None:
    """Atomically replace private client state so interruption cannot truncate it."""
    target.parent.mkdir(parents=True, exist_ok=True)
    protect_private_path(target.parent, directory=True)
    temporary = target.parent / f".{target.name}.{uuid.uuid4().hex}.tmp"
    try:
        temporary.write_bytes(payload)
        protect_private_path(temporary)
        temporary.replace(target)
        protect_private_path(target)
    finally:
        temporary.unlink(missing_ok=True)


class UnreadableFile(ValueError):
    """A private file exists but cannot be read, decrypted or understood.

    `copy` is where its bytes were saved aside, or None when even the raw
    bytes could not be read or the copy could not be written."""
    def __init__(self, message: str, path: Path, damaged: bool = False, copy: Optional[Path] = None) -> None:
        super().__init__(message)
        self.path, self.damaged, self.copy = path, damaged, copy


def aside_path(path: Path, data: Optional[bytes]) -> Path:
    """Name for the kept copy; the same bytes always get the same name."""
    label = hashlib.sha256(data).hexdigest()[:16] if data is not None else uuid.uuid4().hex[:16]
    return path.with_name(f"{path.name}.unreadable-{label}")


def copy_unreadable(path: Path, data: bytes) -> Optional[Path]:
    copy = aside_path(path, data)
    try:
        if not copy.exists() or copy.read_bytes() != data:
            replace_private_bytes(copy, data)
        return copy
    except OSError:
        return None


def pin_directory_public(host: str, port: int, server_public: bytes) -> None:
    if len(server_public) != 32:
        raise ConnectionError("directory TLS identity is invalid")
    configured = os.environ.get("WIRE_DIRECTORY_KEY")
    if configured:
        try:
            expected = unb64(configured)
        except Exception as exc:
            raise ConnectionError("WIRE_DIRECTORY_KEY is not valid base64") from exc
        if not hmac.compare_digest(server_public, expected):
            raise ConnectionError("directory signing key does not match WIRE_DIRECTORY_KEY")
    endpoint = f"{host.lower()}:{port}"
    try:
        pins = json.loads(DIRECTORY_KEYS_FILE.read_text(encoding="utf-8"))
        if not isinstance(pins, dict):
            raise ValueError("not a list of servers")
    except FileNotFoundError:
        pins = {}
    except (OSError, ValueError) as exc:
        # Starting over here would trust whatever key the server shows now.
        raise ConnectionError(f"cannot read the saved server identities in {DIRECTORY_KEYS_FILE}, so this server "
                              "cannot be checked; put back a good copy, or move that file away to start over") from exc
    encoded = b64(server_public)
    if endpoint in pins and not hmac.compare_digest(str(pins[endpoint]), encoded):
        raise ConnectionError("SAFETY WARNING: directory identity changed; connection refused")
    if endpoint not in pins:
        DATA.mkdir(parents=True, exist_ok=True)
        protect_private_path(DATA, directory=True)
        pins[endpoint] = encoded
        temporary = DIRECTORY_KEYS_FILE.with_suffix(".tmp")
        temporary.write_text(json.dumps(pins, indent=2), encoding="utf-8")
        protect_private_path(temporary)
        temporary.replace(DIRECTORY_KEYS_FILE)
        protect_private_path(DIRECTORY_KEYS_FILE)
        say(f"saved directory safety identity: {fingerprint(server_public)}")


def open_directory_socket(host: str, port: int, timeout: float) -> tuple[ssl.SSLSocket, bytes]:
    raw = socket.create_connection((host, port), timeout=timeout)
    try:
        context = ssl.create_default_context()
        context.check_hostname = False
        context.verify_mode = ssl.CERT_NONE
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        secure = context.wrap_socket(raw, server_hostname=host)
        from cryptography import x509
        certificate = x509.load_der_x509_certificate(secure.getpeercert(binary_form=True))
        public = certificate.public_key()
        if not isinstance(public, ed25519.Ed25519PublicKey):
            raise ConnectionError("directory TLS certificate uses an unsupported key")
        server_public = public.public_bytes_raw()
        pin_directory_public(host, port, server_public)
        return secure, server_public
    except Exception:
        raw.close()
        raise


def load_users() -> dict:
    try:
        users = json.loads(USERS.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    # Older releases stored the complete password-derived encryption key as a
    # password "check". Fernet authentication already verifies the password,
    # so delete that dangerous duplicate immediately, before login.
    changed = False
    for account in users.values() if isinstance(users, dict) else ():
        if isinstance(account, dict) and "check" in account:
            account.pop("check", None)
            changed = True
    if changed:
        save_users(users)
    return users


def save_users(users: dict) -> None:
    DATA.mkdir(parents=True, exist_ok=True)
    protect_private_path(DATA, directory=True)
    temp = USERS.with_suffix(".tmp")
    temp.write_text(json.dumps(users, indent=2), encoding="utf-8")
    protect_private_path(temp)
    temp.replace(USERS)
    protect_private_path(USERS)


def parse_settings(saved: object) -> dict:
    """Fill in and limit saved settings; {} gives the defaults, nonsense raises ValueError."""
    try:
        noise = saved.get("voice_noise", 2 if saved.get("voice_effects", True) else 0)
        settings = {"notifications": bool(saved.get("notifications", True)), "do_not_disturb": bool(saved.get("do_not_disturb", False)), "allow_group_invites": bool(saved.get("allow_group_invites", True)), "voice_input": saved.get("voice_input"), "voice_output": saved.get("voice_output"), "voice_input_name": str(saved.get("voice_input_name") or "")[:256], "voice_output_name": str(saved.get("voice_output_name") or "")[:256], "voice_mode": saved.get("voice_mode", "ptt"), "voice_effects": bool(saved.get("voice_effects", True)), "voice_echo": bool(saved.get("voice_echo", saved.get("voice_effects", True))), "voice_noise": max(0, min(3, int(noise))), "voice_gain": bool(saved.get("voice_gain", True)), "stream_source": saved.get("stream_source", "monitor") if saved.get("stream_source", "monitor") in ("monitor", "window") else "monitor", "stream_window": str(saved.get("stream_window", ""))[:256], "stream_monitor": max(1, int(saved.get("stream_monitor", 1))), "stream_resolution": max(0, min(len(STREAM_RESOLUTIONS) - 1, int(saved.get("stream_resolution", 2)))), "stream_fps": max(0, min(len(STREAM_FPS) - 1, int(saved.get("stream_fps", 2)))), "stream_bitrate": max(0, min(len(STREAM_BITRATES) - 1, int(saved.get("stream_bitrate", 3)))), "stream_profile": saved.get("stream_profile", "auto") if saved.get("stream_profile", "auto") in STREAM_PROFILES else "auto", "stream_codec": saved.get("stream_codec", "auto"), "stream_hardware": bool(saved.get("stream_hardware", True)), "stream_system_audio": bool(saved.get("stream_system_audio", False)), "stream_latency": saved.get("stream_latency", "low"), "voice_ptt_key": str(saved.get("voice_ptt_key", "f12"))[:16], "voice_volumes": {str(k)[:64]: max(0, min(200, int(v))) for k, v in dict(saved.get("voice_volumes") or {}).items()}, "_sync_updated": max(0, int(saved.get("_sync_updated", 0)))}
    except (AttributeError, TypeError, ValueError, OverflowError) as exc:
        raise ValueError("unexpected contents") from exc
    changed = saved.get("_sync_changed")
    if not settings["_sync_updated"] and isinstance(changed, list):
        changed = [key for key in settings if key in changed and not key.startswith("_")]
        if changed:
            settings["_sync_changed"] = changed
    base = saved.get("_sync_base")
    if settings["_sync_updated"] and isinstance(base, dict):
        name, updated, changed = base.get("name"), base.get("updated"), base.get("changed")
        if isinstance(name, str) and type(updated) is int and isinstance(changed, list):
            settings["_sync_base"] = {"name": name, "updated": updated, "changed": [
                key for key in settings if key in changed and not key.startswith("_")]}
    return settings


# Settings files this process could not open. What it has in memory started from
# defaults, so the real file must be kept if it can be opened again later.
UNOPENED_SETTINGS: set[Path] = set()
SETTINGS_WARNED: set[tuple] = set()


def warn_settings(mark: object, message: str) -> None:
    """Say it once per file and damage, not on every change."""
    if (SETTINGS_FILE, mark) not in SETTINGS_WARNED:
        SETTINGS_WARNED.add((SETTINGS_FILE, mark))
        say(f"\nWARNING: {message}")


def keep_damaged_settings(data: bytes) -> Optional[Path]:
    copy = copy_unreadable(SETTINGS_FILE, data)
    kept = f"\nA copy was saved to {copy}" if copy else ""
    warn_settings(aside_path(SETTINGS_FILE, data),
                  f"Wire cannot read your settings: the file is damaged.\nFile: {SETTINGS_FILE}{kept}\n"
                  "Your messages and contacts are not affected. Check your settings with /settings.")
    return copy


def load_settings() -> dict:
    try:
        data = SETTINGS_FILE.read_bytes()
    except FileNotFoundError:
        return parse_settings({})
    except OSError as exc:
        UNOPENED_SETTINGS.add(SETTINGS_FILE)
        warn_settings("closed", f"Wire cannot open your settings: {exc}.\nFile: {SETTINGS_FILE}\n"
                                "The file was left alone. Default settings are used for now.")
        return parse_settings({})
    try:
        settings = parse_settings(json.loads(data))
    except (ValueError, RecursionError):
        keep_damaged_settings(data)
        return parse_settings({})
    UNOPENED_SETTINGS.discard(SETTINGS_FILE)
    return settings


def write_settings(settings: dict) -> bool:
    """Save settings, but never over a file that could not be read and kept aside."""
    try:
        data = SETTINGS_FILE.read_bytes()
    except FileNotFoundError:
        data = None
    except OSError as exc:
        warn_settings("unsaved", f"settings are not being saved: {exc}.\nFile: {SETTINGS_FILE}")
        return False
    if data is not None:
        try:
            parse_settings(json.loads(data))
            kept = SETTINGS_FILE not in UNOPENED_SETTINGS or copy_unreadable(SETTINGS_FILE, data)
        except (ValueError, RecursionError):
            kept = keep_damaged_settings(data)
        if not kept:
            warn_settings("unsaved", "settings are not being saved: no copy of the old file could be made.\n"
                                     f"File: {SETTINGS_FILE}")
            return False
    replace_private_bytes(SETTINGS_FILE, json.dumps(settings).encode("utf-8"))
    UNOPENED_SETTINGS.discard(SETTINGS_FILE)
    return True


def next_sync_stamp(previous: int) -> int:
    """The time now, but always newer than `previous`, whose clock may run ahead."""
    return max(time.time_ns(), previous + 1)


# Held while settings or their sync marks change, from the change until it is
# saved: the directory reader may be merging the synced copy at the same time.
# Never held while sending, so a slow connection cannot hold up a change.
SETTINGS_LOCK = threading.RLock()
# Held while settings are sent, so an older copy cannot arrive after a newer one.
# Take it before SETTINGS_LOCK, never while holding that.
SETTINGS_SEND_LOCK = threading.Lock()
SYNC_SOON_SECONDS = 1.0


def save_settings(settings: dict, *changed: str) -> bool:
    """Save after the user changed the settings named in `changed`.

    "_sync_updated" is encrypted with the settings. It lets another device
    reject an older snapshot instead of rolling back newer local choices.
    It stays 0 until these settings have met the account's synced copy: before
    that most of them are only defaults, which must not look newer than that
    copy. Meanwhile "_sync_changed" lists what the user really chose here.

    After that "_sync_base" says which account's copy these settings last agreed
    with, its date, and what was changed here since. It stays on this device."""
    with SETTINGS_LOCK:
        if not settings.get("_sync_updated"):
            settings["_sync_changed"] = sorted({*settings.get("_sync_changed", ()), *changed})
            return write_settings(settings)
        base = settings.get("_sync_base") or sync_base("", 0)
        marks = {"_sync_updated": next_sync_stamp(settings["_sync_updated"]),
                 "_sync_base": {**base, "changed": sorted({*base["changed"], *changed})}}
        if not write_settings({**settings, **marks}):
            return False
        settings.update(marks)
        return True


def sync_base(name: str, updated: int, changed: tuple = ()) -> dict:
    return {"name": name, "updated": updated, "changed": list(changed)}


def merge_changed_settings(local: dict, remote: dict, names: list) -> bool:
    """Put the settings the user changed on this device into the synced copy.

    Returns whether that changed anything other devices should get."""
    changed = [key for key in names if key not in DEVICE_LOCAL_SETTINGS]
    for key in changed:
        if key == "voice_volumes" and isinstance(remote.get(key), dict):
            remote[key] = {**remote[key], **local[key]}  # one volume per person
        else:
            remote[key] = local[key]
    return bool(changed)


def report_background_failure(area: str, exc: BaseException) -> None:
    """Keep unexpected worker failures inspectable without exposing message data."""
    try:
        DATA.mkdir(parents=True, exist_ok=True)
        with DIAGNOSTIC_LOG.open("a", encoding="utf-8") as log:
            log.write(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {area}: {type(exc).__name__}: {exc}\n")
        protect_private_path(DIAGNOSTIC_LOG)
    except OSError:
        pass
    say(f"{area} stopped unexpectedly; details saved to {DIAGNOSTIC_LOG}")


def stream_capabilities() -> dict:
    """Probe actual codec availability; never infer support from GPU model names."""
    result = {"platform": platform.system(), "codecs": [], "webrtc": False, "hardware": "software"}
    try:
        from aiortc.rtcrtpsender import RTCRtpSender
        result["webrtc"] = True
        result["codecs"] = sorted({codec.mimeType.split("/")[-1] for codec in RTCRtpSender.getCapabilities("video").codecs if codec.mimeType.startswith("video/") and codec.mimeType not in ("video/rtx", "video/red")})
        result["hardware"] = probe_h264_hardware() or "software"
    except Exception:
        pass
    # A successful encoder probe belongs in the native media backend.  Do not advertise
    # NVENC/QSV/AMF simply because a matching adapter name is present.
    return result


def apply_stream_profile(settings: dict) -> None:
    profiles = {
        "low-resource": (1, 2, 1), "balanced": (2, 2, 2), "smooth": (4, 3, 4),
        "gaming": (4, 3, 5), "ultra": (5, 3, 5),
    }
    if settings.get("stream_profile") in profiles:
        settings["stream_resolution"], settings["stream_fps"], settings["stream_bitrate"] = profiles[settings["stream_profile"]]


def wire_version() -> str:
    """Return the packaged version so people can confirm both PCs match."""
    base = Path(sys.executable).parent if getattr(sys, "frozen", False) else Path(__file__).parent
    try:
        return (base / "VERSION.txt").read_text(encoding="utf-8").splitlines()[0]
    except (OSError, IndexError):
        # Running from a source checkout is common while developing Wire.
        # Prefer its declared version over stale editable-install metadata.
        try:
            project = (Path(__file__).parent / "pyproject.toml").read_text(encoding="utf-8")
            return "Wire v" + project.split('version = "', 1)[1].split('"', 1)[0]
        except (OSError, IndexError):
            pass
        try:
            return f"Wire v{package_version('wire-messenger')}"
        except PackageNotFoundError:
            return "Wire version unknown"


def version_parts(value: str) -> tuple[int, ...]:
    return tuple(int(piece) for piece in value.split(".") if piece.isdigit())


def verified_release_manifest() -> dict:
    """Fetch and authenticate the immutable commit selected for an update."""
    # raw.githubusercontent.com may retain the previous, still-valid manifest
    # briefly after a release. A unique query bypasses that CDN object; the
    # Ed25519 signature remains the authority, not the transport cache.
    manifest_url = f"{RELEASE_MANIFEST_URL}&wire={time.time_ns()}"
    import urllib.request
    request = urllib.request.Request(manifest_url, headers={"User-Agent": "Wire-Updater",
        "Accept": "application/vnd.github.raw+json", "Cache-Control": "no-cache"})
    with urllib.request.urlopen(request, timeout=10) as response:
        manifest = json.loads(response.read().decode("utf-8"))
    version = manifest.get("version")
    commit = manifest.get("commit")
    signature_text = manifest.get("signature")
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("release manifest has an invalid version")
    if not isinstance(commit, str) or not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("release manifest has an invalid commit")
    if not isinstance(signature_text, str):
        raise ValueError("release manifest has no signature")
    try:
        signature = base64.b64decode(signature_text, validate=True)
        public = base64.b64decode(RELEASE_SIGNING_PUBLIC_KEY, validate=True)
    except (ValueError, binascii.Error) as exc:
        raise ValueError("release manifest has invalid base64") from exc
    if len(signature) != 64 or len(public) != 32:
        raise ValueError("release manifest has an invalid signature")
    message = b"wire-update-v1\0" + commit.encode("ascii") + b"\0" + version.encode("ascii")
    try:
        ed25519.Ed25519PublicKey.from_public_bytes(public).verify(signature, message)
    except Exception as exc:
        raise ValueError("release manifest signature verification failed") from exc
    return {"version": version, "commit": commit}


def check_for_update(quiet: bool = False) -> None:
    """Check the authenticated public release without delaying the prompt."""
    try:
        latest = verified_release_manifest()["version"]
        current = wire_version().removeprefix("Wire v")
        if current == "Wire version unknown":
            if not quiet:
                say(f"latest Wire version: {latest}")
        elif version_parts(latest) > version_parts(current):
            say(f"update available: {current} -> {latest}. Re-run the Wire install command.")
        elif not quiet:
            say(f"Wire is up to date ({current})")
    except Exception as exc:
        if not quiet:
            say(f"update check unavailable: {exc}")


# Transport features this build understands, advertised in the hello.  They
# only choose *how* already-encrypted frames travel; stripping them (the hello
# signature does not cover them, so old peers still verify) only falls back to
# the reliable stream, it cannot weaken the encryption.
PEER_CAPS = ("voice-dc", "file-bin")
# A binary frame sets the top bit of the 4-byte length; old peers would
# reject it as oversized, so it is only sent when the peer advertises
# "file-bin".  Body: 12-byte nonce + AES-GCM(header_len:u16 | header JSON |
# raw chunk), associated data FILE_BIN_AD.  It replaces base64 chunk data
# inside JSON inside base64 (1.78x bytes on the wire).
BINARY_FRAME_FLAG = 0x80000000
FILE_BIN_AD = b"wire-v1-file-bin"


def parse_peer_caps(value: object) -> frozenset:
    if not isinstance(value, list):
        return frozenset()
    return frozenset(item for item in value[:32] if isinstance(item, str) and len(item) <= 32)


def send_frame(sock: socket.socket, payload: dict) -> None:
    raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    sock.sendall(struct.pack("!I", len(raw)) + raw)


def close_incoming_handle(state: dict) -> None:
    """Close a download's cached append handle (no-op if none is open)."""
    handle = state.pop("handle", None)
    if handle is not None:
        handle.close()


def recv_exact(sock: socket.socket, size: int) -> bytes:
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise ConnectionError("peer disconnected")
        data.extend(chunk)
    return bytes(data)


def send_binary_frame(sock: socket.socket, body: bytes) -> None:
    sock.sendall(struct.pack("!I", BINARY_FRAME_FLAG | len(body)) + body)


def recv_frame(sock: socket.socket) -> dict:
    size = struct.unpack("!I", recv_exact(sock, 4))[0]
    if size & BINARY_FRAME_FLAG:
        size &= ~BINARY_FRAME_FLAG
        if not 12 + 16 < size <= 4_000_000:
            raise ValueError("invalid packet size")
        body = recv_exact(sock, size)
        return {"type": "file_bin", "nonce": b64(body[:12]), "blob": body[12:]}
    # Screen-share frames are direct, encrypted peer-to-peer JPEGs. 1080p
    # needs more than the small directory/control-packet size.
    if size > 4_000_000:
        raise ValueError("invalid packet size")
    return json.loads(recv_exact(sock, size).decode("utf-8"))


def say(text: str) -> None:
    """Print background output without damaging the active prompt buffer."""
    # `patch_stdout` wraps stdout while PromptSession is reading. It is the
    # supported prompt_toolkit mechanism for worker-thread output: it erases
    # and redraws the current input automatically, without waiting for Enter.
    if SAFE_PROMPT_ACTIVE:
        with PRINT_LOCK:
            print(text, flush=True)
        schedule_prompt_refresh()
        return
    with PRINT_LOCK:
        print(text, flush=True)


def flush_pending_output() -> None:
    with PRINT_LOCK:
        pending = PENDING_OUTPUT[:]
        PENDING_OUTPUT.clear()
    for text in pending:
        print(text, flush=True)


def redraw_prompt() -> None:
    # prompt_toolkit restores the exact unfinished input line itself.
    if SAFE_PROMPT_ACTIVE:
        return
    with PRINT_LOCK:
        print(f"{ACTIVE_PROMPT} > ", end="", flush=True)


def refresh_prompt_display() -> None:
    """Force a complete prompt redraw from its owning event-loop thread."""
    application = PROMPT_APPLICATION
    loop = getattr(application, "loop", None) if application else None
    if not application or not application.is_running or not loop:
        return

    def repaint() -> None:
        # invalidate() alone can emit nothing when prompt_toolkit believes its
        # cached screen is unchanged, even though background output moved the
        # real Windows console cursor. Reset the renderer cache first so the
        # prompt and current input buffer are physically written again.
        application.renderer.reset(_scroll=True, leave_alternate_screen=False)
        application._redraw()

    try:
        loop.call_soon_threadsafe(repaint)
    except RuntimeError:
        # Wire can be shutting down while a typing-expiry timer fires.
        pass


def schedule_prompt_refresh(delay: float = 0.3) -> None:
    """Repaint once background output has finished flushing.

    prompt_toolkit moves worker-thread output above the current input line, but
    its Windows stdout proxy flushes on a separate thread. A burst such as
    room-open plus chat history can finish after the proxy's first repaint and
    leave the live prompt visually blank until Enter is pressed. Debounce one
    final invalidate after the proxy's 0.2 second flush window so the prompt
    and any unfinished input are always visible.
    """
    if not SAFE_PROMPT_ACTIVE:
        return
    global PROMPT_REFRESH_TIMER

    def refresh() -> None:
        global PROMPT_REFRESH_TIMER
        with PROMPT_REFRESH_LOCK:
            PROMPT_REFRESH_TIMER = None
        refresh_prompt_display()

    with PROMPT_REFRESH_LOCK:
        if PROMPT_REFRESH_TIMER is not None:
            PROMPT_REFRESH_TIMER.cancel()
        PROMPT_REFRESH_TIMER = threading.Timer(delay, refresh)
        PROMPT_REFRESH_TIMER.daemon = True
        PROMPT_REFRESH_TIMER.start()


def restart_blank_prompt_after_background_output(delay: float = 0.5) -> None:
    """Finish an empty hidden prompt after a background operation.

    This is the safe equivalent of pressing Enter once: it never submits or
    clears text the user has started typing. Ending the empty prompt makes the
    main loop create a new prompt below the completed history block.
    """
    def request_restart() -> None:
        application = PROMPT_APPLICATION
        loop = getattr(application, "loop", None) if application else None
        if not application or not application.is_running or not loop:
            return

        def restart_or_repaint() -> None:
            buffer = application.current_buffer
            if not buffer.text:
                # Safely complete only an empty read. The main loop immediately
                # opens a fresh prompt below the background output, exactly as
                # if Enter had been pressed, without ever submitting user text.
                application.exit(result="")
            else:
                application.renderer.reset(_scroll=True, leave_alternate_screen=False)
                application._redraw()

        try:
            loop.call_soon_threadsafe(restart_or_repaint)
        except RuntimeError:
            pass

    # The stdout bridge writes history asynchronously. Restarting immediately
    # would let that pending history erase the freshly created prompt again.
    timer = threading.Timer(delay, request_restart)
    timer.daemon = True
    timer.start()


def read_menu_key() -> str:
    """Read one settings-menu key on Windows or a POSIX terminal."""
    if msvcrt is not None:
        key = msvcrt.getwch()
        if key in ("\x00", "\xe0"):
            return {"H": "up", "P": "down", "K": "left", "M": "right"}.get(msvcrt.getwch(), "")
        return {"\r": "enter", "\x1b": "escape"}.get(key, key)
    if not sys.stdin.isatty():
        return "escape"
    # Linux/macOS send ANSI sequences such as ESC [ A for the arrow keys.
    # Switch only this small menu to raw mode, restoring the terminal before
    # each redraw so an exception cannot leave the shell unusable.
    import select
    import termios
    import tty
    descriptor = sys.stdin.fileno()
    original = termios.tcgetattr(descriptor)
    try:
        tty.setraw(descriptor)
        key = sys.stdin.read(1)
        if key == "\x1b" and select.select([sys.stdin], [], [], 0.05)[0]:
            if sys.stdin.read(1) == "[":
                return {"A": "up", "B": "down", "C": "right", "D": "left"}.get(sys.stdin.read(1), "")
        return {"\r": "enter", "\n": "enter", "\x1b": "escape"}.get(key, key)
    finally:
        termios.tcsetattr(descriptor, termios.TCSADRAIN, original)


def screen_viewer_backend() -> Optional[str]:
    """Name the window toolkit the share viewer will use, or None if there is none.

    SDL (pygame-ce) renders on Windows, X11 and Wayland; Tk is the fallback.
    Without either the viewer used to exit silently, which closed every
    accepted share at once while audio kept playing.
    """
    import importlib.util
    if importlib.util.find_spec("pygame") is not None:
        return "pygame"
    return "tk" if _HAS_TK and _tk_modules()[0] is not None else None


def screen_viewer_process(frames: object, title: str, stop: object) -> None:
    """Render in an isolated process so the terminal remains responsive."""
    if screen_viewer_backend() == "pygame":
        try:
            os.environ["PYGAME_HIDE_SUPPORT_PROMPT"] = "1"
            import pygame
            from pygame._sdl2.video import Renderer, Texture, Window, get_drivers
            pygame.init()
            window = Window(title, size=(960, 540), resizable=True, allow_high_dpi=True)
            drivers = list(get_drivers())
            direct3d11 = next((index for index, driver in enumerate(drivers) if driver.name == "direct3d11"), -1)
            try:
                renderer = Renderer(window, index=direct3d11, accelerated=1, vsync=True)
            except pygame.error:
                renderer = Renderer(window, accelerated=-1, vsync=True)
            renderer.draw_color = (0, 0, 0, 255)
            texture = None
            fullscreen = False
            while not stop.is_set():
                for event in pygame.event.get():
                    if event.type == pygame.QUIT:
                        stop.set()
                    elif event.type == pygame.KEYDOWN and (event.key == pygame.K_F11 or
                            event.key == pygame.K_RETURN and event.mod & pygame.KMOD_ALT):
                        fullscreen = not fullscreen
                        window.set_fullscreen(desktop=True) if fullscreen else window.set_windowed()
                newest = None
                try:
                    while True:
                        newest = frames.get_nowait()
                except queue.Empty:
                    pass
                if newest is not None:
                    height, width = newest.shape[:2]
                    surface = pygame.image.frombuffer(newest, (width, height), "RGB")
                    if texture is None or texture.width != width or texture.height != height:
                        texture = Texture(renderer, (width, height), streaming=True, scale_quality=1)
                    texture.update(surface)
                    window_width, window_height = window.size
                    scale = min(window_width / width, window_height / height)
                    shown_width, shown_height = round(width * scale), round(height * scale)
                    destination = pygame.Rect((window_width - shown_width) // 2,
                                              (window_height - shown_height) // 2,
                                              shown_width, shown_height)
                    renderer.clear()
                    texture.draw(dstrect=destination)
                    renderer.present()
                else:
                    pygame.time.wait(5)
            window.destroy()
            pygame.quit()
            return
        except (ImportError, OSError, RuntimeError):
            # Older Windows/RDP environments may not expose a hardware SDL
            # renderer. The Tk path keeps those systems functional.
            pass
    # Tk owns its interpreter in this process; never create it on a worker thread.
    tk, ImageTk = _tk_modules()
    Image = _pil_image()
    if tk is None or ImageTk is None:
        print("wire: no screen-share viewer: install pygame-ce or Tk", file=sys.stderr)
        return
    root = tk.Tk(); root.title(title)
    label = tk.Label(root, text="Connecting encrypted WebRTC video...", bg="black", fg="white"); label.pack()
    closed = False
    def close() -> None:
        nonlocal closed
        closed = True; root.destroy()
    def draw() -> None:
        if closed: return
        if stop.is_set():
            close()
            return
        newest = None
        try:
            while True: newest = frames.get_nowait()
        except queue.Empty: pass
        if newest is not None:
            shown = ImageTk.PhotoImage(Image.fromarray(newest))
            label.configure(image=shown, text=""); label.image = shown
        root.after(15, draw)
    root.protocol("WM_DELETE_WINDOW", close); root.after(15, draw); root.mainloop()


_DEFAULT_SCREEN_VIEWER = screen_viewer_process


def wire_console_is_foreground() -> bool:
    """True only when the Windows console hosting Wire is the active window."""
    if os.name != "nt":
        return False
    try:
        console = ctypes.windll.kernel32.GetConsoleWindow()
        return bool(console and ctypes.windll.user32.GetForegroundWindow() == console)
    except Exception:
        # If Windows Terminal does not expose a legacy console HWND, prefer a
        # notification over accidentally hiding every notification.
        return False


def toast(text: str) -> None:
    """Show a Windows notification without needing a packaged-app AUMID.

    WinRT toast notifications are silently discarded for many unpackaged console
    apps because Windows has no Start-menu registration for their app identity.
    A short-lived tray icon is reliable for a `wire` command installed by pipx.
    """
    if os.name != "nt" or wire_console_is_foreground():
        return
    encoded = base64.b64encode(text.encode("utf-8")).decode("ascii")
    script = (
        "Add-Type -AssemblyName System.Windows.Forms;Add-Type -AssemblyName System.Drawing;"
        "$t=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('" + encoded + "'));"
        "$n=New-Object System.Windows.Forms.NotifyIcon;$n.Icon=[System.Drawing.SystemIcons]::Information;"
        "$n.Visible=$true;$n.BalloonTipTitle='Wire';$n.BalloonTipText=$t;"
        "$n.ShowBalloonTip(5000);[System.Windows.Forms.Application]::DoEvents();Start-Sleep -Milliseconds 5200;$n.Dispose()"
    )
    try:
        subprocess.Popen(["powershell.exe", "-NoProfile", "-STA", "-WindowStyle", "Hidden", "-Command", script],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    except Exception:
        pass


def start_update_after_exit() -> None:
    """Install the immutable Git commit authorized by the signed manifest."""
    if os.name != "nt":
        raise ValueError("automatic updating is currently available on Windows only")
    release = verified_release_manifest()
    current = wire_version().removeprefix("Wire v")
    if current != "Wire version unknown" and version_parts(release["version"]) <= version_parts(current):
        raise ValueError(f"Wire is already up to date ({current})")
    commit = release["commit"]
    source = f"https://github.com/dork40/wire/archive/{commit}.zip"
    script = (
        f"$wirePid = {os.getpid()}; "
        "Wait-Process -Id $wirePid -ErrorAction SilentlyContinue; "
        "$servers = @(Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like '*pipx\\pipx\\venvs\\wire-messenger*' -and $_.CommandLine -match 'wire-server\\.py|wire-server\\.exe' }); "
        "if ($servers) { $servers | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue } }; "
        f"py -m pipx install --force '{source}'; "
        "Write-Host ''; Read-Host 'Update complete. Press Enter to close this window'"
    )
    flags = getattr(subprocess, "CREATE_NEW_CONSOLE", 0)
    subprocess.Popen(["powershell.exe", "-NoProfile", "-Command", script],
                     creationflags=flags)


def enable_terminal_color() -> None:
    """Ask classic CMD to interpret 24-bit ANSI color escapes when it supports them."""
    if os.name != "nt":
        return
    try:
        handle = ctypes.windll.kernel32.GetStdHandle(-11)  # STD_OUTPUT_HANDLE
        mode = ctypes.c_uint()
        if ctypes.windll.kernel32.GetConsoleMode(handle, ctypes.byref(mode)):
            ctypes.windll.kernel32.SetConsoleMode(handle, mode.value | 0x0004)
    except Exception:
        pass


def local_directory_listening() -> bool:
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    probe.settimeout(0.2)
    try:
        probe.connect(("127.0.0.1", DEFAULT_DIRECTORY_PORT))
        return True
    except OSError:
        return False
    finally:
        probe.close()


class LocalDirectory:
    """The bundled server that every wire on this machine shares.

    The wire that started it holds a lock on a file for as long as it runs. The
    others can tell from that lock that the server will stop with that wire, also
    when it is killed, and then one of them starts it again. A server the user runs has no such lock and
    is never replaced."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.server: Optional[subprocess.Popen] = None
        self.held = None  # the open lock file while this wire is the one running the server
        self.shared = False  # the server we use was started by a wire
        self.stopped = False

    def take(self) -> bool:
        """Become the wire that runs the server; False while another one is."""
        if self.held:
            return True
        try:
            DATA.mkdir(parents=True, exist_ok=True)
            handle = open(DATA / "local-server.lock", "a+b")
        except OSError:
            return False
        try:
            if fcntl is not None:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            elif msvcrt is not None:
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        except (BlockingIOError, PermissionError):  # Linux and Windows for "someone has it"
            handle.close()
            return False
        except OSError:
            pass  # no locks on this file system; run the server without telling the others
        self.held = handle
        return True

    def release(self) -> None:
        if self.held:
            try:
                if fcntl is not None:
                    fcntl.flock(self.held, fcntl.LOCK_UN)
                elif msvcrt is not None:
                    self.held.seek(0)
                    msvcrt.locking(self.held.fileno(), msvcrt.LK_UNLCK, 1)
            except OSError:
                pass  # closing the file lets go of it as well
            self.held.close()
            self.held = None

    def ensure(self, starting: bool = False) -> None:
        """Start the server when wire starts, or when the wire that ran it has gone."""
        with self.lock:
            if self.stopped:
                return
            if self.server and self.server.poll() is not None:
                self.server = None  # it crashed, or could not get the port
                self.release()
            if local_directory_listening():
                if self.server is None:
                    self.shared = not self.take()
                    self.release()
                return
            if not (starting or self.shared):
                return
            if not self.take():
                self.shared = True  # another wire is starting it, or on its way out
                return
            self.server = ensure_local_directory()
            self.shared = self.server is not None
            if not self.shared:
                self.release()
                return
            if not starting:
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline and self.server.poll() is None and not local_directory_listening():
                    time.sleep(0.1)

    def stop(self) -> None:
        with self.lock:
            self.stopped = True
            if self.server:
                self.server.terminate()
                try:
                    self.server.wait(5)  # the port is free before another wire may take over
                except subprocess.TimeoutExpired:
                    self.server.kill()
                if self.server.stdin:
                    self.server.stdin.close()
                self.server = None
            self.release()

    def forked(self) -> None:
        """In a forked child, close its copies of what tells the others this wire runs."""
        held, server = self.held, self.server
        self.held = self.server = None
        for handle in (held, server and server.stdin):
            if handle:
                try:
                    handle.close()
                except OSError:
                    pass


LOCAL_DIRECTORY = LocalDirectory()
if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=lambda: LOCAL_DIRECTORY.forked())

# Runs wire-server.py until its stdin closes. Wire holds the other end and never
# writes to it, so the system closes it however wire ends, even when it is killed.
# The server is loaded before the reading starts: on Windows, loading a library
# can hang while another thread waits on stdin.
SERVE_WHILE_WIRE_RUNS = """
import importlib.util, os, sys, threading
del sys.argv[0]
spec = importlib.util.spec_from_file_location("wire_server", sys.argv[0])
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)
def wait_for_wire():
    try:
        while os.read(0, 1):
            pass
    finally:
        os._exit(0)
threading.Thread(target=wait_for_wire, daemon=True).start()
server.main()
"""


def ensure_local_directory() -> Optional[subprocess.Popen]:
    """Start the bundled directory only when one is not already listening.

    Returns the process we started, so main() can stop it again. It listens on
    this machine only, unless WIRE_HOST asks for more."""
    if local_directory_listening():
        return None
    try:
        server_command = (
            [str(Path(sys.executable).with_name("wire-server.exe"))]
            if getattr(sys, "frozen", False)
            else [sys.executable, "-P", "-c", SERVE_WHILE_WIRE_RUNS, str(Path(__file__).with_name("wire-server.py"))]
        )
        server = subprocess.Popen(
            server_command,
            stdin=subprocess.PIPE,
            bufsize=0,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            env={"WIRE_HOST": "127.0.0.1", **os.environ, "WIRE_PORT": str(DEFAULT_DIRECTORY_PORT)},
        )
        time.sleep(0.2)
        return server
    except OSError:
        return None


def local_directory_requested() -> bool:
    """Keep the optional local directory from locking the installed updater."""
    if os.environ.get("WIRE_LOCAL_DIRECTORY") == "1":
        return True
    try:
        configured = load_directory_config()
        # Any other port is a server the user runs; ours would not even be used.
        return (configured["host"].lower() in LOCAL_HOSTS
                and configured["port"] == DEFAULT_DIRECTORY_PORT)
    except (OSError, ValueError, KeyError, json.JSONDecodeError):
        return False


def fingerprint(public_key: bytes) -> str:
    digest = hashlib.sha256(public_key).hexdigest().upper()
    return " ".join(digest[i:i + 4] for i in range(0, len(digest), 4))


def login_proof_bytes(name: str, nonce: bytes) -> bytes:
    return b"wire-login-v1\0" + name.lower().encode("utf-8") + b"\0" + nonce


def directory_proof_bytes(name: str, public: bytes, sign_public: bytes, nonce: bytes) -> bytes:
    return b"wire-directory-v1\0" + name.lower().encode("utf-8") + b"\0" + public + sign_public + nonce


def directory_identity_bytes(name: str, public: bytes, sign_public: bytes) -> bytes:
    return b"wire-directory-identity-v1\0" + name.lower().encode("utf-8") + b"\0" + public + sign_public



def peer_hello_v3_bytes(name: str, public: bytes, sign_public: bytes, ephemeral: bytes,
                        nonce: bytes, timestamp: int) -> bytes:
    """v3 also signs a fresh X25519 key used only for this one connection."""
    return (b"wire-peer-hello-v3\0" + name.lower().encode("utf-8") + b"\0" + public
            + sign_public + ephemeral + nonce + struct.pack("!q", timestamp))


def session_key(static_shared: bytes, ephemeral_shared: Optional[bytes], nonces: list[bytes],
                ephemerals: list[bytes]) -> bytes:
    """Derive one connection's AEAD key.

    v1 (old peers): HKDF of the long-term X25519 secret only, the same key for
    every session. v3: HKDF of long-term + per-connection ephemeral secrets,
    salted with both handshake nonces. Deleting the ephemeral keys when the
    connection ends gives forward secrecy, and packets captured in one session
    fail authentication in every other one (no cross-session replay)."""
    if ephemeral_shared is None:
        return HKDF(algorithm=hashes.SHA256(), length=32, salt=None, info=b"wire-v1").derive(static_shared)
    salt = hashlib.sha256(b"".join(sorted(nonces)) + b"".join(sorted(ephemerals))).digest()
    return HKDF(algorithm=hashes.SHA256(), length=32, salt=salt,
                info=b"wire-v3-session").derive(static_shared + ephemeral_shared)


def safety_number(public_a: bytes, sign_a: bytes, public_b: bytes, sign_b: bytes) -> str:
    """One number both friends see the same, to compare in person or on a call."""
    sides = sorted([public_a + sign_a, public_b + sign_b])
    digest = hashlib.sha256(b"wire-safety-number-v1\0" + sides[0] + sides[1]).digest()
    numbers = [int.from_bytes(digest[i:i + 5], "big") % 100000 for i in range(0, 30, 5)]
    return " ".join(f"{n:05d}" for n in numbers)


@dataclass
class Peer:
    name: str
    sock: Optional[socket.socket]
    key: bytes
    public_key: bytes
    # Voice capture, acknowledgements, file workers, and the command loop can
    # all send at once.  A direct socket is a byte stream, so protect its
    # length-prefixed packets from being interleaved by those threads.
    send_lock: threading.Lock = field(default_factory=threading.Lock, repr=False)
    seen_nonces: set[str] = field(default_factory=set, repr=False)
    nonce_order: deque = field(default_factory=deque, repr=False)
    # Relay and p2p paths can deliver on different threads; the check-then-add
    # below must be atomic or a duplicated packet could pass twice.
    nonce_lock: threading.Lock = field(default_factory=threading.Lock, repr=False)
    sign_public: bytes = b""
    forward_secret: bool = False  # True when the session key used per-connection ephemeral keys
    gone: bool = False  # the connection ended, so no call may start on it
    caps: frozenset = frozenset()  # transport features from the peer's hello (see PEER_CAPS)
    _aead_cache: tuple = field(default=(b"", None), repr=False)

    @property
    def aead(self) -> AESGCM:
        """AESGCM for the current session key, rebuilt only if the key changes."""
        key, cipher = self._aead_cache
        if cipher is None or key != self.key:
            cipher = AESGCM(self.key)
            self._aead_cache = (self.key, cipher)
        return cipher

    def accept_nonce(self, packet: dict) -> bool:
        encoded = packet.get("nonce")
        if not isinstance(encoded, str):
            return False
        try:
            raw = unb64(encoded)
        except Exception:
            return False
        # Python 3.11's b64decode(validate=True) still accepts trailing "="
        # padding, so "nonce=" would slip past a string-keyed replay window.
        # Only the canonical encoding of exactly 12 bytes is accepted.
        if len(raw) != 12 or b64(raw) != encoded:
            return False
        with self.nonce_lock:
            if encoded in self.seen_nonces:
                return False
            self.seen_nonces.add(encoded)
            self.nonce_order.append(encoded)
            if len(self.nonce_order) > 4096:
                self.seen_nonces.discard(self.nonce_order.popleft())
        return True

    def _send_packet(self, packet: dict) -> None:
        if self.sock:
            with self.send_lock:
                send_frame(self.sock, packet)
        else:
            raise ConnectionError("room is no longer connected")

    def send(self, text: str, message_id: str, reply_to: str | None = None) -> None:
        if len(text) > MAX_MESSAGE_CHARS:
            raise ValueError(f"message is too long ({MAX_MESSAGE_CHARS} character maximum)")
        nonce = os.urandom(12)
        data = self.aead.encrypt(nonce, text.encode("utf-8"), b"wire-v1-message")
        packet = {"type": "msg", "id": message_id, "reply_to": reply_to, "nonce": b64(nonce), "data": b64(data)}
        self._send_packet(packet)

    def send_image_frame(self, frame: dict) -> None:
        nonce = os.urandom(12)
        raw = json.dumps(frame, separators=(",", ":")).encode("utf-8")
        data = self.aead.encrypt(nonce, raw, b"wire-v1-image")
        packet = {"type": "image", "nonce": b64(nonce), "data": b64(data)}
        self._send_packet(packet)

    def send_voice_frame(self, frame: dict) -> None:
        nonce = os.urandom(12)
        data = self.aead.encrypt(nonce, json.dumps(frame, separators=(",", ":")).encode("utf-8"), b"wire-v1-voice")
        packet = {"type": "voice", "nonce": b64(nonce), "data": b64(data)}
        self._send_packet(packet)

    def send_control(self, frame: dict) -> None:
        """Small encrypted control message; works through every deployed relay."""
        nonce = os.urandom(12)
        data = self.aead.encrypt(nonce, json.dumps(frame, separators=(",", ":")).encode("utf-8"), b"wire-v1-control")
        packet = {"type": "control", "nonce": b64(nonce), "data": b64(data)}
        self._send_packet(packet)

    def send_audio(self, audio: bytes) -> None:
        nonce = os.urandom(12)
        data = self.aead.encrypt(nonce, audio, b"wire-v1-audio")
        packet = {"type": "audio", "nonce": b64(nonce), "data": b64(data)}
        sock = self.sock
        if "voice-dc" in self.caps and getattr(sock, "voice_open", False):
            if sock.send_datagram(json.dumps(packet, separators=(",", ":")).encode("utf-8")):
                return
        self._send_packet(packet)

    @property
    def binary_files(self) -> bool:
        # Peer-to-peer data channels only: the directory relay parses JSON.
        return "file-bin" in self.caps and hasattr(self.sock, "open_voice")

    def send_file_chunk(self, file_id: str, offset: int, chunk: bytes) -> None:
        digest = hashlib.sha256(chunk).hexdigest()
        if not self.binary_files:
            self.send_file_frame({"kind": "chunk", "id": file_id, "offset": offset, "sha256": digest, "data": b64(chunk)})
            return
        header = json.dumps({"kind": "chunk", "id": file_id, "offset": offset, "sha256": digest},
                            separators=(",", ":")).encode("utf-8")
        nonce = os.urandom(12)
        sealed = self.aead.encrypt(nonce, struct.pack("!H", len(header)) + header + chunk, FILE_BIN_AD)
        if self.sock:
            with self.send_lock:
                send_binary_frame(self.sock, nonce + sealed)
        else:
            raise ConnectionError("room is no longer connected")

    def send_file_frame(self, frame: dict) -> None:
        """Send one encrypted attachment frame through the existing relay."""
        nonce = os.urandom(12)
        raw = json.dumps(frame, separators=(",", ":")).encode("utf-8")
        data = self.aead.encrypt(nonce, raw, b"wire-v1-file-relay")
        packet = {"type": "file_relay", "nonce": b64(nonce), "data": b64(data)}
        self._send_packet(packet)


def ptt_key_label(name: object) -> str:
    """Human label for the configured push-to-talk key (default F12)."""
    text = str(name or "f12").strip()
    return text.upper() if len(text) <= 3 else text


UNKNOWN_KEY = "unknown key; use e.g. f12, f8, space, ctrl_r, alt_r, caps_lock or a letter"


def ptt_key_names() -> list[str]:
    """The key names pynput has on this system, for when it cannot be loaded."""
    names = ("alt alt_l alt_r alt_gr backspace caps_lock cmd cmd_l cmd_r ctrl ctrl_l ctrl_r delete down end enter esc "
             "home left page_down page_up right shift shift_l shift_r space tab up media_play_pause media_volume_mute "
             "media_volume_down media_volume_up media_previous media_next").split()
    names += [f"f{number}" for number in range(1, 25 if sys.platform == "win32" else 21)]
    if sys.platform == "darwin":
        return [*names, "media_eject"]
    names += ["insert", "menu", "num_lock", "pause", "print_screen", "scroll_lock"]
    return [*names, "media_stop"] if sys.platform == "win32" else names


def check_ptt_key(name: str) -> str:
    """The key name as it is saved. Refuses an unknown one, also where the keyboard cannot be read."""
    name = name.lower()
    if len(name) != 1 and name not in ptt_key_names():
        raise ValueError(UNKNOWN_KEY)
    parse_ptt_key(name)
    return name


def parse_ptt_key(name: str):
    """Map '/voice ptt <key>' names (f1-f24, a letter, space, ctrl_r ...) to pynput keys."""
    name = (name or "f12").strip().lower()
    if _keyboard() is None:
        return None
    if len(name) == 1:
        return _keyboard().KeyCode.from_char(name)
    key = getattr(_keyboard().Key, name, None)
    if key is None:
        raise ValueError(UNKNOWN_KEY)
    return key


def usable_ptt_key(name: object) -> str:
    """The saved push-to-talk key, or f12 if it does not exist here (it may be synced from another device)."""
    name = str(name or "f12").strip().lower() or "f12"
    try:
        parse_ptt_key(name)
        return name
    except ValueError:
        return "f12"


def missing_ptt_key(name: object) -> str:
    """'F21 does not work here' when usable_ptt_key had to fall back, else nothing."""
    text = str(name or "f12").strip().lower() or "f12"
    return "" if usable_ptt_key(name) == text else f"{safe_terminal_text(ptt_key_label(text))} does not work here"


def ptt_hint(name: object) -> str:
    if _keyboard() is None:
        return "no push-to-talk here, so your microphone stays off"
    missing = missing_ptt_key(name)
    return f"hold {ptt_key_label(usable_ptt_key(name))} to talk" + (f" ({missing})" if missing else "")


def ptt_reads_x() -> bool:
    """Whether pynput gets its keys from an X server (Linux, also XWayland)."""
    return getattr(getattr(_keyboard(), "Listener", None), "__module__", "") == "pynput.keyboard._xorg"


def ptt_note() -> str:
    """What to know about push-to-talk on this desktop, if anything."""
    if _keyboard() is None:
        why = ("it needs X11, or XWayland on Wayland" if sys.platform.startswith("linux") and not os.environ.get("DISPLAY")
               else "Wire cannot read the keyboard")
        return f"push-to-talk does not work here: {why}. /voice ptt off sends whenever you speak instead"
    if not (os.environ.get("WAYLAND_DISPLAY") and ptt_reads_x()):
        return ""
    return ("on Wayland, Wire only sees this key while an X11 (XWayland) window has the focus. In other windows, "
            "often this terminal too, it does nothing. /voice ptt off sends whenever you speak instead")


def ptt_listener(press: Callable, release: Callable):
    """A pynput listener that also tells which physical key an event is about.

    pynput names a key by what it types, so with Shift down 'a' is let go as 'A'
    and '1' as '!'.  press and release get that name, the key's number (the same
    with or without Shift) and what the key types without Shift.
    """
    keyboard = _keyboard()

    class Listener(keyboard.Listener):
        number = plain = None

        def _event_to_key(self, *event):  # pynput calls this right before press or release
            last = event[-1]  # an X event, or the key code on Windows
            self.number = getattr(last, "detail", last if isinstance(last, int) else None)
            self.plain = None
            if hasattr(last, "detail"):  # 0x10 is Num Lock, which the keypad needs
                bare = types.SimpleNamespace(detail=last.detail, state=last.state & 0x10)
                self.plain = super()._event_to_key(event[0], bare)
            return super()._event_to_key(*event)

        def tell(self, callback: Callable, key) -> None:
            number, plain = self.number, self.plain
            self.number = self.plain = None
            if number is None:
                number = getattr(key, "vk", None)
            if plain is None and isinstance(key, keyboard.KeyCode):
                plain = self.canonical(key)
            callback(key, number, plain)

    listener = Listener(on_press=lambda key: listener.tell(press, key), on_release=lambda key: listener.tell(release, key))
    return listener


def voice_processor_factory(settings: dict) -> Callable[[], object]:
    def make() -> object:
        # Imported on first call: keeps the native module out of idle clients and
        # lets headless/test runs import wire without pywebrtc-audio installed.
        from pywebrtc_audio import AudioProcessor
        noise_level = int(settings.get("voice_noise", 2))
        return AudioProcessor(sample_rate=48000, num_channels=1,
                              echo_cancellation=bool(settings.get("voice_echo", True)),
                              noise_suppression=noise_level > 0,
                              high_pass_filter=True,
                              auto_gain_control=bool(settings.get("voice_gain", True)),
                              ns_level=noise_level, stream_delay_ms=40)
    return make


class VoiceHub:
    """Shared microphone/speaker for every live call (mesh group voice)."""
    def __init__(self, settings: dict, on_speaking: Callable[[], None]) -> None:
        if _sd() is None:
            raise ValueError("voice support is not installed; restart Wire after updating")
        try:
            import pywebrtc_audio  # noqa: F401  (checked here so a missing APM gives a clear message)
        except ImportError:
            raise ValueError("voice processing (pywebrtc-audio) is not installed; "
                             "run: pip install pywebrtc-audio, then restart Wire") from None
        self.settings = settings
        self.processing = self.wanted_processing()
        self.engine = wire_voice.VoiceEngine(settings, voice_processor_factory(settings), sd=_sd(), notify=say, on_speaking=on_speaking)
        self.apply_lock = threading.Lock()
        self.ptt_name = settings.get("voice_ptt_key", "f12")
        self.ptt_key = parse_ptt_key(usable_ptt_key(self.ptt_name))
        self.ptt_held: Optional[int] = None  # number of the physical key that turned the microphone on
        self.ptt_presses = 0
        self.ptt_lost = False
        self.ptt_lock = threading.Lock()
        self.listener = None
        try:
            if _keyboard() is not None:
                self.listener = ptt_listener(self.press, self.release)
                self.listener.daemon = True
                self.listener.start()
        except Exception:
            self.engine.close()  # do not leave the microphone open
            raise
        self.ticker_stop = threading.Event()
        threading.Thread(target=self.tick, daemon=True).start()
        if ptt_reads_x():
            threading.Thread(target=self.watch_ptt, name="wire-ptt-watch", daemon=True).start()
        self.calls: dict[str, "VoiceCall"] = {}

    def wanted_processing(self) -> tuple:
        return tuple(self.settings.get(name) for name in ("voice_noise", "voice_echo", "voice_gain"))

    def apply_settings(self) -> None:
        """Take over voice settings changed here or on another device during the call."""
        with self.apply_lock:
            name = self.settings.get("voice_ptt_key", "f12")
            if name != self.ptt_name:
                self.ptt_name = name
                key = parse_ptt_key(usable_ptt_key(name))
                if key != self.ptt_key:
                    self.ptt_key = key
                    self.ptt_held = None
                    self.engine.talking.clear()  # letting go of the old key no longer counts
                if missing_ptt_key(name):
                    say(f"push-to-talk: {ptt_hint(name)}")
            self.engine.apply_volumes()
            wanted = self.wanted_processing()
            if wanted != self.processing:
                self.processing = wanted
                self.engine.apply_settings()

    def press(self, key, number: Optional[int] = None, plain=None) -> None:
        with self.ptt_lock:
            if self.ptt_key in (key, plain) and not self.ptt_lost:
                self.ptt_held = number
                self.ptt_presses += 1
                self.engine.talking.set()

    def release(self, key, number: Optional[int] = None, plain=None) -> None:
        # The same physical key counts whatever it is called by now.
        with self.ptt_lock:
            if self.ptt_key in (key, plain) or (number is not None and number == self.ptt_held):
                self.ptt_held = None
                self.engine.talking.clear()

    def watch_ptt(self) -> None:
        """Ask the X server whether the push-to-talk key is still down.

        The server holds back key events for pynput until it has something to
        send to any program, so letting go can go unnoticed when the window with
        the focus does not care about it. Asking also makes the server send
        them. If the server is gone, nobody will ever tell us about the key.
        """
        from Xlib.display import Display
        display = None
        try:
            display = Display()
            while not self.ticker_stop.wait(0.05):
                if self.settings.get("voice_mode") == "open":
                    continue
                presses, held = self.ptt_presses, self.ptt_held
                keys = display.query_keymap()
                if held is None or keys[held >> 3] & 1 << (held & 7):
                    continue
                with self.ptt_lock:
                    if presses == self.ptt_presses and held == self.ptt_held:
                        self.ptt_held = None
                        self.engine.talking.clear()
        except Exception:
            with self.ptt_lock:
                self.ptt_lost, self.ptt_held = True, None
                self.engine.talking.clear()
            if not self.ticker_stop.is_set():
                say("push-to-talk stopped working: the connection to the X server is gone. It is back with your next call; "
                    "/voice ptt off sends whenever you speak instead")
        finally:
            try:
                display.close()
            except Exception:
                pass

    def tick(self) -> None:
        """Every 2 s: RTT ping + receive report to each peer, then adapt bitrate/FEC."""
        wire_voice.lower_thread_priority()
        while not self.ticker_stop.wait(2.0):
            for call in list(self.calls.values()):
                remote = self.engine.remotes.get(call.key)
                try:
                    call.peer.send_voice_frame({"kind": "ping", "t": time.monotonic()})
                    if remote:
                        call.peer.send_voice_frame({"kind": "report", "loss": round(remote.jb.loss_percent(), 2), "jitter": round(remote.jb.jitter, 1)})
                except Exception:
                    pass
            self.engine.adapt()

    def close(self) -> None:
        self.ticker_stop.set()
        self.engine.close()
        try:
            if self.listener:
                self.listener.stop()
        except Exception:
            pass


class VoiceCall:
    """One participant in the shared voice hub."""
    def __init__(self, peer: Peer, hub: VoiceHub, opus: bool) -> None:
        self.peer = peer
        self.hub = hub
        self.key = peer.name.lower()
        hub.calls[self.key] = self
        hub.engine.add(self.key, peer.send_audio, opus)

    @property
    def sent_frames(self) -> int:
        return self.hub.engine.sent_frames

    @property
    def received_frames(self) -> int:
        return self.hub.engine.received_frames

    def play(self, audio: bytes) -> None:
        self.hub.engine.receive(self.key, audio)

    def close(self) -> None:
        self.hub.engine.remove(self.key)
        self.hub.calls.pop(self.key, None)


@dataclass
class RoomAsk:
    """One /open or /accept."""
    number: int  # Wire.room_ask
    refusal: tuple[str, ...]  # the directory's answers that mean it did not reach them
    refused: bool = False
    agreed: bool = False  # the directory said "accepted"; the room is being opened


class Wire:
    room_wanted = ""  # whom the user asked for last with /open, /accept or /connect, until it fails or they do something else
    room_ask = 0  # counts those requests, so an old one that fails does not undo a newer one
    room_unanswered = False  # the directory has not answered the last /open or /accept yet
    sync_met = False  # this connection's synced settings have arrived
    sync_waiting = ""  # account with a settings change that waits for them
    sync_soon = ""  # account with a settings change that sync_timer will send
    preferences_soon = ""  # the same for sync_preferences
    sync_timer: Optional[threading.Timer] = None
    call_lock = threading.RLock()  # a call starts or ends

    def __init__(self) -> None:
        self.name: Optional[str] = None
        self.private: Optional[x25519.X25519PrivateKey] = None
        self.hello_ephemerals: dict[str, x25519.X25519PrivateKey] = {}
        self.hello_ephemerals_lock = threading.Lock()
        self.public: Optional[bytes] = None
        self.sign_private: Optional[ed25519.Ed25519PrivateKey] = None
        self.sign_public: Optional[bytes] = None
        self.history_key: Optional[bytes] = None
        self.account_secret: Optional[bytes] = None
        self.directory_public: Optional[bytes] = None
        self.turn_configured = False
        self.history_lock = threading.Lock()
        self.contacts_lock = threading.RLock()
        self.peers: dict[str, Peer] = {}
        self.received_ids: dict[str, dict[str, None]] = {}
        self.room: Optional[str] = None
        self.listener: Optional[socket.socket] = None
        self.server: Optional[socket.socket] = None
        self.server_lock = threading.Lock()
        # One paced budget is shared by every attachment worker.  The relay
        # limits a user, not an individual file, so separate workers must not
        # each assume they own the full bandwidth allowance.
        self.requests: dict[str, str] = {}
        # Whom we asked with /open or answered with /accept, until that room is open. Nobody else's "accepted" opens one.
        self.room_asks: dict[str, RoomAsk] = {}
        self.incoming_images: dict[str, dict] = {}
        self.pending_images: dict[str, dict] = {}
        self.outgoing_images: dict[str, dict] = {}
        self.calls: dict[str, VoiceCall] = {}
        self.voice_hub: Optional[VoiceHub] = None
        self.opus_peers: set[str] = set()
        self.call_requests: dict[str, float] = {}  # who called us, and when
        self.calls_asked: dict[str, float] = {}  # whom we called, and when; nobody else can turn on our microphone by "accepting"
        self.calls_missed: set[str] = set()  # requests we could not answer and the caller no longer waits for
        self.voice_mesh_allowed: set[str] = set()
        self.voice_mesh_hinted: set[str] = set()
        self.pending_pings: dict[str, float] = {}
        self.pending_files: dict[str, dict] = {}
        self.paused_files: dict[str, dict] = {}
        self.outgoing_files: dict[str, dict] = {}
        self.incoming_files: dict[str, dict] = {}
        self.pending_shares: dict[str, dict] = {}
        self.webrtc_shares: dict[str, WebRTCShare] = {}
        # Shares we are WATCHING (also in webrtc_shares); our own share and a viewed one can run at once.
        self.viewing_shares: set[str] = set()
        self.share_peers: dict[str, str] = {}
        self.share_viewers: dict[str, mp.Process] = {}
        self.share_viewer_stops: dict[str, object] = {}
        self.groups: dict[str, dict] = {}
        self.group_invites: dict[str, str] = {}
        self.typing_until: dict[str, float] = {}
        self.typing_timers: dict[str, threading.Timer] = {}
        self.last_typing_sent = 0.0
        self.typing_notifier: Optional[Callable[[], None]] = None
        self.group_room: Optional[str] = None
        self.settings = load_settings()
        self.settings_sent: deque[int] = deque()  # dates of copies the directory has not confirmed
        self.closing = threading.Event()
        self.background_threads: set[threading.Thread] = set()
        self.background_threads_lock = threading.Lock()
        self.direct_handshake_slots = threading.BoundedSemaphore(16)
        self.pending_sockets: set[socket.socket] = set()
        self.pending_sockets_lock = threading.Lock()
        # Peer-to-peer state: the directory only signals; payloads use these.
        self.p2p: Optional[wire_p2p.P2PConnector] = None
        self.p2p_lock = threading.Lock()
        self.p2p_expected: dict[str, dict] = {}
        self.links: dict[str, Peer] = {}
        self.group_outbox: dict[str, list] = {}
        self.group_missed: dict[str, list] = {}
        self.group_retrying = False
        self.group_senders: set[str] = set()

    def start_worker(self, target: Callable, *args: object) -> threading.Thread:
        """Track workers so shutdown can drain them before Python finalizes stdout."""
        def run() -> None:
            try:
                target(*args)
            except (ValueError, ConnectionError, OSError) as exc:
                # Expected refusals (e.g. a SAFETY WARNING for a changed
                # identity key) must read as a message, not a traceback.
                if not self.closing.is_set():
                    say(f"\n{safe_terminal_text(exc)}")
            except Exception as exc:  # noqa: BLE001 - last line of defence for worker threads
                if not self.closing.is_set():
                    report_background_failure(getattr(target, "__name__", "background task"), exc)
            finally:
                with self.background_threads_lock:
                    self.background_threads.discard(threading.current_thread())
        worker = threading.Thread(target=run, daemon=True)
        with self.background_threads_lock:
            self.background_threads.add(worker)
        worker.start()
        return worker

    def signup(self, name: str) -> None:
        if not name.isalnum() or not 3 <= len(name) <= 24:
            raise ValueError("username must be 3-24 letters/numbers")
        users = load_users()
        if name.lower() in users:
            raise ValueError("that username already exists on this PC")
        first = getpass.getpass("password: ")
        second = getpass.getpass("again: ")
        if first != second:
            raise ValueError("passwords do not match")
        salt = os.urandom(16)
        secret = derive(first, salt, CURRENT_KDF)
        private = x25519.X25519PrivateKey.generate()
        sign_private = ed25519.Ed25519PrivateKey.generate()
        raw_private = private.private_bytes(serialization.Encoding.Raw, serialization.PrivateFormat.Raw, serialization.NoEncryption())
        public = private.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
        raw_sign_private = sign_private.private_bytes(serialization.Encoding.Raw, serialization.PrivateFormat.Raw, serialization.NoEncryption())
        sign_public = sign_private.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
        users[name.lower()] = {"name": name, "salt": b64(salt), "kdf": dict(CURRENT_KDF),
                               "private": Fernet(base64.urlsafe_b64encode(secret)).encrypt(raw_private).decode("ascii"),
                               "public": b64(public),
                               "sign_private": Fernet(base64.urlsafe_b64encode(secret)).encrypt(raw_sign_private).decode("ascii"),
                               "sign_public": b64(sign_public)}
        save_users(users)
        say(f"made user {name}")

    def login(self, name: str) -> None:
        users = load_users()
        account = users.get(name.lower())
        password = getpass.getpass("password: ")
        if not account:
            account = self.restore_identity(name, password)
            users = load_users()
        secret = derive(password, unb64(account["salt"]), account.get("kdf"))
        try:
            raw = Fernet(base64.urlsafe_b64encode(secret)).decrypt(account["private"].encode("ascii"))
        except Exception as exc:
            raise ValueError("wrong password or damaged identity") from exc
        self.name = account["name"]
        self.private = x25519.X25519PrivateKey.from_private_bytes(raw)
        self.public = unb64(account["public"])
        if "sign_private" not in account or "sign_public" not in account:
            sign_private = ed25519.Ed25519PrivateKey.generate()
            raw_sign_private = sign_private.private_bytes(serialization.Encoding.Raw, serialization.PrivateFormat.Raw, serialization.NoEncryption())
            account["sign_private"] = Fernet(base64.urlsafe_b64encode(secret)).encrypt(raw_sign_private).decode("ascii")
            account["sign_public"] = b64(sign_private.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw))
            save_users(users)
        self.sign_private = ed25519.Ed25519PrivateKey.from_private_bytes(
            Fernet(base64.urlsafe_b64encode(secret)).decrypt(account["sign_private"].encode("ascii"))
        )
        self.sign_public = unb64(account["sign_public"])
        self.history_key = base64.urlsafe_b64encode(secret)
        self.account_secret = secret
        say(f"signed in as {self.name}")
        try:
            self.contacts()
        except UnreadableFile:
            pass  # contacts() has told the user; rooms are refused until it is fixed
        try:
            self.connect_server()
        except (OSError, ConnectionError, ValueError) as exc:
            say(f"directory offline ({exc})")

    def restore_identity(self, name: str, password: str) -> dict:
        """Recover an identity only after proving knowledge of its password."""
        try:
            configured = load_directory_config()
            host, port = configured["host"], configured["port"]
            sock, _ = open_directory_socket(str(host), int(port), timeout=10)
            send_frame(sock, {"type": "identity_fetch", "name": name})
            reply = recv_frame(sock)
            if reply.get("type") != "identity_recovery_challenge" or not isinstance(reply.get("salt"), str):
                raise ValueError("identity recovery is unavailable")
            challenge_salt = reply["salt"]
            secret = derive(password, unb64(challenge_salt), reply.get("kdf"))
            verifier = hmac.new(secret, b"wire-v2-identity-recovery", hashlib.sha256).digest()
            challenge = reply.get("challenge")
            if isinstance(challenge, str):
                proof = hmac.new(verifier, unb64(challenge), hashlib.sha256).hexdigest()
            else:
                # One-time compatibility with an older server. A new backup
                # replaces this reusable proof as soon as login completes.
                proof = hmac.new(secret, b"wire-v1-identity-recovery", hashlib.sha256).hexdigest()
            send_frame(sock, {"type": "identity_fetch_prove", "proof": proof})
            reply = recv_frame(sock); sock.close()
            backup = reply.get("backup") if reply.get("type") == "identity_backup" else None
            if not isinstance(backup, dict): raise ValueError("no encrypted backup found")
            if not isinstance(backup.get("salt"), str) or not hmac.compare_digest(backup["salt"], challenge_salt):
                raise ValueError("backup salt did not match recovery challenge")
            account = json.loads(Fernet(base64.urlsafe_b64encode(secret)).decrypt(backup["ciphertext"].encode("ascii")).decode("utf-8"))
            if not isinstance(account, dict) or str(account.get("name", "")).lower() != name.lower(): raise ValueError("backup does not match that username")
            users = load_users(); users[name.lower()] = account; save_users(users)
            say("encrypted identity restored to this computer")
            return account
        except Exception as exc:
            raise ValueError("no local user with that name; encrypted restore was unavailable") from exc

    def backup_identity(self) -> None:
        if not self.name or not self.account_secret: return
        account = load_users().get(self.name.lower())
        if not account: return
        encrypted = Fernet(base64.urlsafe_b64encode(self.account_secret)).encrypt(json.dumps(account, separators=(",", ":")).encode("utf-8")).decode("ascii")
        recovery = hmac.new(self.account_secret, b"wire-v2-identity-recovery", hashlib.sha256).hexdigest()
        # v1.4.22's save validator still requires the legacy field, while its
        # recovery path correctly prefers the one-time challenge verifier.
        # Sending both avoids login warnings during a rolling server upgrade;
        # the reusable value is never accepted when the verifier is present.
        legacy = hmac.new(self.account_secret, b"wire-v1-identity-recovery", hashlib.sha256).hexdigest()
        self.server_send({"type": "identity_backup", "backup": {"salt": account["salt"], "kdf": account.get("kdf"),
                          "ciphertext": encrypted, "recovery_verifier": recovery, "recovery_proof": legacy}})

    def show_share_stats(self) -> None:
        if not self.webrtc_shares:
            say("no active screen share")
            return
        for share_id, media in self.webrtc_shares.items():
            stats = media.snapshot()
            bitrate = (stats.get("bitrate_bytes", 0) * 8 / max(1, stats["seconds"]) / 1_000_000)
            backend = media.capture.backend if media.capture else "waiting"
            line = (f"share {share_id[:6]}: {stats['state']}; "
                    f"{backend}; codec {media.codec_used}/{media.encoder_used}; target {media.target_bitrate / 1_000_000:.1f} Mbps; "
                    f"capture {stats['capture_fps']:.1f} fps ({stats['capture_ms']:.1f} ms); "
                    f"encode {stats['send_fps']:.1f} fps ({stats['encode_ms']:.1f} ms); "
                    f"receive {stats['receive_fps']:.1f} fps; {bitrate:.2f} Mbps")
            if stats.get("route"):
                line += f"; route {stats['route']} ({stats.get('candidate_types', 'unknown')})"
            if stats.get("adaptation") and stats["adaptation"] != "none":
                adaptation = stats["adaptation"]
                line += f"; {adaptation}" if adaptation.startswith("auto:") else f"; auto {adaptation}"
            if "packets_lost" in stats:
                line += f"; lost {stats['packets_lost']}"
            if "rtt_ms" in stats:
                line += f"; RTT {stats['rtt_ms']} ms"
            if "loss_pct" in stats:
                line += f"; loss {stats['loss_pct']:.1f}%; live rate {stats['live_bitrate'] / 1_000_000:.1f} Mbps"
            if "latency_ms" in stats:
                line += f"; latency ~{stats['latency_ms']} ms"
            if media.system_audio or stats.get("audio_frames"):
                line += f"; audio {'receiving' if stats.get('audio_frames') else 'sending' if media.capture else 'waiting'}"
            say(line)

    def pause_screen_share(self, paused: bool) -> None:
        senders = [media for media in self.webrtc_shares.values() if media.capture]
        if not senders:
            raise ValueError("you are not sharing a screen")
        for media in senders:
            media.set_paused(paused)
        say("screen share paused" if paused else "screen share resumed")

    def diagnose(self, network: bool = False) -> None:
        """Report local capability checks without exposing account secrets."""
        caps = stream_capabilities()
        try:
            audio = f"{len(self.voice_devices('input'))} microphone(s), {len(self.voice_devices('output'))} speaker device(s)"
        except Exception as exc:
            audio = f"unavailable ({type(exc).__name__})"
        say("WIRE DIAGNOSTICS")
        say(f"client: {wire_version()}; {platform.system()} build {platform.version()}; Python {platform.python_version()}")
        say(f"directory: {'connected and authenticated' if self.server and self.directory_public else 'not connected'}")
        say(f"media: WebRTC {'ready' if caps['webrtc'] else 'unavailable'}; codecs {', '.join(caps['codecs']) or 'none'}")
        say(f"encoder: {caps['hardware']}; displays: {self.monitor_count()}; viewer: {'ready' if _HAS_TK and _tk_modules()[0] else 'unavailable'}")
        turn_ready = self.turn_configured or bool(os.environ.get("WIRE_TURN_URL", "").strip())
        say(f"audio: {audio}; TURN relay: {'configured' if turn_ready else 'not configured (direct/STUN only)'}")
        say(f"data: {DATA}; diagnostics: {DIAGNOSTIC_LOG}")
        if self.webrtc_shares:
            self.show_share_stats()
        if network:
            say("testing ICE/STUN/TURN; this can take several seconds...")
            try:
                result = network_diagnostics()
                kinds = ", ".join(result["candidate_types"]) or "none"
                say(f"network candidates: {kinds}; TURN: " +
                    ("reachable" if result["turn_reachable"] else
                     "configured but unreachable" if result["turn_configured"] else "not configured"))
                if result["turn_configured"] and not result["turn_reachable"]:
                    say("TURN fix: forward UDP and TCP 3478 plus UDP 49160-49200 to the TURN server, then run /diagnose network again.")
                elif result["turn_reachable"]:
                    say("TURN relay candidate verified; restrictive-network calls and shares can use the encrypted relay.")
            except Exception as exc:
                say(f"network test failed: {type(exc).__name__}: {exc}")

    def require_login(self) -> None:
        if not self.private or not self.public or not self.sign_private or not self.sign_public or not self.name:
            raise ValueError("sign in first")

    def verify_directory_identity(self, host: str, port: int, reply: dict, nonce: bytes) -> None:
        """Authenticate and TOFU-pin the directory's persistent signing key."""
        server_public = unb64(str(reply.get("server_sign_public", "")))
        signature = unb64(str(reply.get("server_signature", "")))
        if len(server_public) != 32 or len(signature) != 64:
            raise ConnectionError("directory does not support authenticated connections; update the server")
        ed25519.Ed25519PublicKey.from_public_bytes(server_public).verify(
            signature, directory_proof_bytes(self.name, self.public, self.sign_public, nonce)
        )
        if self.directory_public and not hmac.compare_digest(self.directory_public, server_public):
            raise ConnectionError("directory TLS and signing identities do not match")
        self.directory_public = server_public
        pin_directory_public(host, port, server_public)

    def verify_directory_peer(self, name: str, public: str, sign_public_value: str, identity_signature: str) -> tuple[bytes, bytes]:
        if not self.directory_public:
            raise ConnectionError("directory identity is not authenticated")
        peer_public, peer_sign_public = unb64(public), unb64(sign_public_value)
        signature = unb64(identity_signature)
        if len(peer_public) != 32 or len(peer_sign_public) != 32 or len(signature) != 64:
            raise ValueError("directory sent an invalid peer identity")
        ed25519.Ed25519PublicKey.from_public_bytes(self.directory_public).verify(
            signature, directory_identity_bytes(name, peer_public, peer_sign_public)
        )
        self.verify_peer_identity(name, peer_public, peer_sign_public)
        return peer_public, peer_sign_public

    def make_peer(self, sock: socket.socket, hello: dict, expected: Optional[str] = None,
                  mine: Optional[dict] = None) -> Peer:
        self.require_login()
        if hello.get("type") != "hello" or not isinstance(hello.get("name"), str) or not isinstance(hello.get("public"), str):
            raise ValueError("bad handshake")
        peer_name = hello["name"]
        if expected and peer_name.lower() != expected.lower():
            raise ValueError(f"connected peer is {peer_name}, not {expected}")
        peer_public = unb64(hello["public"])
        if len(peer_public) != 32:
            raise ValueError("bad peer key")
        sign_public = unb64(str(hello.get("sign_public", "")))
        nonce = unb64(str(hello.get("nonce", "")))
        signature = unb64(str(hello.get("signature", "")))
        timestamp = hello.get("timestamp")
        if len(sign_public) != 32 or len(nonce) != 16 or not isinstance(timestamp, int) or abs(time.time() - timestamp) > 120:
            raise ValueError("bad signed peer handshake")
        verifier = ed25519.Ed25519PublicKey.from_public_bytes(sign_public)
        peer_ephemeral = unb64(str(hello["ephemeral"])) if isinstance(hello.get("ephemeral"), str) else b""
        if peer_ephemeral:
            if len(peer_ephemeral) != 32:
                raise ValueError("bad peer session key")
            verifier.verify(signature, peer_hello_v3_bytes(peer_name, peer_public, sign_public,
                                                           peer_ephemeral, nonce, timestamp))
        else:
            raise ValueError(f"{peer_name} runs an older Wire; ask them to update to 1.6.0")
        self.verify_peer_identity(peer_name, peer_public, sign_public)
        shared = self.private.exchange(x25519.X25519PublicKey.from_public_bytes(peer_public))
        with self.hello_ephemerals_lock:
            my_ephemeral = self.hello_ephemerals.pop(mine["nonce"], None) if mine else None
        if peer_ephemeral and my_ephemeral is None:
            # The peer derives a v3 key; falling back here would only give two
            # different keys and a room that silently fails to decrypt.
            raise ValueError("handshake expired; try again")
        if my_ephemeral is None:
            raise ValueError("handshake expired; try again")
        ephemeral_shared = my_ephemeral.exchange(x25519.X25519PublicKey.from_public_bytes(peer_ephemeral))
        key = session_key(shared, ephemeral_shared, [nonce, unb64(mine["nonce"])],
                          [peer_ephemeral, unb64(mine["ephemeral"])])
        forward_secret = True
        peer = Peer(peer_name, sock, key, peer_public)
        peer.sign_public = sign_public
        peer.forward_secret = forward_secret
        peer.caps = parse_peer_caps(hello.get("caps"))
        return peer

    def hello(self) -> dict:
        self.require_login()
        nonce, timestamp = os.urandom(16), int(time.time())
        ephemeral = x25519.X25519PrivateKey.generate()
        ephemeral_public = ephemeral.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
        signature = self.sign_private.sign(peer_hello_v3_bytes(self.name, self.public, self.sign_public,
                                                               ephemeral_public, nonce, timestamp))
        with self.hello_ephemerals_lock:
            while len(self.hello_ephemerals) >= 64:  # handshakes that never finished: drop the oldest
                self.hello_ephemerals.pop(next(iter(self.hello_ephemerals)))
            self.hello_ephemerals[b64(nonce)] = ephemeral
        return {"type": "hello", "name": self.name, "public": b64(self.public), "sign_public": b64(self.sign_public),
                "ephemeral": b64(ephemeral_public), "nonce": b64(nonce), "timestamp": timestamp,
                "signature": b64(signature), "caps": list(PEER_CAPS)}

    def history_path(self, peer_name: str) -> Path:
        self.require_login()
        return HISTORY_DIR / f"{self.name.lower()}--{peer_name.lower()}.wire"

    def contacts_path(self) -> Path:
        self.require_login()
        return CONTACTS_DIR / f"{self.name.lower()}.wire"

    def read_encrypted_json(self, path: Path, check: Callable[[object], bool], what: str,
                            if_damaged: str, if_closed: str) -> object:
        """Decrypt one private JSON file. None means there is no such file.

        A file that is there but cannot be used raises UnreadableFile, so no
        caller can mistake it for an empty one and save over it."""
        data = None
        try:
            data = path.read_bytes()
            value = json.loads(Fernet(self.history_key).decrypt(data).decode("utf-8"))
            if not check(value):
                raise ValueError("unexpected contents")
            return value
        except FileNotFoundError:
            return None
        except (OSError, ValueError, InvalidToken) as exc:
            error = UnreadableFile(f"cannot read {what}", path, damaged=data is not None,
                                   copy=copy_unreadable(path, data) if data is not None else None)
            self.warn_unreadable(error, exc, if_damaged if error.damaged else if_closed)
            raise error from exc

    def warn_unreadable(self, error: UnreadableFile, cause: Exception, advice: str) -> None:
        """Say it once per file and damage, not on every message."""
        warned = self.__dict__.setdefault("_unreadable_warned", set())
        mark = (error.path, error.copy, error.damaged)
        if mark in warned:
            return
        warned.add(mark)
        reason = "it is damaged or was saved with another key" if error.damaged else str(cause)
        kept = f"\nA copy was saved to {error.copy}" if error.copy else ""
        say(f"\nWARNING: Wire {error}: {reason}.\nFile: {error.path}{kept}\n{advice}")

    @staticmethod
    def valid_contacts(value: object) -> bool:
        return (isinstance(value, dict)
                and all(isinstance(value.get(key, []), list) for key in ("friends", "blocked"))
                and isinstance(value.get("identities", {}), dict)
                and all(isinstance(item, dict) for item in value.get("identities", {}).values()))

    def contacts(self) -> dict:
        """Return the signed-in user's encrypted local friend and block lists.

        Raises UnreadableFile when the file is there but cannot be read."""
        contacts = None
        if self.history_key:
            advice = ("It holds your block list and your friends' safety keys, so new rooms are refused for now.\n"
                      "Put back a good copy of the file, or type /contacts reset to start a new one (the old file is kept).")
            contacts = self.read_encrypted_json(self.contacts_path(), self.valid_contacts, "your contacts file",
                                                if_damaged=advice, if_closed=advice)
        contacts = contacts or {}
        return {
            "friends": [name for name in contacts.get("friends", []) if isinstance(name, str)],
            "blocked": [name for name in contacts.get("blocked", []) if isinstance(name, str)],
            "identities": contacts.get("identities", {}),
        }

    def save_contacts(self, contacts: dict) -> None:
        self.require_login()
        if not self.history_key:
            raise ValueError("sign in first")
        payload = json.dumps(contacts, separators=(",", ":")).encode("utf-8")
        with self.contacts_lock:
            self.contacts()  # raises instead of replacing a file we cannot read
            replace_private_bytes(self.contacts_path(), Fernet(self.history_key).encrypt(payload))

    def reset_contacts(self) -> None:
        """Move an unreadable contacts file aside; only ever on the user's request."""
        self.require_login()
        with self.contacts_lock:
            try:
                self.contacts()
            except UnreadableFile as exc:
                kept = exc.copy or aside_path(exc.path, None)
                exc.path.replace(kept)
            else:
                raise ValueError("your contacts file is fine; nothing to reset")
        say(f"started a new contacts file; the old one is kept at {kept}")
        say("your block list is empty and the next key each friend shows will be trusted;"
            " compare /safety <name> with them, and /block people again")

    def verify_peer_identity(self, name: str, public: bytes, sign_public: bytes) -> None:
        """Trust a peer on first use and reject silent identity-key changes."""
        with self.contacts_lock:
            self.check_peer_identity(name, public, sign_public)

    def check_peer_identity(self, name: str, public: bytes, sign_public: bytes) -> None:
        try:
            contacts = self.contacts()
        except UnreadableFile as exc:
            raise ValueError(f"{exc}, so {name}'s safety key cannot be checked; connection refused") from exc
        identities = contacts.setdefault("identities", {})
        key = name.lower()
        current = identities.get(key)
        proposed = {"public": b64(public), "sign_public": b64(sign_public)}
        if isinstance(current, dict):
            if current.get("public") != proposed["public"] or current.get("sign_public") != proposed["sign_public"]:
                raise ValueError(f"SAFETY WARNING: {name}'s identity key changed; connection refused")
            return
        identities[key] = proposed
        self.save_contacts(contacts)
        say(f"saved safety identity for {name}")

    def edit_contact(self, list_name: str, username: str, add: bool) -> None:
        self.require_login()
        username = username.strip()
        if not username.isalnum() or not 3 <= len(username) <= 24:
            raise ValueError("username must be 3-24 letters/numbers")
        if username.lower() == self.name.lower():
            raise ValueError("you cannot add yourself")
        with self.contacts_lock:
            contacts = self.contacts()
            other_name = "blocked" if list_name == "friends" else "friends"
            target = contacts[list_name]
            if add:
                contacts[other_name] = [item for item in contacts[other_name] if item.lower() != username.lower()]
                if not any(item.lower() == username.lower() for item in target):
                    target.append(username)
                if list_name == "blocked":
                    self.room_asks.pop(username.lower(), None)
                    peer = self.peers.pop(username.lower(), None)
                    if peer and self.room == username.lower():
                        self.room = None
                    for blocked in (peer, self.links.pop(username.lower(), None)):
                        if blocked:
                            self.drop_connection(blocked)
            else:
                contacts[list_name] = [item for item in target if item.lower() != username.lower()]
            self.save_contacts(contacts)

    def is_blocked(self, username: str) -> bool:
        try:
            blocked = self.contacts()["blocked"]
        except UnreadableFile:
            return True  # the block list is unknown, so let nobody through
        return any(item.lower() == username.lower() for item in blocked)

    def show_friends(self) -> None:
        self.server_send({"type": "friends_list"})

    def show_settings(self) -> None:
        say("WIRE SETTINGS")
        say("Use /settings on Windows for the arrow-key menu. Changes save automatically.")
        say(f"notifications: {'on' if self.settings['notifications'] else 'off'}")
        say(f"do not disturb: {'on' if self.settings['do_not_disturb'] else 'off'}")
        say(f"allow group invites: {'on' if self.settings['allow_group_invites'] else 'off'}")
        say(f"voice activation: {'always on' if self.settings['voice_mode'] == 'open' else ptt_hint(self.settings.get('voice_ptt_key'))}")
        say(f"echo cancellation: {'on' if self.settings['voice_echo'] else 'off'}")
        say(f"noise removal: {('off', 'light', 'normal', 'strong')[self.settings['voice_noise']]}")
        say(f"auto volume: {'on' if self.settings['voice_gain'] else 'off'}")
        say(f"voice codec: opus 48 kHz, 32-64 kbps adaptive, FEC+DTX ({wire_voice.opus_version()})")
        width, height = STREAM_RESOLUTIONS[self.settings["stream_resolution"]]
        caps = stream_capabilities()
        source = (f"window {self.settings['stream_window']}" if self.settings.get("stream_source") == "window"
                  else f"monitor {self.settings['stream_monitor']}")
        say(f"screen share: {source}; {self.settings['stream_profile']}; {width}x{height} at {STREAM_FPS[self.settings['stream_fps']]} FPS, {STREAM_BITRATES[self.settings['stream_bitrate']]} Mbps target")
        say(f"screen codec: {self.settings['stream_codec']}; hardware acceleration: {'on' if self.settings['stream_hardware'] else 'off'}; system audio: {'on' if self.settings['stream_system_audio'] else 'off'}; latency: {self.settings['stream_latency']}")
        say(f"WebRTC: {'available' if caps['webrtc'] else 'not installed'}; available codecs: {', '.join(caps['codecs']) or 'none'}")
        say("images: ask before download")

    def sync_preferences(self) -> None:
        """Tell the authenticated directory only the two server-enforced preferences."""
        if self.server:
            self.server_send({"type": "preferences", "dnd": self.settings["do_not_disturb"],
                              "allow_group_invites": self.settings["allow_group_invites"]})

    def change_settings(self, **values: object) -> None:
        """Change and save in one step, so a synced copy arriving now cannot come between."""
        with SETTINGS_LOCK:
            self.settings.update(values)
            save_settings(self.settings, *values)

    def replace_settings(self, settings: dict) -> None:
        """Keep the same object: a running call holds on to it."""
        self.settings.update(settings)
        for key in set(self.settings) - set(settings):
            del self.settings[key]

    def sync_settings(self) -> None:
        if not self.server or not self.history_key:
            return
        if not self.settings.get("_sync_updated"):
            return  # mostly defaults until apply_sync_state has seen the synced copy
        with SETTINGS_SEND_LOCK:
            with SETTINGS_LOCK:
                self.sync_soon = ""
                if not self.sync_met:
                    # The copy on its way may hold newer changes from another device.
                    self.sync_waiting = self.sync_name()
                    return
                self.sync_waiting = ""
                updated = self.settings["_sync_updated"]
                shared = {key: value for key, value in self.settings.items() if key != "_sync_base"}
                payload = json.dumps({"updated": updated, "settings": shared}, separators=(",", ":")).encode("utf-8")
                self.settings_sent.append(updated)
            blob = Fernet(self.history_key).encrypt(payload).decode("ascii")
            try:
                self.server_send({"type": "sync_put_settings", "blob": blob})
            except (OSError, ConnectionError):
                pass

    def sync_settings_soon(self, preferences: bool = False) -> None:
        """For settings changed in quick steps: send them together, not one by one."""
        with SETTINGS_LOCK:
            self.sync_soon = self.sync_name()
            if preferences:
                self.preferences_soon = self.sync_soon
            if self.sync_soon and self.sync_timer is None:
                self.sync_timer = threading.Timer(SYNC_SOON_SECONDS, self.sync_soon_now)
                self.sync_timer.daemon = True
                self.sync_timer.start()

    def sync_soon_now(self) -> None:
        with SETTINGS_LOCK:
            if self.sync_timer:
                self.sync_timer.cancel()
            self.sync_timer = None
            # Empty when another change took it along. After signing in to another
            # account it stays here until the next sign-in to its own.
            due = self.sync_soon and self.sync_soon == self.sync_name()
            self.sync_soon = ""
            preferences_due = self.preferences_soon and self.preferences_soon == self.sync_name()
            self.preferences_soon = ""
        if due:
            self.sync_settings()
        if preferences_due:
            try:
                self.sync_preferences()
            except OSError:
                pass  # reconnecting sends them

    def sync_name(self) -> str:
        return (getattr(self, "name", None) or "").lower()

    def settings_saved(self) -> None:
        """The directory stored the oldest settings copy it had not confirmed yet."""
        with SETTINGS_LOCK:
            updated = self.settings_sent.popleft() if self.settings_sent else 0
            if updated and updated == self.settings.get("_sync_updated"):
                self.remember_synced(updated)

    def remember_synced(self, updated: int) -> None:
        """This device and the account's synced copy now hold the same settings."""
        base = sync_base(self.sync_name(), updated)
        if self.settings.get("_sync_base") != base and write_settings({**self.settings, "_sync_base": base}):
            self.settings["_sync_base"] = base

    def compare_sync(self, remote_updated: int) -> str:
        """What to do with the account's synced copy: "take", "merge", "send" or "keep"."""
        local_updated = int(self.settings.get("_sync_updated", 0))
        if remote_updated > local_updated:
            return "take" if local_updated else "merge"
        base = self.settings.get("_sync_base")
        if remote_updated == local_updated or not base:
            return "keep"
        if base["name"] == self.sync_name():
            # Older than the copy we last agreed with: the directory lost ours.
            return "merge" if base["changed"] and remote_updated >= base["updated"] else "send"
        # Never send one account's settings to another just for signing in.
        return "send" if base["changed"] and not base["name"] else "keep"

    def meet_synced_copy(self, remote: dict, remote_updated: int) -> list[Callable[[], None]]:
        action = self.compare_sync(remote_updated)
        local_updated = int(self.settings.get("_sync_updated", 0))
        if action in ("send", "keep"):
            if remote_updated and remote_updated == local_updated:
                self.remember_synced(remote_updated)
            return [self.sync_settings] if action == "send" else []
        changed = []
        if action == "merge":
            changed = self.settings["_sync_base"]["changed"] if local_updated else self.settings.get("_sync_changed", [])
        merged = merge_changed_settings(self.settings, remote, changed)
        remote["_sync_updated"] = next_sync_stamp(max(local_updated, remote_updated)) if merged else remote_updated
        remote["_sync_base"] = sync_base(self.sync_name(), remote_updated, changed if merged else ())
        remote.pop("_sync_changed", None)
        # Sound devices and displays belong to this machine; another
        # device's numbers would pick the wrong microphone here.
        for key in DEVICE_LOCAL_SETTINGS:
            if key in self.settings:
                remote[key] = self.settings[key]
            else:
                remote.pop(key, None)
        settings = parse_settings(remote)
        write_settings(remote)
        self.replace_settings(settings)
        # Merged and sent now, or the synced copy was newer.
        self.sync_waiting = self.sync_soon = self.preferences_soon = ""
        # Signing in sent the preferences from before.
        sends = [self.sync_settings, self.sync_preferences] if merged else [self.sync_preferences]
        return [self.apply_voice_settings, *sends]

    def apply_synced_settings(self, packet: dict) -> list[Callable[[], None]]:
        """Returns what to do once SETTINGS_LOCK is released."""
        sends: list[Callable[[], None]] = []
        setting_blob = packet.get("settings")
        if isinstance(setting_blob, str) or packet.get("done"):
            self.sync_met = True
        if isinstance(setting_blob, str):
            try:
                value = json.loads(Fernet(self.history_key).decrypt(setting_blob.encode("ascii")))
                remote = value.get("settings") if isinstance(value, dict) else None
                remote_updated = value.get("updated", 0) if isinstance(value, dict) else 0
                if isinstance(remote, dict) and isinstance(remote_updated, int):
                    sends = self.meet_synced_copy(remote, remote_updated)
            except (ValueError, InvalidTag, InvalidToken, json.JSONDecodeError):
                pass
        elif packet.get("done") and not packet.get("messages"):
            # The account has no synced copy yet, so this device's settings are it.
            if not self.settings.get("_sync_updated"):
                first = {**self.settings, "_sync_updated": next_sync_stamp(0)}
                first.pop("_sync_changed", None)
                if not write_settings(first):
                    return []  # defaults standing in for a file we cannot read; other devices must not get them
                self.replace_settings(first)
            sends = [self.sync_settings]
        if self.sync_met and self.sync_waiting and self.sync_waiting == self.sync_name() and not sends:
            sends = [self.sync_settings]  # nothing above sends it
        return sends

    def apply_sync_state(self, packet: dict) -> None:
        if not self.history_key:
            return
        with SETTINGS_LOCK:  # a change made meanwhile waits until this is done
            sends = self.apply_synced_settings(packet)
        for send in sends:
            send()
        for item in packet.get("messages", []):
            try:
                message_id, blob = item
                value = json.loads(Fernet(self.history_key).decrypt(blob.encode("ascii")))
                peer_name, record = value["peer"], value["record"]
                if (not re.fullmatch(r"(?:group-)?[A-Za-z0-9_-]{3,40}", peer_name)
                        or not isinstance(record, dict) or record.get("id") != message_id
                        or not valid_transfer_id(message_id)
                        or not isinstance(record.get("from"), str)
                        or not isinstance(record.get("text", ""), str)
                        or len(record.get("text", "")) > MAX_MESSAGE_CHARS):
                    continue
                with self.history_lock:
                    records = self.history_for_writing(peer_name)
                    existing = next((index for index, saved in enumerate(records) if saved.get("id") == message_id), None)
                    if existing is None:
                        records.append(record)
                    else:
                        records[existing] = record
                    plaintext = json.dumps(records[-500:], separators=(",", ":")).encode("utf-8")
                    encrypted = Fernet(self.history_key).encrypt(plaintext)
                    path = self.history_path(peer_name)
                    replace_private_bytes(path, encrypted)
                    self.remember_history_plaintext(path, plaintext)
            except (ValueError, TypeError, KeyError, InvalidTag, InvalidToken, json.JSONDecodeError):
                continue

    def notifications_allowed(self) -> bool:
        return bool(self.settings["notifications"] and not self.settings["do_not_disturb"])

    def apply_voice_settings(self) -> None:
        hub = getattr(self, "voice_hub", None)
        if hub:
            hub.apply_settings()

    def voice_devices(self, direction: str) -> list[tuple[int, str]]:
        if _sd() is None:
            return []
        channel_key = "max_input_channels" if direction == "input" else "max_output_channels"
        return [(index, str(device["name"])) for index, device in enumerate(_sd().query_devices()) if device[channel_key]]

    def monitor_count(self) -> int:
        try:
            with mss.mss() as capture:
                return max(1, len(capture.monitors) - 1)
        except Exception:
            return 1

    def share_window_handles(self) -> dict[str, int]:
        """Return visible top-level window titles and their HWNDs (Hyprland: geometry)."""
        if os.name != "nt":
            return wayland_windows()
        windows = {}
        callback_type = ctypes.WINFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p)
        def collect(hwnd, _param):
            if not ctypes.windll.user32.IsWindowVisible(hwnd):
                return True
            length = ctypes.windll.user32.GetWindowTextLengthW(hwnd)
            if not 0 < length <= 1024:
                return True
            buffer = ctypes.create_unicode_buffer(length + 1)
            ctypes.windll.user32.GetWindowTextW(hwnd, buffer, length + 1)
            title = safe_terminal_text(buffer.value).strip()
            if title and title not in windows and not title.startswith("Wire screen share -"):
                windows[title] = int(hwnd)
            return True
        ctypes.windll.user32.EnumWindows(callback_type(collect), 0)
        return windows

    def share_windows(self) -> list[str]:
        return list(self.share_window_handles())

    def list_share_windows(self) -> None:
        windows = self.share_windows()
        if not windows:
            say("no shareable windows found")
            return
        say("windows you can share:")
        for index, title in enumerate(windows, 1):
            say(f"  {index:>2}  {title}")
        say("share one with /share --window <number or part of the title>")

    def settings_menu(self) -> None:
        """Small keyboard-only menu for Windows, Linux, and macOS terminals."""
        selected = 0
        while True:
            inputs, outputs = self.voice_devices("input"), self.voice_devices("output")
            windows = self.share_windows()
            input_id, output_id = self.settings.get("voice_input"), self.settings.get("voice_output")
            input_name = next((name for index, name in inputs if index == input_id), "Windows default")
            output_name = next((name for index, name in outputs if index == output_id), "Windows default")
            ptt = self.settings.get("voice_ptt_key")
            ptt_label = ptt_key_label(usable_ptt_key(ptt))
            ptt_trouble = missing_ptt_key(ptt) if _keyboard() else "does not work here"
            rows = [
                ("Notifications", "On" if self.settings["notifications"] else "Off"),
                ("Do Not Disturb", "On" if self.settings["do_not_disturb"] else "Off"),
                ("Allow group invites", "On" if self.settings["allow_group_invites"] else "Off"),
                ("Voice activation", "Always on" if self.settings["voice_mode"] == "open" else f"Push-to-talk ({', '.join(filter(None, (ptt_label, ptt_trouble)))})"),
                ("Echo cancellation", "On" if self.settings["voice_echo"] else "Off"),
                ("Noise removal", ("Off", "Light", "Normal", "Strong")[self.settings["voice_noise"]]),
                ("Auto volume", "On" if self.settings["voice_gain"] else "Off"),
                ("Microphone (next call)", input_name),
                ("Speakers (next call)", output_name),
                ("Share source", "Application window" if self.settings["stream_source"] == "window" else "Monitor"),
                ("Share window", self.settings["stream_window"] or "Choose with arrows"),
                ("Share monitor", str(min(self.settings["stream_monitor"], self.monitor_count()))),
                ("Share resolution", f"{STREAM_RESOLUTIONS[self.settings['stream_resolution']][0]}x{STREAM_RESOLUTIONS[self.settings['stream_resolution']][1]}"),
                ("Share FPS target", str(STREAM_FPS[self.settings["stream_fps"]]) + " (max 60)"),
                ("Share bitrate", f"{STREAM_BITRATES[self.settings['stream_bitrate']]} Mbps" + (" (20 max)" if STREAM_BITRATES[self.settings['stream_bitrate']] > 20 else "")),
                ("Share profile", self.settings["stream_profile"]),
                ("Share codec", self.settings["stream_codec"]),
                ("Hardware acceleration", "On" if self.settings["stream_hardware"] else "Off"),
                ("System audio", "On" if self.settings["stream_system_audio"] else "Off"),
                ("Latency mode", self.settings["stream_latency"]),
                ("Back", ""),
            ]
            hints = [
                "Windows notifications appear only while Wire is not the active window.",
                "Suppresses Wire notifications and tells the directory you are unavailable.",
                "When off, the directory rejects new group invitations for you.",
                f"Always on sends audio continuously; push-to-talk sends while you hold {ptt_label}. /voice ptt <key> changes the key."
                + ("" if not ptt_note() else " On Wayland the key only works while an X11 window has the focus." if _keyboard()
                   else " Push-to-talk does not work here."),
                "Applies to your next and current voice calls.",
                "Higher noise removal can use more CPU.",
                "Keeps voice volume steady.",
                "Selects the microphone for your next call.",
                "Selects the speakers for your next call.",
                "Choose a whole monitor or one application window.",
                "Selects the application captured through Windows.Graphics.Capture.",
                "Selects which display /share captures.",
                "Higher resolutions need more encoder and network capacity.",
                "60 is the highest supported target; use /share stats to see actual capture and send FPS.",
                "A target rate; WebRTC can adapt. This encoder currently caps at 20 Mbps.",
                "Profiles choose sensible resolution, FPS, and bitrate starting points.",
                "Auto selects a compatible WebRTC codec when possible.",
                "Uses supported GPU acceleration where the active WebRTC stack provides it.",
                "Shares the default Windows speaker mix over encrypted WebRTC audio.",
                "Low minimizes buffering; balanced is more tolerant of network variation.",
                "Return to chat.",
            ]
            print("\x1b[2J\x1b[H", end="")
            print("WIRE SETTINGS  (Up/Down: select   Left/Right: change   Enter/Esc: back)")
            print("Changes save automatically.\n")
            for index, (label, value) in enumerate(rows):
                marker = ">" if index == selected else " "
                print(f"{marker} {label}: {value}" if value else f"{marker} {label}")
            print(f"\n{hints[selected]}")
            key = read_menu_key()
            if key == "up":
                selected = (selected - 1) % len(rows)
            elif key == "down":
                selected = (selected + 1) % len(rows)
            elif key in ("left", "right"):
                direction = -1 if key == "left" else 1
                monitors = self.monitor_count() if selected == 11 else 1
                with SETTINGS_LOCK:
                    before = dict(self.settings)
                    if selected == 0:
                        self.settings["notifications"] = not self.settings["notifications"]
                    elif selected == 1:
                        self.settings["do_not_disturb"] = not self.settings["do_not_disturb"]
                    elif selected == 2:
                        self.settings["allow_group_invites"] = not self.settings["allow_group_invites"]
                    elif selected == 3:
                        self.settings["voice_mode"] = "open" if self.settings["voice_mode"] == "ptt" else "ptt"
                    elif selected == 4:
                        self.settings["voice_echo"] = not self.settings["voice_echo"]
                    elif selected == 5:
                        self.settings["voice_noise"] = (self.settings["voice_noise"] + direction) % 4
                    elif selected == 6:
                        self.settings["voice_gain"] = not self.settings["voice_gain"]
                    elif selected in (7, 8):
                        choices = inputs if selected == 7 else outputs
                        setting = "voice_input" if selected == 7 else "voice_output"
                        if choices:
                            current = self.settings.get(setting)
                            position = next((i for i, (device_id, _) in enumerate(choices) if device_id == current), -1)
                            self.settings[setting] = choices[(position + direction) % len(choices)][0]
                    elif selected == 9:
                        self.settings["stream_source"] = "window" if self.settings["stream_source"] == "monitor" else "monitor"
                    elif selected == 10:
                        if windows:
                            current = self.settings.get("stream_window", "")
                            position = windows.index(current) if current in windows else -1
                            self.settings["stream_window"] = windows[(position + direction) % len(windows)]
                            self.settings["stream_source"] = "window"
                    elif selected == 11:
                        self.settings["stream_monitor"] = ((self.settings["stream_monitor"] - 1 + direction) % monitors) + 1
                    elif selected == 12:
                        self.settings["stream_resolution"] = (self.settings["stream_resolution"] + direction) % len(STREAM_RESOLUTIONS)
                    elif selected == 13:
                        self.settings["stream_fps"] = (self.settings["stream_fps"] + direction) % len(STREAM_FPS)
                    elif selected == 14:
                        self.settings["stream_bitrate"] = (self.settings["stream_bitrate"] + direction) % len(STREAM_BITRATES)
                    elif selected == 15:
                        options = list(STREAM_PROFILES)
                        self.settings["stream_profile"] = options[(options.index(self.settings["stream_profile"]) + direction) % len(options)]
                        apply_stream_profile(self.settings)
                    elif selected == 16:
                        options = ["auto", "H264", "VP8", "VP9", "AV1", "HEVC"]
                        self.settings["stream_codec"] = options[(options.index(self.settings["stream_codec"]) + direction) % len(options)]
                    elif selected == 17:
                        self.settings["stream_hardware"] = not self.settings["stream_hardware"]
                    elif selected == 18:
                        self.settings["stream_system_audio"] = not self.settings["stream_system_audio"]
                    elif selected == 19:
                        self.settings["stream_latency"] = "balanced" if self.settings["stream_latency"] == "low" else "low"
                    changed = [name for name in before if self.settings.get(name) != before[name]]
                    if changed:
                        save_settings(self.settings, *changed)
                        # A held arrow key must not reach the directory's command limit.
                        self.sync_settings_soon(preferences=selected in (1, 2))
                self.apply_voice_settings()
            elif key in ("enter", "escape") and selected == 20:
                break
            elif key == "escape":
                break
        print()
        if self.sync_soon or self.preferences_soon:
            self.sync_soon_now()

    def show_voice_devices(self) -> None:
        if _sd() is None:
            say("voice support is not installed")
            return
        say("MICROPHONES")
        for index, device in enumerate(_sd().query_devices()):
            if device["max_input_channels"]:
                say(f"{index}: {device['name']}")
        say("SPEAKERS")
        for index, device in enumerate(_sd().query_devices()):
            if device["max_output_channels"]:
                say(f"{index}: {device['name']}")
        say("use: settings voice input <number>")
        say("use: settings voice output <number>")

    def set_voice_device(self, direction: str, value: str) -> None:
        if _sd() is None or direction not in ("input", "output"):
            raise ValueError("use: settings voice input|output <number>")
        key = "max_input_channels" if direction == "input" else "max_output_channels"
        try:
            if value.strip().isdigit():
                index = int(value)
                device = _sd().query_devices(index)
            else:
                # Device numbers shift when audio apps come and go; a name is stable.
                wanted = value.strip().lower()
                found = [(i, d) for i, d in enumerate(_sd().query_devices()) if d[key] and d["name"].lower() == wanted] or \
                        [(i, d) for i, d in enumerate(_sd().query_devices()) if d[key] and wanted in d["name"].lower()]
                index, device = found[0]
            if not device[key]:
                raise ValueError
        except Exception as exc:
            raise ValueError("that is not a valid voice device") from exc
        self.change_settings(**{f"voice_{direction}": index, f"voice_{direction}_name": str(device["name"])[:256]})
        self.sync_settings()
        say(f"voice {direction} set to {index}: {device['name']}")

    def set_voice_mode(self, value: str) -> None:
        if value not in ("open", "ptt"):
            raise ValueError("use: settings voice mode open|ptt")
        self.change_settings(voice_mode=value)
        self.sync_settings()
        self.apply_voice_settings()
        say("voice is always on" if value == "open" else f"voice is push-to-talk: {ptt_hint(self.settings.get('voice_ptt_key'))}")
        if value == "ptt" and ptt_note():
            say(ptt_note())

    def set_voice_effects(self, value: str) -> None:
        if value not in ("on", "off"):
            raise ValueError("use: settings voice effects on|off")
        self.change_settings(voice_effects=value == "on", voice_echo=value == "on", voice_noise=2 if value == "on" else 0)
        self.sync_settings()
        self.apply_voice_settings()
        say(f"voice effects {value}")

    def set_setting(self, name: str, value: str) -> None:
        if name != "notifications" or value not in ("on", "off"):
            raise ValueError("use: settings notifications on|off")
        self.change_settings(notifications=value == "on")
        self.sync_settings()
        say(f"notifications {value}")

    def delete_account(self) -> None:
        """Remove only this PC's encrypted account material after explicit confirmation."""
        self.require_login()
        if not self.name:
            raise ValueError("sign in first")
        confirmation = input(f"Type DELETE {self.name} to permanently remove this local Wire account: ").strip()
        if confirmation != f"DELETE {self.name}":
            say("account deletion cancelled")
            return
        users = load_users()
        users.pop(self.name.lower(), None)
        save_users(users)
        for path in HISTORY_DIR.glob(f"{self.name.lower()}--*.wire"):
            path.unlink(missing_ok=True)
        for path in HISTORY_DIR.glob(f"{self.name.lower()}--*.wire.unreadable-*"):
            path.unlink(missing_ok=True)
        for path in CONTACTS_DIR.glob(f"{self.name.lower()}.wire.unreadable-*"):
            path.unlink(missing_ok=True)
        self.contacts_path().unlink(missing_ok=True)
        say(f"deleted local account {self.name}; the username remains reserved on Wire")
        self.close()

    def read_history(self, peer_name: str) -> list[dict]:
        """Saved messages for display; an unreadable file is reported and shown as empty.

        Anything that saves afterwards must use history_for_writing."""
        try:
            return self.load_history(peer_name)
        except UnreadableFile:
            return []

    def load_history(self, peer_name: str) -> list[dict]:
        if not self.history_key:
            return []
        path = self.history_path(peer_name)
        plaintext = self.cached_history_plaintext(path)
        if plaintext is not None:
            return json.loads(plaintext.decode("utf-8"))
        records = self.read_encrypted_json(
            path, lambda value: isinstance(value, list), f"your saved messages with {safe_terminal_text(peer_name)}",
            if_damaged="Nothing was deleted. New messages go in a new file; the old one is kept next to it.",
            if_closed="The file was left alone. Until it opens again, new messages are shown but not being saved.")
        if records is None:
            return []
        self.remember_history_plaintext(path, json.dumps(records, separators=(",", ":")).encode("utf-8"))
        return records

    def history_for_writing(self, peer_name: str) -> list[dict]:
        """Records to build the next save on. Call with history_lock held.

        A damaged file is moved aside first, so the save cannot replace it. A
        file that merely cannot be opened (permissions, disk error) may be
        fine, so it stays put and UnreadableFile stops the save."""
        try:
            return self.load_history(peer_name)
        except UnreadableFile as exc:
            if not exc.damaged:
                raise
            try:
                exc.path.replace(exc.copy or aside_path(exc.path, None))
            except OSError:
                raise exc from None
            return []

    def cached_history_plaintext(self, path: Path) -> bytes | None:
        """Decrypted history we last read or wrote, if the file is unchanged.

        Every chat line used to re-read and re-decrypt the whole (up to 500
        message) history file.  The cache is keyed on the file's identity, so
        an edit by another process (or a restore) is picked up again."""
        cache = getattr(self, "_history_plain", None)
        entry = cache.get(path) if cache else None
        if entry is None:
            return None
        try:
            st = path.stat()
        except OSError:
            return None
        if entry[0] != (st.st_ino, st.st_mtime_ns, st.st_size) or entry[2] != self.history_key:
            return None
        return entry[1]

    def cached_history_parts(self, path: Path) -> list[bytes] | None:
        if self.cached_history_plaintext(path) is None:
            return None
        return self._history_plain[path][3]

    def remember_history_plaintext(self, path: Path, plaintext: bytes, parts: list[bytes] | None = None) -> None:
        try:
            st = path.stat()
        except OSError:
            return
        cache = self.__dict__.setdefault("_history_plain", {})
        cache[path] = ((st.st_ino, st.st_mtime_ns, st.st_size), plaintext, self.history_key, parts)

    def record_history(self, peer_name: str, sender: str, text: str, message_id: str | None = None, reply_to: str | None = None) -> str:
        if not self.history_key:
            return ""
        message_id = message_id or uuid.uuid4().hex
        record = {"id": message_id, "at": time.strftime("%Y-%m-%d %H:%M"), "from": sender, "text": text, "reply_to": reply_to, "reactions": []}
        with self.history_lock:
            path = self.history_path(peer_name)
            # The saved file is a compact JSON list, i.e. "[" + ",".join(each
            # record) + "]".  Keep the encoded records of the last write so a
            # new line costs one record encode instead of a full parse+encode.
            parts = self.cached_history_parts(path)
            if parts is None:
                try:
                    saved_records = self.history_for_writing(peer_name)
                except UnreadableFile:
                    return message_id  # shown, but not saved; the user has been told
                parts = [json.dumps(saved, separators=(",", ":")).encode("utf-8") for saved in saved_records]
            parts = parts[-499:] + [json.dumps(record, separators=(",", ":")).encode("utf-8")]
            plaintext = b"[" + b",".join(parts) + b"]"
            encrypted = Fernet(self.history_key).encrypt(plaintext)
            replace_private_bytes(path, encrypted)
            self.remember_history_plaintext(path, plaintext, parts)
        return message_id

    def save_history(self, peer_name: str, records: list[dict], changed: dict | None = None) -> None:
        self.require_login()
        if not self.history_key:
            raise ValueError("sign in first")
        path = self.history_path(peer_name)
        with self.history_lock:
            if self.cached_history_plaintext(path) is None:
                self.history_for_writing(peer_name)  # moves a damaged file aside
            records = records[-500:]
            parts = self.replaced_history_parts(path, records, changed)
            if parts is None:
                parts = [json.dumps(saved, separators=(",", ":")).encode("utf-8") for saved in records]
            plaintext = b"[" + b",".join(parts) + b"]"
            encrypted = Fernet(self.history_key).encrypt(plaintext)
            replace_private_bytes(path, encrypted)
            self.remember_history_plaintext(path, plaintext, parts)

    def update_history_record(self, peer_name: str, message_id: str, mutate) -> bool:
        """Apply `mutate(record) -> changed` to one history record by id.

        With a warm cache only that record is parsed and re-encoded; the
        other up-to-499 records are neither json-loaded nor re-dumped, and
        nothing is written when `mutate` reports no change.  Runs under
        history_lock so a concurrent chat line cannot be lost."""
        if not self.history_key:
            return False
        path = self.history_path(peer_name)
        with self.history_lock:
            parts = self.cached_history_parts(path)
            if parts is None:
                records = self.read_history(peer_name)
                if not records:
                    return False
                parts = [json.dumps(saved, separators=(",", ":")).encode("utf-8") for saved in records]
            prefix = b'{"id":' + json.dumps(message_id).encode("utf-8") + b","
            index = next((i for i, part in enumerate(parts) if part.startswith(prefix)), None)
            if index is None:
                return False
            target = json.loads(parts[index].decode("utf-8"))
            if not isinstance(target, dict) or target.get("id") != message_id or not mutate(target):
                return False
            parts = list(parts)
            parts[index] = json.dumps(target, separators=(",", ":")).encode("utf-8")
            plaintext = b"[" + b",".join(parts) + b"]"
            replace_private_bytes(path, Fernet(self.history_key).encrypt(plaintext))
            self.remember_history_plaintext(path, plaintext, parts)
            return True

    def replaced_history_parts(self, path: Path, records: list[dict], changed: dict | None) -> list[bytes] | None:
        """Cached encoded records with only `changed` re-encoded, or None.

        Edits, reactions and delivered/read receipts touch one record; the
        other up-to-499 encodings are reused when the cache still matches the
        file and the record at that index has the same id."""
        if changed is None:
            return None
        parts = self.cached_history_parts(path)
        if parts is None or len(parts) != len(records):
            return None
        index = next((i for i, saved in enumerate(records) if saved is changed), None)
        if index is None or not isinstance(changed.get("id"), str):
            return None
        if not parts[index].startswith(b'{"id":' + json.dumps(changed["id"]).encode("utf-8") + b","):
            return None
        parts = list(parts)
        parts[index] = json.dumps(changed, separators=(",", ":")).encode("utf-8")
        return parts

    def matching_message(self, peer_name: str, prefix: str, own_only: bool = False) -> tuple[list[dict], dict]:
        records = self.read_history(peer_name)
        candidates = [record for record in records if isinstance(record.get("id"), str) and record["id"].startswith(prefix.lower())]
        if own_only:
            candidates = [record for record in candidates if record.get("from") == self.name]
        if len(candidates) != 1:
            raise ValueError("message code did not match exactly one saved message")
        return records, candidates[0]

    def render_record(self, record: dict, show_id: bool = False) -> str:
        text = "[deleted]" if record.get("deleted") else safe_terminal_text(record.get("text", ""))
        suffix = f"  ({record.get('id', '')[:6]})" if show_id and record.get("id") else ""
        if record.get("reply_to"):
            suffix += f"  reply:{str(record['reply_to'])[:6]}"
        if record.get("edited"):
            suffix += "  edited"
        if record.get("read"):
            suffix += "  read"
        elif record.get("delivered"):
            suffix += "  delivered"
        reactions = record.get("reactions", [])
        if reactions:
            suffix += "  " + " ".join(safe_terminal_text(item) for item in reactions[:12])
        return f"{safe_terminal_text(record.get('from', '?'))} > {text}{suffix}"

    def show_history(self, peer_name: str, show_ids: bool = False) -> None:
        records = self.read_history(peer_name)
        if not records:
            return
        say("-- earlier messages --")
        for record in records[-30:]:
            say(self.render_record(record, show_id=show_ids))
        say("-- end earlier messages --")

    def search_history(self, query: str) -> None:
        """Search locally decrypted history; this never contacts the directory."""
        self.require_login()
        query = query.strip().casefold()
        if not query:
            raise ValueError("use: /search <words>")
        found = 0
        for path in HISTORY_DIR.glob(f"{self.name.lower()}--*.wire"):
            peer_name = path.stem.split("--", 1)[-1]
            for record in self.read_history(peer_name):
                text = str(record.get("text", ""))
                if query in text.casefold():
                    say(f"[{peer_name}] {record.get('at', '?')} {record.get('from', '?')} > {text}")
                    found += 1
                    if found >= 100:
                        say("search stopped at 100 results")
                        return
        if not found:
            say("no saved messages match")

    def send_message(self, peer: Peer, text: str, reply_to: str | None = None) -> None:
        if not text:
            raise ValueError("message cannot be empty")
        if len(text) > MAX_MESSAGE_CHARS:
            raise ValueError(f"message is too long ({MAX_MESSAGE_CHARS} character maximum)")
        message_id = uuid.uuid4().hex
        peer.send(text, message_id, reply_to)
        self.record_history(peer.name, self.name or "me", text, message_id, reply_to)

    def send_typing(self) -> None:
        peer = self.peers.get(self.room or "")
        now = time.monotonic()
        if peer and now - self.last_typing_sent >= 2:
            peer.send_control({"kind": "typing"})
            self.last_typing_sent = now

    def typing_label(self) -> str:
        """Return the transient prompt status without adding a chat message."""
        now = time.monotonic()
        names = [name for name, expires in self.typing_until.items() if expires > now]
        label = f" {names[0]} is typing..." if names else ""
        hub = getattr(self, "voice_hub", None)
        if hub:
            engine = hub.engine
            speaking = engine.speaking_names() + (["you"] if engine.local_speaking else [])
            state = " [muted]" if engine.muted else ""
            state += " [deafened]" if engine.deafened else ""
            voice = f" voice: {', '.join(speaking)} speaking" if speaking else " voice: connected"
            label = (label + "  |" if label else "") + voice + state
        return label

    def refresh_typing_status(self) -> None:
        if self.typing_notifier:
            try:
                self.typing_notifier()
            except Exception:
                pass

    def reply_message(self, peer: Peer, prefix: str, text: str) -> None:
        _, target = self.matching_message(peer.name, prefix)
        self.send_message(peer, text, str(target["id"]))

    def edit_message(self, peer: Peer, prefix: str, text: str) -> None:
        if not text:
            raise ValueError("message cannot be empty")
        if len(text) > MAX_MESSAGE_CHARS:
            raise ValueError(f"message is too long ({MAX_MESSAGE_CHARS} character maximum)")
        records, target = self.matching_message(peer.name, prefix, own_only=True)
        if target.get("deleted"):
            raise ValueError("cannot edit a deleted message")
        target["text"], target["edited"] = text, True
        self.save_history(peer.name, records, target)
        peer.send_control({"kind": "message_edit", "id": target["id"], "text": text})
        say(f"edited message {target['id'][:6]}")

    def delete_message(self, peer: Peer, prefix: str) -> None:
        records, target = self.matching_message(peer.name, prefix, own_only=True)
        target["deleted"], target["text"] = True, ""
        self.save_history(peer.name, records, target)
        peer.send_control({"kind": "message_delete", "id": target["id"]})
        say(f"deleted message {target['id'][:6]}")

    def react_message(self, peer: Peer, prefix: str, reaction: str) -> None:
        if not reaction or len(reaction) > 24:
            raise ValueError("reaction must be 1-24 characters")
        records, target = self.matching_message(peer.name, prefix)
        token = f"{self.name}:{reaction}"
        reactions = [item for item in target.get("reactions", []) if not str(item).startswith(f"{self.name}:")]
        reactions.append(token); target["reactions"] = reactions
        self.save_history(peer.name, records, target)
        peer.send_control({"kind": "message_react", "id": target["id"], "reaction": reaction})

    @staticmethod
    def file_digest(path: Path) -> str:
        digest = hashlib.sha256()
        with path.open("rb") as handle:
            while chunk := handle.read(1024 * 1024):
                digest.update(chunk)
        return digest.hexdigest()

    @staticmethod
    def transfer_status(label: str, name: str, completed: int, total: int, started: float) -> None:
        elapsed = max(time.monotonic() - started, 0.001)
        rate = completed / elapsed
        percent = (completed / total * 100) if total else 100
        remaining = max(total - completed, 0)
        eta = int(remaining / rate) if rate else 0
        minutes, seconds = divmod(eta, 60)
        say(f"{label} {name}: {percent:5.1f}%  {completed / 1024 / 1024:.1f}/{total / 1024 / 1024:.1f} MB  {rate / 1024 / 1024:.1f} MB/s  ETA {minutes}:{seconds:02d}")

    @staticmethod
    def zip_contents(path: Path) -> list[str]:
        """Return a display-only ZIP listing; never extract or run its contents."""
        if path.suffix.lower() != ".zip":
            return []
        try:
            with zipfile.ZipFile(path) as archive:
                names = [entry.filename for entry in archive.infolist() if not entry.is_dir()]
            return names[:50]
        except (OSError, zipfile.BadZipFile):
            return ["[Could not read ZIP contents]"]

    @staticmethod
    def package_folder(folder: Path) -> Path:
        """Create one temporary ZIP so a folder can travel as a single verified file."""
        TRANSFER_TEMP_DIR.mkdir(parents=True, exist_ok=True)
        archive = TRANSFER_TEMP_DIR / f"{folder.name}-{uuid.uuid4().hex[:8]}.zip"
        try:
            with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, allowZip64=True) as output:
                for root, directories, files in os.walk(folder, followlinks=False):
                    root_path = Path(root)
                    directories[:] = [item for item in directories if not (root_path / item).is_symlink()]
                    for filename in files:
                        source = root_path / filename
                        if source.is_symlink():
                            continue
                        output.write(source, Path(folder.name) / source.relative_to(folder))
        except Exception:
            archive.unlink(missing_ok=True)
            raise
        return archive

    def send_file(self, peer: Peer, value: str) -> None:
        path = Path(value.strip().strip('"')).expanduser()
        cleanup = False
        if path.is_dir():
            original = path
            path = self.package_folder(path)
            cleanup = True
            say(f"packing folder: {original.name}")
        if not path.is_file():
            raise ValueError("choose a file to send")
        size = path.stat().st_size
        if size > MAX_FILE_BYTES:
            if cleanup:
                path.unlink(missing_ok=True)
            raise ValueError("files must be 2 GB or smaller")
        file_id = uuid.uuid4().hex
        token = os.urandom(32).hex()
        offer = {
            "id": file_id, "token": token, "name": path.name, "size": size,
            "sha256": self.file_digest(path), "contents": self.zip_contents(path),
        }
        self.outgoing_files[file_id] = {"path": path, "offer": offer, "peer": peer, "cleanup": cleanup}
        try:
            # The offer travels end-to-end encrypted over the peer-to-peer room.
            peer.send_control({"kind": "file_offer", "offer": offer})
        except Exception:
            self.outgoing_files.pop(file_id, None)
            if cleanup:
                path.unlink(missing_ok=True)
            raise
        say(f"file offer sent: {path.name} (waiting for them to accept)")

    def relay_send_file_worker(self, file_id: str, offset: int = 0) -> None:
        state = self.outgoing_files.get(file_id)
        if not state:
            return
        peer, offer, path = state["peer"], state["offer"], state["path"]
        try:
            peer.send_file_frame({"kind": "start", "id": file_id, "name": offer["name"], "size": offer["size"], "sha256": offer["sha256"], "offset": offset})
            sent, started, last_status = offset, time.monotonic(), 0.0
            with path.open("rb") as handle:
                handle.seek(offset)
                while chunk := handle.read(P2P_FILE_CHUNK_BYTES):
                    # The data channel applies backpressure (bufferedAmount),
                    # so a large file never queues up in memory.
                    peer.send_file_chunk(file_id, sent, chunk)
                    sent += len(chunk)
                    if time.monotonic() - last_status >= 0.5:
                        self.transfer_status("uploading", path.name, sent, offer["size"], started)
                        last_status = time.monotonic()
            peer.send_file_frame({"kind": "end", "id": file_id, "size": sent})
        except Exception as exc:
            if isinstance(exc, (ConnectionError, OSError)):
                # The receiver keeps its partial file; /file resume continues.
                say(f"upload interrupted; waiting for {peer.name} to resume {path.name}")
                return
            # Tell the receiver to discard the partial file when possible;
            # otherwise it would wait forever for a checksum that cannot pass.
            try:
                peer.send_control({"kind": "file_relay_abort", "id": file_id})
            except (OSError, ConnectionError):
                pass
            say(f"file transfer stopped: {exc}")
            self.outgoing_files.pop(file_id, None)
            if state.get("cleanup"):
                path.unlink(missing_ok=True)

    def answer_file_offer(self, code: str, accept: bool) -> None:
        matches = [key for key in self.pending_files if key.startswith(code.lower())]
        if len(matches) != 1:
            raise ValueError("no pending file with that code")
        file_id = matches[0]
        if not valid_transfer_id(file_id):
            raise ValueError("invalid file transfer code")
        state = self.pending_files[file_id]
        sender, offer = state.get("from"), state.get("offer")
        peer = self.peers.get(str(sender).lower())
        if not peer or not isinstance(offer, dict):
            raise ValueError("open a room with that person before accepting their file")
        self.pending_files.pop(file_id, None)
        if not accept:
            peer.send_control({"kind": "file_relay_decline", "id": file_id})
            say("file declined; nothing was downloaded")
            return
        name, size, expected_hash = Path(str(offer.get("name", ""))).name, offer.get("size"), offer.get("sha256")
        if not name or not valid_transfer_id(file_id) or not isinstance(size, int) or not 0 <= size <= MAX_FILE_BYTES or not isinstance(expected_hash, str) or not re.fullmatch(r"[0-9a-f]{64}", expected_hash):
            raise ValueError("invalid file offer")
        files_dir = DOWNLOADS_DIR / "Files"
        files_dir.mkdir(parents=True, exist_ok=True)
        target = files_dir / name
        stem, suffix, number = target.stem, target.suffix, 2
        while target.exists():
            target = files_dir / f"{stem} ({number}){suffix}"
            number += 1
        temp = files_dir / f".{name}.{file_id}.part"
        temp.unlink(missing_ok=True)
        self.incoming_files[file_id] = {"peer": peer, "offer": offer, "path": target, "temp": temp, "written": 0, "hasher": hashlib.sha256(), "started": time.monotonic(), "last_status": 0.0, "p2p": peer.sock is not None}
        peer.send_control({"kind": "file_relay_accept", "id": file_id})
        say("accepting encrypted file transfer...")

    def handle_file_bin(self, peer: Peer, packet: dict) -> None:
        """Binary file chunk (see BINARY_FRAME_FLAG): same checks as JSON chunks."""
        plain = peer.aead.decrypt(unb64(packet["nonce"]), packet["blob"], FILE_BIN_AD)
        header_len = struct.unpack_from("!H", plain)[0]
        frame = json.loads(plain[2:2 + header_len].decode("utf-8"))
        if not isinstance(frame, dict) or frame.get("kind") != "chunk":
            return
        # memoryview: no 128 KB copy of the chunk out of the plaintext.
        self.handle_file_relay(peer, packet, frame, memoryview(plain)[2 + header_len:])

    def handle_file_relay(self, peer: Peer, packet: dict, frame: Optional[dict] = None,
                          chunk_bytes: Optional[bytes] = None) -> None:
        """Receive a bounded, end-to-end encrypted file stream via the relay."""
        if frame is None:
            frame = json.loads(peer.aead.decrypt(unb64(packet["nonce"]), unb64(packet["data"]), b"wire-v1-file-relay").decode("utf-8"))
        file_id, kind = frame.get("id"), frame.get("kind")
        state = self.incoming_files.get(file_id) if isinstance(file_id, str) else None
        if not state or state["peer"] is not peer:
            return
        offer = state["offer"]
        try:
            if kind == "start":
                if frame.get("name") != offer["name"] or frame.get("size") != offer["size"] or frame.get("sha256") != offer["sha256"]:
                    raise ValueError("sender changed the file offer")
                if frame.get("offset", 0) != state["written"]:
                    raise ValueError("sender resumed at the wrong place")
                if state["written"] == 0:
                    state["temp"].write_bytes(b"")
            elif kind == "chunk":
                chunk = chunk_bytes if chunk_bytes is not None else unb64(frame.get("data", ""))
                if not chunk or len(chunk) > P2P_FILE_CHUNK_BYTES or state["written"] + len(chunk) > offer["size"]:
                    raise ValueError("invalid file chunk")
                if frame.get("offset") != state["written"]:
                    raise ValueError("invalid file chunk")
                chunk_hash = frame.get("sha256")
                if not (isinstance(chunk_hash, str) and hmac.compare_digest(hashlib.sha256(chunk).hexdigest(), chunk_hash)):
                    raise ValueError("file chunk failed verification")
                # One append handle per transfer instead of open/close per
                # 128 KB chunk (~17 us of ~300 us per chunk).
                handle = state.get("handle")
                if handle is None:
                    handle = state["handle"] = state["temp"].open("ab")
                handle.write(chunk)
                state["hasher"].update(chunk)
                state["written"] += len(chunk)
                if time.monotonic() - state["last_status"] >= 0.5:
                    self.transfer_status("downloading", offer["name"], state["written"], offer["size"], state["started"])
                    state["last_status"] = time.monotonic()
            elif kind == "end":
                if frame.get("size") != state["written"] or state["written"] != offer["size"] or not hmac.compare_digest(state["hasher"].hexdigest(), offer["sha256"]):
                    raise ValueError("file failed verification")
                close_incoming_handle(state)
                state["temp"].replace(state["path"])
                self.incoming_files.pop(file_id, None)
                peer.send_control({"kind": "file_relay_complete", "id": file_id})
                say(f"\nfile received and verified: {state['path']}")
                toast(f"file received from {peer.name}: {offer['name']}")
                if state["path"].suffix.lower() in VIDEO_EXTENSIONS:
                    say(f"video received. Type /preview \"{state['path']}\" to watch its first 5 seconds.")
                restart_blank_prompt_after_background_output()
        except Exception as exc:
            self.incoming_files.pop(file_id, None)
            close_incoming_handle(state)
            state["temp"].unlink(missing_ok=True)
            say(f"file transfer failed: {exc}")

    def stop_incoming_file(self, peer: Peer, file_id: str) -> None:
        """Discard an explicitly aborted partial relay file."""
        state = self.incoming_files.get(file_id)
        if not state or state.get("peer") is not peer:
            return
        self.incoming_files.pop(file_id, None)
        close_incoming_handle(state)
        state["temp"].unlink(missing_ok=True)
        say(f"file transfer stopped by {peer.name}")

    def resume_file(self, code: str) -> None:
        matches = [key for key in self.paused_files if key.startswith(code.lower())]
        if len(matches) != 1:
            raise ValueError("no paused transfer with that code")
        state = self.paused_files[matches[0]]
        self.resume_p2p_file(matches[0], state)

    def resume_p2p_file(self, file_id: str, state: dict) -> None:
        peer = self.peers.get(state["peer_name"].lower())
        if not peer or not peer.sock:
            raise ValueError("open a room with that person before accepting their file")
        temp = state["temp"]
        hasher, written = hashlib.sha256(), 0
        if temp.exists():
            with temp.open("rb") as handle:
                while chunk := handle.read(1024 * 1024):
                    hasher.update(chunk)
                    written += len(chunk)
        if written > state["offer"]["size"]:
            temp.unlink(missing_ok=True)
            hasher, written = hashlib.sha256(), 0
        self.paused_files.pop(file_id, None)
        self.incoming_files[file_id] = {"peer": peer, "offer": state["offer"], "path": state["target"], "temp": temp,
                                        "written": written, "hasher": hasher, "started": time.monotonic(),
                                        "last_status": 0.0, "p2p": True}
        peer.send_control({"kind": "file_relay_accept", "id": file_id, "offset": written})
        say("resuming encrypted file transfer...")

    def preview_video(self, value: str) -> None:
        path = Path(value.strip().strip('"')).expanduser()
        if not path.is_file() or path.suffix.lower() not in VIDEO_EXTENSIONS:
            raise ValueError("choose an MP4, MKV, WEBM, AVI, MOV, or M4V video")
        player = shutil.which("ffplay.exe") or shutil.which("ffplay")
        if not player:
            raise ValueError("video preview needs FFmpeg; install FFmpeg and restart Wire")
        subprocess.Popen([player, "-t", "5", "-autoexit", "-window_title", f"Wire preview - {path.name}", str(path)],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        say(f"playing the first 5 seconds of {path.name}")

    def start_share(self, peer: Peer, options: Optional[dict] = None) -> None:
        options = options or {}
        if os.name != "nt" and os.environ.get("WAYLAND_DISPLAY") and not wayland_capture_available():
            raise ValueError("Wayland screen sharing needs wf-recorder (wlroots/Hyprland/Sway); install it and try again")
        if any(sid not in self.viewing_shares for sid in self.webrtc_shares):
            raise ValueError("you are already sharing a screen")
        share_id = uuid.uuid4().hex
        resolution = options.get("res") or STREAM_RESOLUTIONS[self.settings["stream_resolution"]]
        fps = options.get("fps") or STREAM_FPS[self.settings["stream_fps"]]
        # Automatic quality is the default; an explicit --res/--fps overrides it.
        quality = options.get("quality") or ("manual" if "res" in options or "fps" in options
                                             else "auto" if self.settings["stream_profile"] == "auto" else "manual")
        monitor = options.get("monitor") or self.settings["stream_monitor"]
        system_audio = options.get("audio", self.settings["stream_system_audio"])
        if "window" in options:
            window_name = options["window"]
        elif "monitor" in options:
            window_name = None
        else:
            window_name = self.settings.get("stream_window") if self.settings.get("stream_source") == "window" else None
        handles = self.share_window_handles() if window_name else {}
        window_hwnd = handles.get(window_name) if window_name else None
        if window_name and window_hwnd is None:
            raise ValueError("the selected share window is no longer open; see /share windows")
        if os.name != "nt":
            window_hwnd = None  # Linux capture looks the window up by title
        if self.settings.get("stream_source") == "window" and not window_name and "monitor" not in options:
            raise ValueError("choose an application window in /setting before sharing")
        media = WebRTCShare(lambda _: None, lambda _: None, lambda state: self.own_share_state(share_id, state), *resolution, fps, monitor, self.settings["stream_codec"], STREAM_BITRATES[self.settings["stream_bitrate"]] * 1_000_000, self.settings["stream_hardware"], quality == "auto", system_audio, window_name, window_hwnd)
        self.webrtc_shares[share_id] = media
        self.share_peers[share_id] = peer.name
        try:
            offer = media.call(media.offer()).result(timeout=35); offer["id"] = share_id
            # SDP and ICE candidates stay inside the existing end-to-end
            # encrypted room instead of being readable by the directory.
            peer.send_control({"kind": "webrtc_offer", "id": share_id, "offer": offer})
        except Exception:
            self.webrtc_shares.pop(share_id, None); self.share_peers.pop(share_id, None); media.close()
            raise
        say(f"WebRTC screen-share offer sent to {peer.name}; waiting for them to accept")

    def own_share_state(self, share_id: str, state: str) -> None:
        say(f"screen share: {state}")
        if state in ("closed", "failed") and share_id in self.webrtc_shares:
            # Their side vanished: without this the next /share said "already sharing". Not on this
            # thread, it is the one that closes the connection.
            self.start_worker(self.stop_share_id, share_id)

    def drop_unanswered_shares(self, peer: Peer) -> None:
        """The room is gone, and with it an offer nobody accepted yet."""
        for share_id, media in list(self.webrtc_shares.items()):
            if share_id not in self.viewing_shares and media.stats.state == "new" \
                    and str(self.share_peers.get(share_id, "")).lower() == peer.name.lower():
                self.stop_share_id(share_id)
                say("screen share offer withdrawn: the connection was lost")

    def stop_screen_share(self) -> None:
        """End your own share or its unanswered offer. Without one, stop watching theirs."""
        own = [share_id for share_id in list(self.webrtc_shares) if share_id not in self.viewing_shares]
        targets = own or list(self.webrtc_shares)
        if not targets:
            say("no screen share is active")
            return
        for share_id in targets:
            peer = self.peers.get(str(self.share_peers.get(share_id, "")).lower())
            if peer:
                try: peer.send_control({"kind": "webrtc_stop", "id": share_id})
                except (OSError, ConnectionError): pass
            self.stop_share_id(share_id)
        watching = any(share_id in self.viewing_shares for share_id in self.webrtc_shares)
        say("screen share stopped" + ("; you are still watching theirs (/share stop again closes it)" if own and watching else ""))

    def answer_share_offer(self, code: str, accept: bool) -> None:
        matches = [key for key in self.pending_shares if key.startswith(code.lower())]
        if len(matches) != 1:
            raise ValueError("no pending screen share with that code")
        share_id = matches[0]
        if accept and screen_viewer_process is _DEFAULT_SCREEN_VIEWER and screen_viewer_backend() is None:
            raise ValueError("cannot show screen shares: install pygame-ce (pip install pygame-ce) or Tk (e.g. pacman -S tk)")
        state = self.pending_shares[share_id]
        if accept and str(state["from"]).lower() not in self.peers:
            raise ValueError("open a room with that person before accepting their screen share")
        self.pending_shares.pop(share_id)
        if not accept:
            peer = self.peers.get(str(state["from"]).lower())
            if peer:
                try: peer.send_control({"kind": "webrtc_decline", "id": share_id})
                except (OSError, ConnectionError): pass
            say("screen share declined")
            return
        peer = self.peers.get(str(state["from"]).lower())
        if not peer:
            raise ValueError("the room with that person has just closed")
        self.start_worker(self.webrtc_viewer, peer, state)
        say("opening encrypted screen-share viewer...")

    def webrtc_viewer(self, peer: Peer, state: dict) -> None:
        offer, share_id = state["offer"], state["offer"]["id"]
        frames = mp.Queue(maxsize=1)
        def on_frame(frame: np.ndarray) -> None:
            try:
                while frames.full(): frames.get_nowait()
                frames.put_nowait(frame)
            except (queue.Empty, ValueError): pass
        stream_ended = threading.Event()
        def on_state(status: str) -> None:
            say(f"screen share: {status}")
            if status in ("closed", "failed", "stream ended"): stream_ended.set()
        media = WebRTCShare(lambda _: None, on_frame, on_state, *(offer.get("resolution") or [1280, 720]), int(offer.get("fps", 30)), codec=offer.get("codec", "auto"))
        self.viewing_shares.add(share_id)
        self.webrtc_shares[share_id] = media
        self.share_peers[share_id] = peer.name
        try:
            answer = media.call(media.answer(offer)).result(timeout=35)
            # Relay the answer end-to-end so the deployed directory never sees SDP
            # and older directories do not need a protocol upgrade.
            peer.send_control({"kind": "webrtc_answer", "id": share_id, "answer": answer})
            viewer_stop = mp.Event()
            viewer = mp.Process(target=screen_viewer_process, args=(frames, f"Wire screen share - {peer.name}", viewer_stop), daemon=True)
            self.share_viewers[share_id] = viewer
            self.share_viewer_stops[share_id] = viewer_stop
            viewer.start()
            while viewer.is_alive() and not stream_ended.wait(0.2): pass
            viewer_stop.set()
            if viewer.is_alive(): viewer.join(timeout=3)
            if viewer.is_alive(): viewer.terminate()
        except Exception as exc:
            say(f"screen share failed: {exc}")
            report_background_failure("screen share", exc)
        finally:
            self.viewing_shares.discard(share_id)
            self.share_viewers.pop(share_id, None)
            self.share_viewer_stops.pop(share_id, None)
            self.share_peers.pop(share_id, None)
            self.webrtc_shares.pop(share_id, media).close()

    def stop_share_id(self, share_id: str, remote: bool = False) -> None:
        media = self.webrtc_shares.pop(share_id, None)
        self.share_peers.pop(share_id, None)
        viewer = self.share_viewers.pop(share_id, None)
        viewer_stop = self.share_viewer_stops.pop(share_id, None)
        if viewer_stop:
            viewer_stop.set()
        if viewer and viewer.is_alive():
            viewer.join(timeout=3)
        if viewer and viewer.is_alive():
            viewer.terminate(); viewer.join(timeout=2)
        if media:
            media.close()
        if remote:
            say("screen share ended by the other person")

    def preview_image(self, path: Path) -> None:
        Image = _pil_image()
        try:
            with Image.open(path) as probe:
                if probe.format not in {"PNG", "JPEG", "GIF", "BMP", "WEBP"}:
                    raise ValueError("unsupported image contents")
                probe.verify()
            if path.suffix.lower() == ".gif":
                say(f"GIF received: {path.name}")
                # GIFs arrive through the normal /send image flow. Play one
                # compact loop without asking the recipient for another
                # command or opening an external image window.
                self.start_worker(self.preview_gif, str(path))
                return
            # CMD's ANSI/color support is inconsistent and the old text card
            # could become mojibake or a wall of # characters. On Windows use
            # the user's normal image viewer, which keeps the chat readable.
            if os.name == "nt":
                os.startfile(path)
                say(f"opened image: {path.name}")
                return
            with Image.open(path) as image:
                image = image.convert("RGB")
                if os.environ.get("WT_SESSION"):
                    self.preview_sixel(image)
                    return
                # This stays a chat-sized card instead of taking over the terminal.
                # Two characters per pixel preserve normal image proportions in CMD.
                max_width, max_height = 48, 36
                image.thumbnail((max_width, max_height), Image.Resampling.LANCZOS)
                pixels = image.load()
                card_width = image.width * 2
                say("  ┌" + "─" * card_width + "┐")
                for y in range(0, image.height, 2):
                    row = []
                    for x in range(image.width):
                        top = pixels[x, y]
                        bottom = pixels[x, min(y + 1, image.height - 1)]
                        row.append(f"\x1b[38;2;{top[0]};{top[1]};{top[2]}m\x1b[48;2;{bottom[0]};{bottom[1]};{bottom[2]}m##")
                    say("  │" + "".join(row) + "\x1b[0m│")
                say("  └" + "─" * card_width + "┘")
        except Exception:
            say("[image preview unavailable]")

    @staticmethod
    def gif_frame_text(image: Image.Image, name: str) -> tuple[str, int]:
        """Compact true-colour terminal frame; standard consoles lack GIF image APIs."""
        Image = _pil_image()
        from PIL import ImageSequence
        image = image.convert("RGB")
        image.thumbnail((36, 18), Image.Resampling.LANCZOS)
        pixels = image.load()
        lines = [f"GIF: {name}  (one loop; Ctrl+C stops)"]
        for y in range(0, image.height, 2):
            row = []
            for x in range(image.width):
                top = pixels[x, y]
                bottom = pixels[x, min(y + 1, image.height - 1)]
                row.append(f"\x1b[38;2;{top[0]};{top[1]};{top[2]}m\x1b[48;2;{bottom[0]};{bottom[1]};{bottom[2]}m▀")
            lines.append("".join(row) + "\x1b[0m")
        return "\n".join(lines), len(lines)

    def preview_gif(self, value: str) -> None:
        Image = _pil_image()
        from PIL import ImageSequence
        path = Path(value.strip().strip('"')).expanduser()
        if not path.is_file() or path.suffix.lower() != ".gif":
            raise ValueError("choose a GIF file")
        try:
            with Image.open(path) as source:
                if not getattr(source, "is_animated", False):
                    raise ValueError("that GIF has only one frame")
                previous_lines = 0
                print("\x1b[?25l", end="", flush=True)
                try:
                    for index, frame in enumerate(ImageSequence.Iterator(source)):
                        if index >= 60:
                            break
                        text, line_count = self.gif_frame_text(frame.copy(), path.name)
                        if previous_lines:
                            print(f"\x1b[{previous_lines}F", end="")
                        print(text, flush=True)
                        previous_lines = line_count
                        time.sleep(min(0.15, max(0.04, frame.info.get("duration", 100) / 1000)))
                finally:
                    print("\x1b[0m\x1b[?25h", flush=True)
        except (OSError, ValueError) as exc:
            raise ValueError(f"could not play GIF: {exc}") from exc

    @staticmethod
    def sixel_rle(values: str) -> str:
        """Compress repeated SIXEL pixels so photos do not flood the terminal stream."""
        if not values:
            return ""
        result, start = [], 0
        while start < len(values):
            end = start + 1
            while end < len(values) and values[end] == values[start]:
                end += 1
            count = end - start
            result.append((f"!{count}" if count > 3 else "" ) + values[start] * (1 if count > 3 else count))
            start = end
        return "".join(result)

    def preview_sixel(self, image: Image.Image) -> None:
        """Render a real bitmap in modern Windows Terminal, limited to a chat card."""
        Image = _pil_image()
        image.thumbnail((480, 360), Image.Resampling.LANCZOS)
        indexed = image.convert("P", palette=Image.Palette.ADAPTIVE, colors=128)
        width, height = indexed.size
        palette = indexed.getpalette() or []
        pixels = list(indexed.getdata())
        used = sorted(set(pixels))
        output = [f"\x1bPq\"1;1;{width};{height}"]
        for color in used:
            base = color * 3
            red, green, blue = palette[base:base + 3]
            output.append(f"#{color};2;{round(red * 100 / 255)};{round(green * 100 / 255)};{round(blue * 100 / 255)}")
        for top in range(0, height, 6):
            colors = sorted({pixels[y * width + x] for y in range(top, min(top + 6, height)) for x in range(width)})
            for color in colors:
                band = []
                for x in range(width):
                    value = 0
                    for bit in range(6):
                        y = top + bit
                        if y < height and pixels[y * width + x] == color:
                            value |= 1 << bit
                    band.append(chr(63 + value))
                output.append(f"#{color}" + self.sixel_rle("".join(band)))
            if top + 6 < height:
                output.append("-")
        output.append("\x1b\\")
        say("".join(output))

    @staticmethod
    def webp_copy(path: Path) -> Optional[Path]:
        """Re-encode a large still image to WebP when that is clearly smaller."""
        Image = _pil_image()
        if path.suffix.lower() in (".gif", ".webp") or path.stat().st_size < WEBP_MIN_BYTES:
            return None
        TRANSFER_TEMP_DIR.mkdir(parents=True, exist_ok=True)
        target = TRANSFER_TEMP_DIR / f"{path.stem}-{uuid.uuid4().hex[:8]}.webp"
        try:
            with Image.open(path) as image:
                image.load()
                lossless = path.suffix.lower() in (".png", ".bmp")
                image.save(target, "WEBP", lossless=lossless, quality=90 if not lossless else 80, method=4)
            if target.stat().st_size <= path.stat().st_size * 0.9:
                return target
        except Exception:
            pass
        target.unlink(missing_ok=True)
        return None

    def send_image(self, peer: Peer, value: str, original: bool = False) -> None:
        path = Path(value.strip().strip('"')).expanduser()
        if not path.is_file() or path.suffix.lower() not in IMAGE_EXTENSIONS:
            raise ValueError("choose a PNG, JPG, GIF, BMP, or WEBP image")
        name = path.name
        converted = None if original else self.webp_copy(path)
        if converted:
            path, name = converted, f"{Path(name).stem}.webp"
        size = path.stat().st_size
        if size > MAX_IMAGE_BYTES:
            raise ValueError("images must be 20 MB or smaller")
        image_id = uuid.uuid4().hex
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        self.outgoing_images[image_id] = {"path": path, "name": name, "size": size, "sha256": digest}
        peer.send_image_frame({"kind": "offer", "id": image_id, "name": name, "size": size, "sha256": digest})
        say(f"image offer sent: {name} (waiting for them to accept)")

    def send_attachment(self, peer: Peer, value: str) -> None:
        """Use one send command: image flow for images, file flow for everything else."""
        original = False
        if value.strip().startswith("--original"):
            original, value = True, value.strip()[len("--original"):].strip()
        path = Path(value.strip().strip('"')).expanduser()
        if not path.exists():
            raise ValueError(f"file or folder not found: {path}")
        if path.is_file() and path.suffix.lower() in IMAGE_EXTENSIONS:
            self.send_image(peer, value, original)
        else:
            self.send_file(peer, value)

    def transfer_image(self, peer: Peer, image_id: str) -> None:
        state = self.outgoing_images.pop(image_id, None)
        if not state:
            return
        path = state["path"]
        try:
            peer.send_image_frame({"kind": "start", "id": image_id, "name": state["name"], "size": state["size"], "sha256": state["sha256"]})
            with path.open("rb") as handle:
                index = 0
                while chunk := handle.read(IMAGE_CHUNK_BYTES):
                    peer.send_image_frame({"kind": "chunk", "id": image_id, "index": index, "data": b64(chunk)})
                    index += 1
            peer.send_image_frame({"kind": "end", "id": image_id})
            if path.parent == TRANSFER_TEMP_DIR:
                path.unlink(missing_ok=True)
            say(f"sent image: {state['name']}")
            # The recipient previews the received image. Do not open another
            # copy on the sender, especially when both Wire accounts happen
            # to be running on the same computer.
        except Exception as exc:
            try:
                peer.send_control({"kind": "image_abort", "id": image_id})
            except (OSError, ConnectionError):
                pass
            say(f"image transfer stopped: {exc}")

    def answer_image_offer(self, peer: Peer, image_id: str, accept: bool) -> None:
        matches = [key for key in self.pending_images if key.startswith(image_id.lower())]
        if len(matches) != 1:
            raise ValueError("no pending image with that code")
        image_id = matches[0]
        offer = self.pending_images.get(image_id)
        if not offer:
            raise ValueError("no pending image with that code")
        peer.send_image_frame({"kind": "accept" if accept else "decline", "id": image_id})
        if not accept:
            self.pending_images.pop(image_id, None)
        say("image accepted" if accept else "image declined")

    def handle_image(self, peer: Peer, packet: dict) -> None:
        raw = peer.aead.decrypt(unb64(packet["nonce"]), unb64(packet["data"]), b"wire-v1-image")
        frame = json.loads(raw.decode("utf-8"))
        image_id = frame.get("id", "")
        if not valid_transfer_id(image_id):
            return
        kind = frame.get("kind")
        if kind == "offer":
            name = Path(str(frame.get("name", "image"))).name
            size = frame.get("size")
            digest = frame.get("sha256")
            if (Path(name).suffix.lower() not in IMAGE_EXTENSIONS or not isinstance(size, int)
                    or not 0 <= size <= MAX_IMAGE_BYTES or not isinstance(digest, str)
                    or not re.fullmatch(r"[0-9a-f]{64}", digest)):
                return
            self.pending_images[image_id] = {"name": name, "size": size, "sha256": digest}
            say(f"\n{peer.name} wants to send {name} ({size // 1024} KB). Type /image accept {image_id[:6]} or /image decline {image_id[:6]}")
        elif kind == "accept":
            self.start_worker(self.transfer_image, peer, image_id)
        elif kind == "decline":
            self.outgoing_images.pop(image_id, None)
            say("image offer declined")
        elif kind == "start":
            offer = self.pending_images.pop(image_id, None)
            if not offer:
                return
            name = Path(str(frame.get("name", "image"))).name
            size = frame.get("size")
            if name != offer["name"] or size != offer["size"] or frame.get("sha256") != offer["sha256"]:
                return
            DOWNLOADS_DIR.mkdir(parents=True, exist_ok=True)
            target = DOWNLOADS_DIR / name
            stem, suffix, number = target.stem, target.suffix, 2
            while target.exists():
                target = DOWNLOADS_DIR / f"{stem} ({number}){suffix}"
                number += 1
            temp = target.parent / f".{target.name}.{image_id}.part"
            temp.unlink(missing_ok=True)
            self.incoming_images[image_id] = {"path": target, "temp": temp, "size": size, "sha256": frame.get("sha256"), "written": 0, "index": 0}
            say(f"\n{peer.name} is sending image: {name}")
        elif kind == "chunk" and image_id in self.incoming_images:
            state = self.incoming_images[image_id]
            if frame.get("index") != state["index"]:
                return
            chunk = unb64(frame.get("data", ""))
            if state["written"] + len(chunk) > state["size"]:
                return
            with state["temp"].open("ab") as handle:
                handle.write(chunk)
            state["written"] += len(chunk)
            state["index"] += 1
        elif kind == "end" and image_id in self.incoming_images:
            state = self.incoming_images.pop(image_id)
            if state["written"] != state["size"] or hashlib.sha256(state["temp"].read_bytes()).hexdigest() != state["sha256"]:
                state["temp"].unlink(missing_ok=True)
                say("image transfer failed verification")
                return
            state["temp"].replace(state["path"])
            say(f"\nimage received: {state['path'].name}")
            self.preview_image(state["path"])
            toast(f"image received from {peer.name}")

    def stop_incoming_image(self, peer: Peer, image_id: str) -> None:
        state = self.incoming_images.get(image_id)
        if not state:
            return
        self.incoming_images.pop(image_id, None)
        state["temp"].unlink(missing_ok=True)
        say(f"image transfer stopped by {peer.name}")

    def open_voice(self) -> VoiceHub:
        try:
            return VoiceHub(self.settings, self.refresh_typing_status)
        except ValueError:
            raise
        except Exception as exc:  # PortAudioError is a plain Exception
            raise ValueError(f"microphone or speaker not available ({exc})") from exc

    def start_call(self, peer: Peer, opus: bool = False) -> None:
        with self.call_lock:
            if peer.name.lower() in self.calls:
                return
            if getattr(peer, "gone", False):
                raise ValueError("the room is closed")
            if self.voice_hub is None:
                self.voice_hub = self.open_voice()
            self.calls[peer.name.lower()] = VoiceCall(peer, self.voice_hub, opus)
        activation = "always on" if self.settings.get("voice_mode") == "open" else ptt_hint(self.settings.get("voice_ptt_key"))
        codec = "opus" if opus and wire_voice.libopus() else "pcm (their Wire is older)"
        say(f"voice call connected with {peer.name} ({codec}); {activation}, /hangup to end, /voice stats")
        if self.settings.get("voice_mode") != "open" and ptt_note():
            say(ptt_note())
        self.broadcast_voice_roster()

    def broadcast_voice_roster(self) -> None:
        """Group voice is a mesh: tell every call partner who else is in the call."""
        if len(self.calls) < 2 or not self.name:
            return
        names = sorted(set(self.calls) | {self.name.lower()})
        for call in list(self.calls.values()):
            try:
                call.peer.send_voice_frame({"kind": "roster", "names": names})
            except Exception:
                pass

    def join_voice_mesh(self, sender: Peer, names: object) -> None:
        """Complete the mesh so everyone hears everyone, not only the person who added them."""
        if sender.name.lower() not in self.calls or not isinstance(names, list) or not self.name:
            return
        me = self.name.lower()
        for name in names[:16]:
            if not isinstance(name, str) or not name.isalnum() or not 3 <= len(name) <= 24:
                continue
            key = name.lower()
            if key == me or key in self.calls:
                continue
            self.voice_mesh_allowed.add(key)
            other = self.peers.get(key) or self.links.get(key)
            if not other or not other.sock or getattr(other.sock, "closed", False):
                if key not in self.voice_mesh_hinted:
                    self.voice_mesh_hinted.add(key)
                    say(f"{name} is in this call; open a room with them (/open {name}) to hear each other")
                continue
            if me < key:  # one side dials, so the two offers never cross
                self.calls_asked[key] = time.monotonic()
                other.send_voice_frame({"kind": "offer", "codecs": ["opus"], "mesh": True})

    def show_call_stats(self) -> None:
        if not self.calls or not self.voice_hub:
            say("no active voice call")
            return
        for line in self.voice_hub.engine.stats_lines():
            say(line)

    def request_call(self, peer: Peer) -> None:
        key, asked = peer.name.lower(), time.monotonic()
        self.calls_asked[key] = asked
        peer.send_voice_frame({"kind": "offer", "codecs": ["opus"]})
        say(f"calling {peer.name}; waiting for them to accept")

        def give_up() -> None:
            if self.calls_asked.get(key) == asked:
                self.calls_asked.pop(key, None)
                say(f"\n{peer.name} did not answer")
        timer = threading.Timer(CALL_WAIT, give_up)
        timer.daemon = True
        timer.start()

    def accept_call(self, peer: Peer) -> None:
        key = peer.name.lower()
        if key not in self.call_requests:
            raise ValueError("no voice call request from that person")
        if key in self.calls_missed or time.monotonic() - self.call_requests[key] > CALL_ANSWER:
            # They stopped waiting (told it did not work, or it took too long), so ask them.
            if self.voice_hub is None:
                self.open_voice().close()  # does it work by now?
            self.call_requests.pop(key, None)
            self.request_call(peer)
            return
        try:
            self.start_call(peer, opus=key in self.opus_peers)
        except ValueError as exc:
            self.calls_missed.add(key)
            peer.send_voice_frame({"kind": "end"})
            raise ValueError(f"the call did not start: {exc}. Once that is fixed, /acceptcall {peer.name} calls them back") from exc
        self.call_requests.pop(key, None)
        peer.send_voice_frame({"kind": "accept", "codecs": ["opus"]})

    def end_call(self, peer: Peer, tell_peer: bool = True, why: str = "") -> None:
        with self.call_lock:
            self.calls_asked.pop(peer.name.lower(), None)
            call = self.calls.pop(peer.name.lower(), None)
            if call:
                call.close()
            if self.voice_hub and not self.calls:
                self.voice_hub.close()
                self.voice_hub = None
                for key in self.voice_mesh_allowed:
                    self.calls_asked.pop(key, None)
                self.voice_mesh_allowed.clear()
                self.voice_mesh_hinted.clear()
        if tell_peer:
            peer.send_voice_frame({"kind": "end"})
        say(f"voice call with {peer.name} ended{why}")

    def drop_call(self, peer: Peer) -> None:
        """This connection is over, and with it a call or call request on it."""
        key = peer.name.lower()
        with self.call_lock:
            peer.gone = True
            if not any(table.get(key) not in (None, peer) for table in (self.peers, self.links)):
                self.calls_asked.pop(key, None)
                self.call_requests.pop(key, None)
                self.calls_missed.discard(key)
            call = self.calls.get(key)
            if call and call.peer is peer:
                self.end_call(peer, tell_peer=False, why=": the room closed")

    def drop_connection(self, peer: Peer) -> None:
        if peer.sock:
            try:
                peer.sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            peer.sock.close()
        self.drop_call(peer)

    def hang_up(self) -> None:
        """End the call in this room, or without one every call: no microphone without a way to turn it off."""
        peer = self.peers.get(self.room or "")
        if self.calls and (not peer or not {*self.calls, *self.calls_asked} & {peer.name.lower()}):
            for call in list(self.calls.values()):
                try:
                    self.end_call(call.peer)
                except OSError:
                    pass  # the call is over here, they are just not told
            return
        if not peer:
            raise ValueError("no active room")
        self.end_call(peer)

    def handle_voice(self, peer: Peer, packet: dict) -> None:
        frame = json.loads(peer.aead.decrypt(unb64(packet["nonce"]), unb64(packet["data"]), b"wire-v1-voice").decode("utf-8"))
        kind = frame.get("kind")
        opus = isinstance(frame.get("codecs"), list) and "opus" in frame["codecs"]
        if kind == "offer":
            self.call_requests[peer.name.lower()] = time.monotonic()
            self.calls_missed.discard(peer.name.lower())
            if opus:
                self.opus_peers.add(peer.name.lower())
            if frame.get("mesh") is True and self.calls and peer.name.lower() in self.voice_mesh_allowed:
                # Someone already in our call added them: join without asking.
                self.accept_call(peer)
                return
            say(f"\n{peer.name} wants a voice call. Type /acceptcall {peer.name} or /declinecall {peer.name}")
        elif kind == "accept":
            asked = self.calls_asked.pop(peer.name.lower(), None)
            if asked is not None and time.monotonic() - asked <= CALL_WAIT:
                try:
                    self.start_call(peer, opus=opus)
                except ValueError as exc:
                    say(f"\nthe call with {peer.name} did not start: {exc}")
                    peer.send_voice_frame({"kind": "end"})
            elif peer.name.lower() not in self.calls:
                peer.send_voice_frame({"kind": "end"})  # not asked, or not any more
        elif kind == "end":
            asked = self.calls_asked.pop(peer.name.lower(), None) is not None
            self.call_requests.pop(peer.name.lower(), None)
            if peer.name.lower() in self.calls:
                self.end_call(peer, tell_peer=False)
            elif asked:
                say(f"\n{peer.name} did not take the call")
        elif kind == "roster":
            self.join_voice_mesh(peer, frame.get("names"))
        elif kind == "ping" and peer.name.lower() in self.calls:
            peer.send_voice_frame({"kind": "pong", "t": frame.get("t")})
        elif kind in ("pong", "report") and self.voice_hub:
            remote = self.voice_hub.engine.remotes.get(peer.name.lower())
            if remote and kind == "pong" and isinstance(frame.get("t"), (int, float)):
                remote.rtt_ms = max(0.0, (time.monotonic() - float(frame["t"])) * 1000)
            elif remote and kind == "report":
                remote.remote_loss = max(0.0, min(100.0, float(frame.get("loss", 0))))
                remote.remote_jitter = max(0.0, min(1000.0, float(frame.get("jitter", 0))))

    def voice_command(self, argument: str, room_peer: Optional[Peer]) -> None:
        """/voice stats|devices|input N|output N|ptt KEY|open|mute|deafen|volume NAME PCT"""
        pieces = argument.split()
        sub = pieces[0].lower() if pieces else "stats"
        hub = self.voice_hub
        if sub == "stats":
            self.show_call_stats()
        elif sub == "devices":
            self.show_voice_devices()
        elif sub in ("input", "output") and len(pieces) == 2:
            self.set_voice_device(sub, pieces[1])
            if hub:
                try:
                    hub.engine.open_streams()
                except Exception as exc:  # PortAudioError is a plain Exception
                    raise ValueError(f"microphone or speaker not available ({exc})") from exc
        elif sub == "ptt" and len(pieces) == 2:
            if pieces[1].lower() == "off":
                self.set_voice_mode("open")
                return
            self.change_settings(voice_ptt_key=check_ptt_key(pieces[1]))
            self.set_voice_mode("ptt")
        elif sub == "open":
            self.set_voice_mode("open")
        elif sub in ("mute", "unmute", "deafen", "undeafen"):
            if not hub:
                raise ValueError("no active voice call")
            if sub in ("mute", "unmute"):
                hub.engine.muted = sub == "mute"
            else:
                hub.engine.deafened = sub == "deafen"
                hub.engine.muted = hub.engine.deafened or (hub.engine.muted and sub != "undeafen")
            say(f"voice: {'muted' if hub.engine.muted else 'mic on'}{', deafened' if hub.engine.deafened else ''}")
            self.refresh_typing_status()
        elif sub == "volume" and len(pieces) == 3:
            try:
                percent = max(0, min(200, int(pieces[2].rstrip("%"))))
            except ValueError as exc:
                raise ValueError("use: /voice volume <name> <0-200>") from exc
            name = pieces[1].lower()
            with SETTINGS_LOCK:
                self.change_settings(voice_volumes={**(self.settings.get("voice_volumes") or {}), name: percent})
                self.sync_settings_soon()
            if hub and name in hub.engine.remotes:
                hub.engine.remotes[name].volume = percent / 100.0
            say(f"voice volume for {pieces[1]}: {percent}%")
        else:
            raise ValueError("use: /voice stats|devices|input <n>|output <n>|ptt <key>|ptt off|mute|unmute|deafen|undeafen|volume <name> <0-200>")

    def handle_audio(self, peer: Peer, packet: dict) -> None:
        call = self.calls.get(peer.name.lower())
        if call:
            call.play(peer.aead.decrypt(unb64(packet["nonce"]), unb64(packet["data"]), b"wire-v1-audio"))

    def want_room(self, name: str) -> int:
        """Switch to this person when they connect. Returns the number of this request for forget_room."""
        self.room_wanted, self.room_unanswered = name.lower(), False
        self.room_ask += 1
        return self.room_ask

    def forget_room(self, name: str, ask: int) -> None:
        """That request failed: a later connection from them does not switch the chat."""
        if self.room_ask == ask and self.room_wanted == name.lower():
            self.room_wanted, self.room_unanswered = "", False

    def ask_room(self, name: str, packet: dict) -> None:
        """Send /open or /accept to the directory."""
        ask = self.want_room(name)
        self.room_unanswered = True
        self.room_asks[name.lower()] = RoomAsk(ask, ROOM_ERRORS[2:] if packet["type"] == "accept" else ROOM_ERRORS[:2])
        try:
            self.server_send(packet)
        except Exception:
            self.forget_room(name, ask)
            self.room_asks.pop(name.lower(), None)
            raise

    def room_answered(self, name: object) -> None:
        asked = self.room_asks.get(str(name).lower())
        if self.room_wanted == str(name).lower() or asked and asked.number == self.room_ask:
            self.room_unanswered = False

    def room_not_asked(self, message: str = "") -> None:
        """The last /open or /accept did not get through: the directory said so, or (without a message) is gone."""
        self.forget_room(self.room_wanted, self.room_ask)
        for name, asked in list(self.room_asks.items()):
            if asked.number == self.room_ask:
                if not message:
                    self.room_asks.pop(name, None)
                elif message in asked.refusal:
                    # The error does not say whom it is about. "waiting" may still follow and put this right.
                    asked.refused = True

    def room_agreed(self, name: str) -> bool:
        """The directory says a room with this person is agreed on. True if we asked for it."""
        asked = self.room_asks.get(name.lower())
        if not asked or asked.refused:
            return False
        asked.agreed = True
        return True

    def attach(self, peer: Peer) -> None:
        old = self.peers.get(peer.name.lower())
        self.peers[peer.name.lower()] = peer
        if old and old is not peer:
            self.drop_connection(old)
        key = peer.name.lower()
        asked = self.room_asks.get(key)
        if asked and asked.agreed:  # not one typed since, which the other side has yet to answer
            self.room_asks.pop(key, None)
        self.requests.pop(key, None)
        if self.room_wanted == key:
            self.room, self.group_room, self.room_wanted = key, None, ""
        elif self.room is None:
            self.room = key
        say(f"connected: {peer.name}  fingerprint: {fingerprint(peer.public_key)}")
        if self.room == key and not self.group_room:
            say(f"room open: {peer.name} (type normally; /help for commands)")
        else:
            say(f"room ready: {peer.name} (/room {peer.name} to switch to it)")
        self.show_history(peer.name)
        restart_blank_prompt_after_background_output()
        redraw_prompt()
        if peer.sock and not getattr(peer, "reader", False):
            peer.reader = True
            self.start_worker(self.receive_loop, peer)

    def handle_message(self, peer: Peer, packet: dict) -> None:
        if packet.get("type") in {"control", "image", "voice", "audio", "file_relay", "file_bin", "msg"} and not peer.accept_nonce(packet):
            return
        try:
            self.handle_authenticated_message(peer, packet)
        except (InvalidTag, KeyError, TypeError, ValueError, UnicodeError, struct.error):
            # A corrupt authenticated media frame is untrusted network input.
            # Drop only that frame; do not let it tear down the whole room.
            return

    def handle_authenticated_message(self, peer: Peer, packet: dict) -> None:
        if packet.get("type") == "control":
            try:
                control = json.loads(peer.aead.decrypt(unb64(packet["nonce"]), unb64(packet["data"]), b"wire-v1-control").decode("utf-8"))
                if control.get("kind") == "webrtc_answer" and isinstance(control.get("answer"), dict):
                    media = self.webrtc_shares.get(str(control.get("id", "")))
                    if media: media.call(media.remote(control["answer"]))
                elif control.get("kind") == "webrtc_offer" and isinstance(control.get("offer"), dict):
                    offer = control["offer"]
                    share_id = control.get("id")
                    if valid_transfer_id(share_id) and valid_share_offer(offer, share_id):
                        resolution = offer["resolution"]
                        self.pending_shares[share_id] = {"from": peer.name, "offer": offer}
                        say(f"\n{peer.name} wants to share their screen ({resolution[0]}x{resolution[1]}).")
                        say(f"Type /share accept {share_id[:6]} or /share decline {share_id[:6]}")
                        redraw_prompt()
                elif control.get("kind") == "webrtc_stop" and valid_transfer_id(control.get("id")):
                    self.pending_shares.pop(control["id"], None)
                    self.stop_share_id(control["id"], remote=True)
                elif control.get("kind") == "webrtc_decline" and valid_transfer_id(control.get("id")):
                    share_id = control["id"]
                    media = self.webrtc_shares.pop(share_id, None)
                    self.share_peers.pop(share_id, None)
                    if media: media.close()
                    say("screen share declined by the other person")
                elif control.get("kind") in ("message_react", "message_edit", "message_delete", "message_delivered", "message_read"):
                    self.apply_message_control(peer, control)
                elif control.get("kind") == "group_message":
                    group = self.groups.get(str(control.get("group", "")).lower())
                    text, message_id = control.get("text"), control.get("id")
                    members = {str(member.get("name", "")).lower() for member in (group or {}).get("members", [])}
                    if group and peer.name.lower() in members and isinstance(text, str) and len(text) <= MAX_MESSAGE_CHARS and isinstance(message_id, str) and not self.is_blocked(peer.name):
                        self.show_group_message(group["name"], peer.name, text, message_id)
                elif control.get("kind") == "file_offer" and isinstance(control.get("offer"), dict):
                    self.show_file_offer(peer.name, control["offer"], None, None)
                elif control.get("kind") == "file_relay_accept":
                    file_id = control.get("id")
                    state = self.outgoing_files.get(file_id) if isinstance(file_id, str) else None
                    offset = control.get("offset", 0)
                    if state and state["peer"].name.lower() == peer.name.lower() and isinstance(offset, int) and 0 <= offset <= state["offer"]["size"]:
                        state["peer"] = peer
                        self.start_worker(self.relay_send_file_worker, file_id, offset)
                elif control.get("kind") == "file_relay_decline":
                    file_id = control.get("id")
                    state = self.outgoing_files.pop(file_id, None) if isinstance(file_id, str) else None
                    if state:
                        if state.get("cleanup"): state["path"].unlink(missing_ok=True)
                        say("file offer declined")
                elif control.get("kind") == "file_relay_complete":
                    file_id = control.get("id")
                    state = self.outgoing_files.pop(file_id, None) if isinstance(file_id, str) else None
                    if state:
                        if state.get("cleanup"): state["path"].unlink(missing_ok=True)
                        say(f"file sent and verified: {state['path'].name}")
                        restart_blank_prompt_after_background_output()
                elif control.get("kind") == "file_relay_abort":
                    file_id = control.get("id")
                    if isinstance(file_id, str):
                        self.stop_incoming_file(peer, file_id)
                elif control.get("kind") == "image_abort":
                    image_id = control.get("id")
                    if isinstance(image_id, str):
                        self.stop_incoming_image(peer, image_id)
                elif control.get("kind") == "typing":
                    now = time.monotonic()
                    name = peer.name.lower()
                    was_typing = self.typing_until.get(name, 0) > now
                    expires = now + 5
                    self.typing_until[name] = expires
                    # Redraw only at the beginning and end of a typing run.
                    # Repainting the prompt for every typing packet disrupts text entry.
                    if not was_typing:
                        self.refresh_typing_status()
                    def refresh_when_expired() -> None:
                        if self.typing_until.get(name, 0) <= expires:
                            self.typing_until.pop(name, None)
                            self.typing_timers.pop(name, None)
                            self.refresh_typing_status()
                    previous_timer = self.typing_timers.pop(name, None)
                    if previous_timer:
                        previous_timer.cancel()
                    expiry_refresh = threading.Timer(5.05, refresh_when_expired)
                    expiry_refresh.daemon = True
                    self.typing_timers[name] = expiry_refresh
                    expiry_refresh.start()
            except Exception: pass
            return
        if packet.get("type") == "image":
            self.handle_image(peer, packet)
            return
        if packet.get("type") == "voice":
            self.handle_voice(peer, packet)
            return
        if packet.get("type") == "audio":
            self.handle_audio(peer, packet)
            return
        if packet.get("type") == "file_relay":
            self.handle_file_relay(peer, packet)
            return
        if packet.get("type") == "file_bin":
            self.handle_file_bin(peer, packet)
            return
        if packet.get("type") != "msg":
            return
        nonce, data = unb64(packet["nonce"]), unb64(packet["data"])
        text = peer.aead.decrypt(nonce, data, b"wire-v1-message").decode("utf-8")
        if len(text) > MAX_MESSAGE_CHARS:
            return
        message_id = packet.get("id") if valid_transfer_id(packet.get("id")) else uuid.uuid4().hex
        reply_to = packet.get("reply_to") if valid_transfer_id(packet.get("reply_to")) else None
        if self.already_received(peer.name, message_id):
            # Its receipt got lost with a dropped connection, so they sent it again: answer, but show it once.
            peer.send_control({"kind": "message_read", "id": message_id})
            return
        self.record_history(peer.name, peer.name, text, message_id, reply_to)
        # Wire renders incoming room messages immediately, so that is the
        # honest moment to acknowledge them as read. One receipt is enough:
        # every receipt-aware Wire (desktop and Android) treats message_read
        # as delivered too, and a separate message_delivered just cost the
        # sender a second history rewrite.
        peer.send_control({"kind": "message_read", "id": message_id})
        say(f"\n{self.render_record({'id': message_id, 'from': peer.name, 'text': text, 'reply_to': reply_to})}")
        redraw_prompt()
        if self.notifications_allowed():
            toast(f"new message from {peer.name}")

    def already_received(self, name: str, message_id: str) -> bool:
        """True when this person's message was shown before (also before a restart, if history is kept)."""
        key = name.lower()
        seen = self.received_ids.get(key)
        if seen is None:
            seen = self.received_ids[key] = {str(record.get("id")): None for record in self.read_history(name)[-1000:]
                                             if str(record.get("from", "")).lower() == key}
        if message_id in seen:
            return True
        seen[message_id] = None
        while len(seen) > 1000:
            del seen[next(iter(seen))]
        return False

    def apply_message_control(self, peer: Peer, control: dict) -> None:
        message_id = control.get("id")
        if not isinstance(message_id, str):
            return
        kind = control["kind"]

        def mutate(target: dict) -> bool:
            if kind in ("message_delivered", "message_read"):
                if target.get("from") != self.name:
                    return False
                # Repeated or late receipts (delivered after read) are a no-op:
                # no Fernet rewrite of the whole history file.
                if target.get("delivered") and (kind == "message_delivered" or target.get("read")):
                    return False
                target["delivered"] = True
                if kind == "message_read": target["read"] = True
                return True
            if kind == "message_react" and isinstance(control.get("reaction"), str) and 0 < len(control["reaction"]) <= 24:
                reaction = control["reaction"]
                token = f"{peer.name}:{reaction}"
                target["reactions"] = [item for item in target.get("reactions", []) if not str(item).startswith(f"{peer.name}:")] + [token]
                say(f"\n{peer.name} reacted {reaction} to {message_id[:6]}")
            elif kind == "message_edit" and target.get("from") == peer.name and isinstance(control.get("text"), str) and len(control["text"]) <= MAX_MESSAGE_CHARS:
                target["text"], target["edited"] = control["text"], True
                say(f"\n{peer.name} edited message {message_id[:6]}")
            elif kind == "message_delete" and target.get("from") == peer.name:
                target["deleted"], target["text"] = True, ""
                say(f"\n{peer.name} deleted message {message_id[:6]}")
            else:
                return False
            redraw_prompt()
            return True

        self.update_history_record(peer.name, message_id, mutate)

    def receive_loop(self, peer: Peer, link: bool = False) -> None:
        try:
            while not self.closing.is_set():
                packet = recv_frame(peer.sock)
                self.handle_message(peer, packet)
        except Exception as exc:
            if not isinstance(exc, (ConnectionError, OSError)):
                report_background_failure(f"room connection with {peer.name}", exc)
        finally:
            key = peer.name.lower()
            was_room = self.peers.get(key) is peer
            if was_room:
                self.peers.pop(key, None)
                if self.room == key:
                    self.room = None
            if self.links.get(key) is peer:
                self.links.pop(key, None)
            try:
                peer.sock.close()
            except OSError:
                pass
            self.pause_peer_files(peer)
            self.drop_call(peer)
            if not self.closing.is_set() and (was_room or not link):
                say(f"\n{peer.name} disconnected")
                self.drop_unanswered_shares(peer)

    # -- peer-to-peer connections ------------------------------------------
    def p2p_allowed(self, name: str) -> bool:
        if not isinstance(name, str) or self.is_blocked(name):
            return False
        key = name.lower()
        return key in self.p2p_expected or self.group_member_entry(name) is not None

    def group_member_entry(self, name: str) -> Optional[dict]:
        for group in self.groups.values():
            for member in group.get("members", []):
                if isinstance(member, dict) and str(member.get("name", "")).lower() == name.lower():
                    return member
        return None

    def p2p_expect(self, name: str, public: bytes, purpose: str) -> threading.Event:
        """Let this person connect. Whoever waits for the event calls p2p_give_up when nobody came."""
        with self.p2p_lock:
            entry = self.p2p_expected.get(name.lower())
            if not entry or entry["public"] != public:
                entry = {"public": public, "purpose": purpose, "event": threading.Event(), "waiting": []}
                self.p2p_expected[name.lower()] = entry
            if purpose == "room":
                entry["purpose"] = "room"
            entry["waiting"].append(purpose)
            return entry["event"]

    def p2p_give_up(self, name: str, event: threading.Event, purpose: str) -> bool:
        """One attempt timed out; they stay expected while another one waits. True if that is for a room."""
        with self.p2p_lock:
            entry = self.p2p_expected.get(name.lower())
            if not entry:
                return False
            if entry["event"] is event:
                entry["waiting"].remove(purpose)
                if not entry["waiting"]:
                    self.p2p_expected.pop(name.lower())
            return "room" in entry["waiting"]

    def p2p_handshake(self, name: str, sock) -> Peer:
        """Run Wire's signed v3 handshake over a fresh data channel.

        Both sides send their hello first and then read the other's; the
        channel buffers, so this is symmetric and cannot deadlock.
        """
        sock.settimeout(20)
        mine = self.hello()
        send_frame(sock, mine)
        peer = self.make_peer(sock, recv_frame(sock), name, mine=mine)
        sock.settimeout(None)
        return peer

    def p2p_ready(self, name: str, sock) -> None:
        event = None
        try:
            with self.p2p_lock:
                entry = self.p2p_expected.get(name.lower())
            if entry is None:
                member = self.group_member_entry(name)
                if member is None:
                    raise ValueError("unexpected peer-to-peer connection")
                public, _ = self.verify_directory_peer(name, member.get("public"), member.get("sign_public"),
                                                       member.get("identity_signature"))
                event = self.p2p_expect(name, public, "link")
                with self.p2p_lock:
                    entry = self.p2p_expected[name.lower()]
            peer = self.p2p_handshake(name, sock)
            if not hmac.compare_digest(peer.public_key, entry["public"]):
                raise ValueError("peer key does not match the directory")
            self.p2p_bind_voice(peer, sock)
        except Exception as exc:
            sock.close()
            if event:
                self.p2p_give_up(name, event, "link")
            if not self.closing.is_set() and not isinstance(exc, (ConnectionError, OSError)):
                say(f"connection refused: {safe_terminal_text(exc)}")
            return
        with self.p2p_lock:
            if self.p2p_expected.get(name.lower()) is entry:
                self.p2p_expected.pop(name.lower(), None)
        if getattr(sock, "relayed", False):
            say(f"no direct path to {peer.name}; using the encrypted TURN relay (it cannot read your messages)")
        # A new connection from someone in a room here means they have lost the old one.
        if entry["purpose"] == "room" or peer.name.lower() in self.peers:
            self.links.pop(peer.name.lower(), None)
            self.attach(peer)
        else:
            old = self.links.get(peer.name.lower())
            self.links[peer.name.lower()] = peer
            if old and old.sock:
                old.sock.close()
            peer.reader = True
            self.start_worker(self.receive_loop, peer, True)
        entry["event"].set()

    def p2p_bind_voice(self, peer: Peer, sock) -> None:
        """Use the unreliable voice channel when both sides support it."""
        if "voice-dc" not in peer.caps or not hasattr(sock, "open_voice"):
            return
        sock.on_datagram = lambda data: self.handle_datagram(peer, data)
        sock.open_voice()

    def handle_datagram(self, peer: Peer, data: bytes) -> None:
        """One message from the unreliable voice channel: audio frames only."""
        try:
            packet = json.loads(data.decode("utf-8"))
        except (UnicodeError, ValueError):
            return
        if isinstance(packet, dict) and packet.get("type") == "audio":
            self.handle_message(peer, packet)

    def p2p_incoming(self, name: str, sock) -> None:
        self.p2p_ready(name, sock)

    def p2p_dial(self, name: str, again: bool = False) -> None:
        try:
            sock = self.p2p.connect(name, timeout=P2P_CONNECT_SECONDS - 5, again=again)
        except Exception:
            return
        self.p2p_ready(name, sock)

    def room_accepted(self, name: str, public_value: str, sign_public_value: str, identity_signature: str) -> None:
        """Turn a directory "accepted" into a direct, encrypted room.

        Runs on the directory reader thread up to p2p_expect: the friend's
        offer can be the very next packet, and it is dropped unless we already
        expect them. Only the slow part goes to a worker."""
        ask = self.room_ask
        try:
            public, _ = self.verify_directory_peer(name, public_value, sign_public_value, identity_signature)
        except Exception as exc:
            self.forget_room(name, ask)
            reason = safe_terminal_text(exc) or "the directory sent a bad signature"
            say(f"\nroom with {safe_terminal_text(name)} refused: {reason}")
            return
        link = self.links.pop(name.lower(), None)
        if link and link.sock and not getattr(link.sock, "closed", False):
            self.start_worker(self.attach, link)
            return
        self.start_worker(self.open_p2p_room, name, self.p2p_expect(name, public, "room"), ask)

    def open_p2p_room(self, name: str, event: threading.Event, ask: int) -> None:
        if self.p2p and self.p2p.offers_to(name):
            # Both sides have just agreed on the room, so an earlier call that
            # is still unanswered was probably lost.
            self.p2p_dial(name, again=True)
        elif self.p2p and not event.wait(P2P_RING_SECONDS) and not self.closing.is_set():
            # They should have called by now. They do not if they still see an
            # old group connection to us, so ask; ignored if they are at it.
            try:
                self.p2p.ring(name)
            except (OSError, ConnectionError):
                pass
        if event.wait(P2P_CONNECT_SECONDS) or self.closing.is_set():
            return
        self.forget_room(name, ask)
        if not self.p2p_give_up(name, event, "room"):
            say(f"connection refused: could not reach {safe_terminal_text(name)} peer-to-peer")

    def ensure_link(self, member: dict) -> Peer:
        name = str(member.get("name", ""))
        key = name.lower()
        for table in (self.peers, self.links):
            peer = table.get(key)
            if peer and peer.sock and not getattr(peer.sock, "closed", False):
                return peer
        if not self.p2p:
            raise ConnectionError("username directory is offline")
        public, _ = self.verify_directory_peer(name, member.get("public"), member.get("sign_public"),
                                               member.get("identity_signature"))
        event = self.p2p_expect(name, public, "link")
        if self.p2p.offers_to(name):
            self.p2p_dial(name)
        else:
            try:
                self.p2p.ring(name)
            except (OSError, ConnectionError):
                self.p2p_give_up(name, event, "link")
                raise
        event.wait(P2P_CONNECT_SECONDS)
        peer = self.peers.get(key) or self.links.get(key)
        if not peer:
            self.p2p_give_up(name, event, "link")
            raise ConnectionError(f"could not reach {name} peer-to-peer")
        return peer

    def queue_group_frame(self, member: dict, frame: dict) -> None:
        key = str(member.get("name", "")).lower()
        with self.p2p_lock:
            self.group_outbox.setdefault(key, []).append((member, frame))
            if key in self.group_senders:
                return
            self.group_senders.add(key)
        self.start_worker(self.drain_group_outbox, key)

    def drain_group_outbox(self, key: str) -> None:
        while not self.closing.is_set():
            with self.p2p_lock:
                box = self.group_outbox.get(key) or []
                if not box:
                    self.group_outbox.pop(key, None)
                    self.group_senders.discard(key)
                    return
                member, frame = box.pop(0)
            try:
                self.ensure_link(member).send_control(frame)
            except Exception:
                # Offline or unreachable: the directory keeps no copy, so hold
                # this and the rest of the box and retry while we stay online.
                with self.p2p_lock:
                    rest = self.group_outbox.pop(key, [])
                    missed = self.group_missed.setdefault(key, [])
                    missed.extend([(member, frame)] + rest)
                    del missed[:-GROUP_MISSED_LIMIT]
                    self.group_senders.discard(key)
                    start = not self.group_retrying
                    self.group_retrying = True
                if start:
                    self.start_worker(self.retry_group_missed)
                return
        with self.p2p_lock:
            self.group_senders.discard(key)

    def retry_group_missed(self) -> None:
        """Deliver held group messages once an offline member is reachable again."""
        try:
            while not self.closing.wait(GROUP_RETRY_SECONDS):
                with self.p2p_lock:
                    keys = [key for key, box in self.group_missed.items() if box]
                    if not keys:
                        self.group_retrying = False
                        return
                for key in keys:
                    with self.p2p_lock:
                        box = self.group_missed.get(key) or []
                        if not box or key in self.group_senders:
                            continue
                        member = box[0][0]
                    try:
                        self.ensure_link(member)
                    except Exception:
                        continue
                    with self.p2p_lock:
                        frames = self.group_missed.pop(key, [])
                    for member, frame in frames:
                        self.queue_group_frame(member, frame)
        finally:
            if self.closing.is_set():
                self.group_retrying = False

    def pause_peer_files(self, peer: Peer) -> None:
        """Keep a partial peer-to-peer download so /file resume can finish it."""
        for file_id, state in list(self.incoming_files.items()):
            if state.get("peer") is not peer or not state.get("p2p"):
                continue
            self.incoming_files.pop(file_id, None)
            close_incoming_handle(state)
            self.paused_files[file_id] = {"p2p": True, "peer_name": peer.name, "offer": state["offer"],
                                          "target": state["path"], "temp": state["temp"]}
            if not self.closing.is_set():
                say(f"file transfer paused: peer disconnected; type /file resume {file_id[:6]} within 10 minutes")

    def connect_server(self, host: Optional[str] = None, port: Optional[int] = None) -> None:
        self.require_login()
        if host is None:
            configured = load_directory_config()
            host, port = configured["host"], configured["port"]
        port = port or DEFAULT_DIRECTORY_PORT
        if self.server:
            self.server.close()
            self.server = None
        with SETTINGS_LOCK:
            self.sync_met = False
        if str(host).lower() in LOCAL_HOSTS and int(port) == DEFAULT_DIRECTORY_PORT:
            LOCAL_DIRECTORY.ensure()
        sock, tls_public = open_directory_socket(str(host), int(port), timeout=8)
        self.directory_public = tls_public
        try:
            send_frame(sock, {"type": "hello", "version": PROTOCOL_VERSION, "name": self.name, "public": b64(self.public),
                              "sign_public": b64(self.sign_public)})
            reply = recv_frame(sock)
            if reply.get("type") != "challenge":
                raise ConnectionError(reply.get("message", "directory rejected login"))
            nonce = unb64(reply["nonce"])
            self.verify_directory_identity(str(host), int(port), reply, nonce)
            signature = self.sign_private.sign(login_proof_bytes(self.name, nonce))
            send_frame(sock, {"type": "prove", "signature": b64(signature)})
            reply = recv_frame(sock)
            if reply.get("type") != "ready":
                raise ConnectionError(reply.get("message", "directory rejected login"))
            self.turn_configured = configure_turn(reply.get("turn"))
            sock.settimeout(None)
            self.settings_sent.clear()
            self.server = sock
            if self.p2p:
                self.p2p.close()
            self.p2p = wire_p2p.P2PConnector(self.name, self.server_send, self.p2p_allowed, self.p2p_incoming,
                                             lambda: ice_configuration())
            self.start_worker(self.server_loop, sock)
            self.server_send({"type": "sync_fetch"})
            self.sync_preferences()
            self.backup_identity()
            version = reply.get("version")
            say(f"username directory online{f' (server {version})' if isinstance(version, str) else ' (old server)' }")
        except Exception:
            sock.close()
            raise

    def reconnect_directory(self, delays: tuple = (1, 2, 4, 8, 15, 30)) -> None:
        """Retry the directory after a drop (server restart, Wi-Fi loss) with backoff.

        Open peer-to-peer rooms keep running; only signalling, presence and
        groups need the directory, so this never touches them.
        """
        attempt = 0
        while not self.closing.is_set() and self.name and not self.server:
            self.closing.wait(delays[min(attempt, len(delays) - 1)])
            attempt += 1
            if self.closing.is_set() or not self.name or self.server:
                return
            try:
                self.connect_server()
                say("directory reconnected")
                return
            except ValueError as exc:
                # Identity or safety failures must not be retried silently.
                say(f"directory reconnect stopped: {exc}")
                return
            except (OSError, ConnectionError):
                continue

    def switch_directory(self, mode: str, host: str, port: int) -> None:
        """Persist a directory choice and reconnect without mixing private realms."""
        if self.peers:
            raise ValueError("close the active chat with /exit before switching servers")
        old = load_directory_config()
        save_directory_config(mode, host, port)
        self.room_asks.clear()  # the same name is somebody else there
        if not self.name:
            say(f"{mode} server saved: {host}:{port}; log in to connect")
            return
        try:
            self.connect_server(host, port)
        except Exception:
            save_directory_config(str(old["mode"]), str(old["host"]), int(old["port"]))
            try:
                self.connect_server(str(old["host"]), int(old["port"]))
            except Exception:
                pass
            raise
        say(f"using {mode} server: {host}:{port}")

    def server_send(self, packet: dict) -> None:
        if not self.server:
            raise ConnectionError("username directory is offline")
        with self.server_lock:
            send_frame(self.server, packet)

    def update_groups(self, entries: object) -> None:
        if not isinstance(entries, list):
            return
        for group in entries:
            if isinstance(group, dict) and isinstance(group.get("name"), str) and isinstance(group.get("members"), list):
                self.groups[group["name"].lower()] = group

    def show_groups(self) -> None:
        if not self.groups:
            self.server_send({"type": "group_list"})
            return
        say("\nGROUPS")
        width = max(len(str(group["name"])) for group in self.groups.values())
        for group in self.groups.values():
            online = sum(1 for member in group.get("members", []) if member.get("online"))
            mine = next((member.get("role", "member") for member in group.get("members", []) if member.get("name", "").lower() == self.name.lower()), "member")
            say(f"  {group['name']:<{width}}  [{online}/{len(group.get('members', []))} online]  {mine}")

    def show_group_members(self, group: dict) -> None:
        """Show the people in a group when it is opened, without a new UI."""
        members = []
        for member in group.get("members", []):
            name = str(member.get("name", "?"))
            status = "online" if member.get("online") else "offline"
            role = " admin" if member.get("role") == "admin" else ""
            you = " (you)" if self.name and name.lower() == self.name.lower() else ""
            members.append(f"{name}{you} [{status}{role}]")
        width = shutil.get_terminal_size(fallback=(100, 24)).columns
        heading = f"GROUP {group['name']}"
        say("\n" + heading + " " * max(1, width - len(heading) - len("MEMBERS")) + "MEMBERS")
        say(" | ".join(members) or "no members")

    def send_group_message(self, group_name: str, text: str) -> None:
        if len(text) > MAX_MESSAGE_CHARS:
            raise ValueError(f"message is too long ({MAX_MESSAGE_CHARS} character maximum)")
        group = self.groups.get(group_name.lower())
        if not group:
            raise ValueError("unknown group; use group list first")
        message_id = uuid.uuid4().hex
        # Mesh: every member gets their own copy, encrypted with that pair's
        # session key, over a direct data channel. The directory sees none of it.
        frame = {"kind": "group_message", "group": group["name"], "id": message_id, "text": text}
        for member in group.get("members", []):
            name, public, sign_public_value, identity_signature = member.get("name"), member.get("public"), member.get("sign_public"), member.get("identity_signature")
            if not isinstance(name, str) or not isinstance(public, str) or not isinstance(sign_public_value, str) or not isinstance(identity_signature, str) or name.lower() == self.name.lower():
                continue
            if not member.get("online"):
                continue
            self.queue_group_frame(member, frame)
        self.record_history(f"group-{group['name']}", self.name or "me", text, message_id)

    def show_group_message(self, group: str, sender: str, text: str, message_id: str) -> None:
        self.record_history(f"group-{group}", sender, text, message_id)
        say(f"\n[{safe_terminal_text(group)}] {safe_terminal_text(sender)} > {safe_terminal_text(text)}")
        redraw_prompt()
        if self.notifications_allowed():
            toast(f"new group message in {group} from {sender}")

    def group_pin(self, group_name: str, prefix: str, remove: bool = False) -> None:
        group = self.groups.get(group_name.lower())
        if not group:
            raise ValueError("unknown group; use /group list first")
        records, target = self.matching_message(f"group-{group['name']}", prefix)
        self.server_send({"type": "group_unpin" if remove else "group_pin", "group": group["name"], "id": target["id"]})

    def show_group_pins(self, group_name: str) -> None:
        group = self.groups.get(group_name.lower())
        if not group:
            raise ValueError("unknown group; use /group list first")
        records = self.read_history(f"group-{group['name']}")
        by_id = {record.get("id"): record for record in records}
        pins = group.get("pins", [])
        if not pins:
            say("no pinned messages")
            return
        say(f"PINS — {group['name']}")
        for message_id in pins:
            record = by_id.get(message_id)
            say(self.render_record(record, show_id=True) if record else f"({str(message_id)[:6]}) message is not in local history")

    def jump_group_message(self, group_name: str, prefix: str) -> None:
        group = self.groups.get(group_name.lower())
        if not group:
            raise ValueError("unknown group; use /group list first")
        _, record = self.matching_message(f"group-{group['name']}", prefix)
        say(self.render_record(record, show_id=True))

    def show_file_offer(self, sender: object, offer: dict, host: object, port: object) -> None:
        code = offer.get("id", "")
        if valid_transfer_id(code) and isinstance(offer.get("name"), str) and isinstance(offer.get("size"), int):
            self.pending_files[code] = {"from": sender, "host": host, "port": port, "offer": offer}
            say(f"\n{safe_terminal_text(sender)} wants to send {safe_terminal_text(offer['name'])} ({offer['size'] // 1024 // 1024} MB)")
            for item in offer.get("contents", [])[:20]: say(f"  {safe_terminal_text(item)}")
            say(f"Type /file accept {code[:6]} or /file decline {code[:6]}")
            redraw_prompt()

    def server_loop(self, sock: socket.socket) -> None:
        try:
            while not self.closing.is_set():
                packet = recv_frame(sock)
                kind = packet.get("type")
                if kind == "request":
                    name, public, sign_public_value, identity_signature = packet["from"], packet["public"], packet.get("sign_public"), packet.get("identity_signature")
                    if not isinstance(sign_public_value, str) or not isinstance(identity_signature, str):
                        raise ValueError("directory sent an unsigned identity")
                    try:
                        self.verify_directory_peer(name, public, sign_public_value, identity_signature)
                    except ValueError as exc:
                        # One refused person must not cost us the directory connection.
                        say(f"\nignored room request from {safe_terminal_text(name)}: {safe_terminal_text(exc)}")
                        continue
                    if self.is_blocked(name):
                        say(f"\nignored room request from blocked user {name}")
                        continue
                    self.requests[name.lower()] = json.dumps({"public": public, "sign_public": sign_public_value})
                    say(f"\n{name} wants to open a room. Type: accept {name}")
                    redraw_prompt()
                elif kind == "waiting":
                    self.room_answered(packet["to"])
                    asked = self.room_asks.get(str(packet["to"]).lower())
                    if asked:
                        asked.refused = False
                    say(f"waiting for {packet['to']} to accept")
                elif kind == "discover":
                    users = packet.get("users", [])
                    say("\nDISCOVER")
                    if not users:
                        say("no usernames found")
                    for user in users:
                        marker = "online" if user.get("online") else "offline"
                        say(f"{user.get('name', '?')}  [{marker}]")
                elif kind == "status":
                    users = packet.get("users", [])
                    say("\nFRIENDS")
                    for user in users:
                        marker = "online" if user.get("online") else "offline"
                        say(f"{user.get('name', '?')}  [{marker}]")
                elif kind == "friends":
                    users = packet.get("users", [])
                    requests = packet.get("requests", [])
                    say("\nFRIENDS")
                    if not users:
                        say("no friends yet; use /friend add <username>")
                    users = sorted((user for user in users if isinstance(user, dict)),
                                   key=lambda user: (not user.get("online"), str(user.get("name", "")).lower()))
                    width = max([len(str(user.get("name", "?"))) for user in users] + [4])
                    for user in users:
                        marker = "online" if user.get("online") else "offline"
                        dnd = "; do not disturb" if user.get("dnd") else ""
                        say(f"  {str(user.get('name', '?')):<{width}}  [{marker}{dnd}]")
                    for requester in requests:
                        say(f"friend request from {requester}: /friend accept {requester} or /friend decline {requester}")
                elif kind == "friend_request":
                    requester = packet.get("from")
                    if isinstance(requester, str):
                        say(f"\nfriend request from {requester}: /friend accept {requester} or /friend decline {requester}")
                        redraw_prompt()
                elif kind == "friend_request_sent":
                    say(f"friend request sent to {packet.get('to', '?')}")
                elif kind == "friend_added":
                    say(f"friends with {packet.get('name', '?')}")
                elif kind == "friend_declined":
                    say(f"friend request declined by {packet.get('name', '?')}")
                elif kind == "friend_removed":
                    say(f"removed friend: {packet.get('name', '?')}")
                elif kind == "group_list":
                    self.update_groups(packet.get("groups"))
                    self.show_groups()
                elif kind == "group_left":
                    group_name = str(packet.get("group", "")).lower()
                    self.groups.pop(group_name, None)
                    if self.group_room == group_name:
                        self.group_room = None
                    say("left group")
                elif kind == "group_kicked":
                    group_name = str(packet.get("group", "")).lower()
                    self.groups.pop(group_name, None)
                    if self.group_room == group_name: self.group_room = None
                    say("you were removed from that group")
                elif kind == "group_invite":
                    group_name, inviter = packet.get("group"), packet.get("from")
                    if isinstance(group_name, str) and isinstance(inviter, str):
                        self.group_invites[group_name.lower()] = group_name
                        say(f"\n{inviter} invited you to group {group_name}. Type /group accept {group_name}")
                        redraw_prompt()
                elif kind == "pong":
                    ping_id = packet.get("id", "")
                    started = self.pending_pings.pop(ping_id, None)
                    if started is not None:
                        say(f"ping: {round((time.monotonic() - started) * 1000)} ms")
                elif kind == "share_offer":
                    offer = packet.get("offer", {})
                    code = offer.get("id", "") if isinstance(offer, dict) else ""
                    if valid_share_offer(offer, code):
                        self.pending_shares[code] = {"from": packet.get("from"), "offer": offer}
                        resolution = offer["resolution"]
                        say(f"\n{safe_terminal_text(packet.get('from'))} wants to share their screen ({resolution[0]}x{resolution[1]}).")
                        say(f"Type /share accept {code[:6]} or /share decline {code[:6]}")
                        redraw_prompt()
                elif kind == "share_answer":
                    # Match the answer to its exact offer. A person can be viewing
                    # one share while offering another, so insertion order is not
                    # a safe way to choose a WebRTC connection.
                    share_id, answer = packet.get("id"), packet.get("answer")
                    media = self.webrtc_shares.get(share_id) if isinstance(share_id, str) else None
                    if media and isinstance(answer, dict):
                        media.call(media.remote(answer))
                elif kind == "share_stop":
                    share_id = packet.get("id", "")
                    if isinstance(share_id, str):
                        self.stop_share_id(share_id, remote=True)
                elif kind == "identity_backup_saved":
                    # Routine login backup succeeded. Avoid an async startup
                    # line here; it can arrive exactly as the first prompt opens.
                    pass
                elif kind == "sync_state":
                    self.apply_sync_state(packet)
                elif kind == "sync_saved":
                    if packet.get("kind") == "settings":
                        self.settings_saved()
                elif kind == "server_stats":
                    uptime = int(packet.get("uptime", 0))
                    say("\nWIRE SERVER STATUS")
                    say(f"version {packet.get('version', '?')}; uptime {uptime // 86400}d {(uptime % 86400) // 3600}h")
                    say(f"online {packet.get('online', 0)}; accounts {packet.get('accounts', 0)}; groups {packet.get('groups', 0)}")
                    say(f"queued packets {packet.get('queued_packets', 0)}; TURN {'enabled' if packet.get('turn') else 'disabled'}")
                elif kind == "accepted":
                    self.room_answered(packet["name"])
                    try:
                        blocked = any(item.lower() == packet["name"].lower() for item in self.contacts()["blocked"])
                    except UnreadableFile as exc:
                        self.forget_room(packet["name"], self.room_ask)
                        say(f"ignored room from {safe_terminal_text(packet['name'])}: {exc}")
                        continue
                    if blocked:
                        self.forget_room(packet["name"], self.room_ask)
                        say(f"ignored room from blocked user {packet['name']}")
                        continue
                    if not self.room_agreed(packet["name"]):
                        say(f"ignored room from {safe_terminal_text(packet['name'])}: you did not ask for it (/open {safe_terminal_text(packet['name'])})")
                        continue
                    self.room_accepted(packet["name"], packet["public"], packet["sign_public"], packet["identity_signature"])
                elif kind == "p2p_signal":
                    sender = packet.get("from")
                    if self.p2p and isinstance(sender, str) and not self.is_blocked(sender):
                        self.p2p.handle_signal(sender, packet)
                elif kind == "error":
                    message = str(packet.get("message", "error"))
                    if self.room_unanswered and message in ROOM_ERRORS:
                        self.room_not_asked(message)
                    say(f"directory: {safe_terminal_text(message)}")
        except Exception as exc:
            if self.server is sock:
                self.server = None
                if self.room_unanswered:  # lost with the connection
                    self.room_not_asked()
                if not isinstance(exc, (ConnectionError, OSError)):
                    report_background_failure("username directory connection", exc)
                if not self.closing.is_set():
                    say("\ndirectory disconnected; reconnecting in the background")
                    self.start_worker(self.reconnect_directory)

    def listen(self, port: int) -> None:
        self.require_login()
        if self.listener:
            raise ValueError("already listening")
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("0.0.0.0", port))
        listener.listen()
        self.listener = listener
        self.start_worker(self.accept_loop)
        say(f"listening on TCP {port}")

    def accept_loop(self) -> None:
        if not self.listener:
            return
        while not self.closing.is_set():
            try:
                sock, address = self.listener.accept()
                if not self.direct_handshake_slots.acquire(blocking=False):
                    sock.close()
                    continue
                with self.pending_sockets_lock:
                    self.pending_sockets.add(sock)
                self.start_worker(self.accept_incoming_peer, sock, address)
            except OSError:
                return

    def accept_incoming_peer(self, sock: socket.socket, address: tuple[str, int]) -> None:
        try:
            sock.settimeout(15)
            hello = recv_frame(sock)
            mine = self.hello()
            send_frame(sock, mine)
            peer = self.make_peer(sock, hello, mine=mine)
            sock.settimeout(None)
            say(f"incoming connection from {address[0]}")
            self.attach(peer)
        except Exception as exc:
            try:
                sock.close()
            except OSError:
                pass
            if not self.closing.is_set():
                say(f"connection refused: {safe_terminal_text(exc)}")
        finally:
            with self.pending_sockets_lock:
                self.pending_sockets.discard(sock)
            self.direct_handshake_slots.release()

    def connect(self, expected: str, host: str, port: int) -> None:
        self.require_login()
        ask = self.want_room(expected)
        try:
            sock = socket.create_connection((host, port), timeout=12)
        except Exception:
            self.forget_room(expected, ask)
            raise
        try:
            mine = self.hello()
            send_frame(sock, mine)
            peer = self.make_peer(sock, recv_frame(sock), expected, mine=mine)
            # create_connection sets a timeout. Chat sockets must stay open while idle.
            sock.settimeout(None)
            self.attach(peer)
        except Exception:
            self.forget_room(expected, ask)
            sock.close()
            raise

    def close(self) -> None:
        self.closing.set()
        if self.sync_soon or self.preferences_soon:
            # A setting changed just now; do not wait long for a dead connection.
            last = threading.Thread(target=self.sync_soon_now, daemon=True)
            last.start()
            last.join(1)
        for timer in self.typing_timers.values():
            timer.cancel()
        self.typing_timers.clear()
        for state in list(self.incoming_images.values()) + list(self.incoming_files.values()):
            close_incoming_handle(state)
            temp = state.get("temp")
            if isinstance(temp, Path):
                temp.unlink(missing_ok=True)
        for state in self.outgoing_files.values():
            if state.get("cleanup") and isinstance(state.get("path"), Path):
                state["path"].unlink(missing_ok=True)
        self.incoming_images.clear()
        self.incoming_files.clear()
        self.outgoing_files.clear()
        # Do this before sockets and the interpreter disappear; aiortc owns
        # background ICE / DTLS / RTP tasks that must be drained first.
        for media in list(self.webrtc_shares.values()):
            media.close()
        self.webrtc_shares.clear()
        self.share_peers.clear()
        for stop in list(self.share_viewer_stops.values()):
            stop.set()
        for viewer in list(self.share_viewers.values()):
            if viewer.is_alive(): viewer.join(timeout=3)
            if viewer.is_alive(): viewer.terminate()
        self.share_viewers.clear()
        self.share_viewer_stops.clear()
        with self.pending_sockets_lock:
            pending_sockets = list(self.pending_sockets)
        if self.p2p:
            self.p2p.close()
        sockets = [self.listener, self.server] + [peer.sock for peer in list(self.peers.values()) + list(self.links.values())] + pending_sockets
        for connection in sockets:
            if not connection:
                continue
            try:
                connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                connection.close()
            except OSError:
                pass
        self.listener = None
        self.server = None
        for peer in list(self.peers.values()):
            call = self.calls.pop(peer.name.lower(), None)
            if call:
                call.close()
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            with self.background_threads_lock:
                workers = [item for item in self.background_threads if item is not threading.current_thread()]
            if not workers:
                break
            for worker in workers:
                worker.join(timeout=min(0.25, max(0, deadline - time.monotonic())))

    def close_active_chat(self) -> None:
        """Close the current room while leaving Wire and the directory online."""
        if self.group_room:
            self.group_room = None
            say("group chat closed")
            return
        room_name = self.room
        if not room_name:
            say("no chat is open")
            return
        self.room = None
        peer = self.peers.pop(room_name, None)
        if peer:
            self.drop_connection(peer)
        say("chat closed")


def parse_share_resolution(value: str) -> tuple:
    """`1080p`, `1440p` or `1920x1080` -> one of STREAM_RESOLUTIONS."""
    text = value.lower()
    for width, height in STREAM_RESOLUTIONS:
        if text in (f"{height}p", f"{width}x{height}"):
            return (width, height)
    raise ValueError("--res must be one of " + ", ".join(f"{h}p" for _, h in STREAM_RESOLUTIONS))


def parse_share_options(text: str, windows=lambda: []) -> dict:
    """Parse `/share --fps 60 --window 2 --monitor 1 --audio` style options."""
    words = shlex.split(text) if text else []
    options: dict = {}
    index = 0
    while index < len(words):
        word = words[index]
        if word in ("--audio", "--no-audio"):
            options["audio"] = word == "--audio"
            index += 1
            continue
        if word not in ("--fps", "--window", "--monitor", "--quality", "--res") or index + 1 >= len(words):
            raise ValueError("use: /share [--quality auto|manual] [--res 720p|1080p|1440p|WxH] [--fps 15|24|30|60] [--window <n|title>] [--monitor <n>] [--audio|--no-audio]")
        value = words[index + 1]
        if word == "--quality":
            if value.lower() not in ("auto", "manual"):
                raise ValueError("--quality must be auto or manual")
            options["quality"] = value.lower()
        elif word == "--res":
            options["res"] = parse_share_resolution(value)
        elif word == "--fps":
            if not value.isdigit() or int(value) not in STREAM_FPS:
                raise ValueError(f"--fps must be one of {', '.join(map(str, STREAM_FPS))}")
            options["fps"] = int(value)
        elif word == "--monitor":
            if not value.isdigit() or int(value) < 1:
                raise ValueError("--monitor needs a display number, for example --monitor 2")
            options["monitor"] = int(value)
        else:
            titles = list(windows())
            if value.isdigit() and 1 <= int(value) <= len(titles):
                options["window"] = titles[int(value) - 1]
            else:
                matches = [title for title in titles if value.lower() in title.lower()]
                if not matches:
                    raise ValueError("no open window matches that; see /share windows")
                options["window"] = next((title for title in matches if title.lower() == value.lower()), matches[0])
        index += 2
    return options


HELP_SECTIONS = [
    ("CHAT", [
        ("/open <name>", "Open a private chat (/accept <name> answers a request)."),
        ("<text>", "Inside a chat, anything without a / is sent as a message."),
        ("/room <name>", "Switch to another connected chat."),
        ("/leave", "Close the current chat or group."),
        ("/peers", "People you are connected to right now."),
        ("/history <name> [ids]", "Saved messages; add ids to see message codes."),
        ("/search <words>", "Search your saved messages on this device."),
        ("/reply <code> <text>", "Reply to a message."),
        ("/react <code> <emoji>", "Add or change your reaction."),
        ("/edit <code> <text>", "Change one of your messages."),
        ("/delete <code>", "Delete one of your messages."),
    ]),
    ("FILES & MEDIA", [
        ("/send <path>", "Send an image, video, file or folder (/sendfile works too)."),
        ("/file accept|decline <code>", "Answer a file transfer."),
        ("/image accept|decline <code>", "Answer an image."),
        ("/preview <video>", "Play the first five seconds locally."),
    ]),
    ("CALLS & SCREEN SHARE", [
        ("/call", "Voice call the person in the current chat."),
        ("/acceptcall <name>", "Answer a call (/declinecall <name> to refuse)."),
        ("/hangup", "End the call. /call ann adds people to it."),
        ("/voice", "Mute, deafen, volume, devices, push-to-talk, stats."),
        ("/share", "Share your screen with the current chat."),
        ("/share --fps 60", "Pick the frame rate: 15, 24, 30 or 60."),
        ("/share windows", "List windows you can share, numbered."),
        ("/share --window <n|title>", "Share one window instead of the whole screen."),
        ("/share --monitor <n>", "Share another display."),
        ("/share --audio", "Include system sound (--no-audio to leave it out)."),
        ("/share accept|decline <code>", "Answer a screen-share request."),
        ("/share pause|resume", "Freeze or continue your outgoing picture."),
        ("/share stats", "fps, encoder, bitrate, loss and latency."),
        ("/share stop", "End your share, or stop watching theirs (/share close works too)."),
    ]),
    ("GROUPS", [
        ("/group list", "Your groups and who is online."),
        ("/group create <name> <people...>", "Start a group."),
        ("/group open|members <name>", "Open a group or list its members."),
        ("/group invite|accept|kick <group> <person>", "Manage who is in it."),
        ("/group admin|member <group> <person>", "Change someone's role."),
        ("/group pin|unpin <group> <code>", "Pin a message; /group pins <group> lists them."),
        ("/group jump <group> <code>", "Show a message in context."),
        ("/group leave <group>", "Leave a group."),
    ]),
    ("PEOPLE & SECURITY", [
        ("/discover [name]", "Find a Wire username."),
        ("/friends", "Friends, who is online, pending requests."),
        ("/friend add|accept|decline|remove <name>", "Manage friends."),
        ("/block|unblock <name>", "Block someone; /blocked lists them."),
        ("/contacts reset", "Start a new contacts file if the old one cannot be read."),
        ("/identity", "Your own safety fingerprint."),
        ("/fingerprint <name>", "Someone else's fingerprint."),
        ("/safety <name>", "Safety number shared with a connected friend."),
    ]),
    ("ACCOUNT & SETTINGS", [
        ("/signup [name] / /login [name]", "Create an account or sign in."),
        ("/logout", "Sign out but keep Wire open."),
        ("/settings", "Arrow-key settings menu; changes save automatically."),
        ("/settings delete", "Delete this device's local account data."),
        ("/private <server>", "Use a self-hosted Wire server (port 47666)."),
        ("/public", "Go back to the public directory."),
        ("/ping", "Round trip to the directory server."),
        ("/diagnose [network]", "Check audio, codecs, encoder, ICE/TURN."),
        ("/testnotify", "Send a test notification."),
        ("/server stats", "Directory health totals (no personal data)."),
        ("/checkupdate / /update", "Look for, or install, a newer version."),
        ("/exit", "Close the active chat but keep Wire open."),
        ("/quit", "Close Wire."),
    ]),
]

HELP_DETAILS = {
    "share": """/share - share your screen with the person in the current chat

  /share                         automatic quality (default; see below)
  /share --quality auto          pick and keep adjusting the best resolution/fps
  /share --quality manual        use the resolution/fps from /settings
  /share --res 1080p             fixed resolution (360p-2160p or WxH); turns auto off
  /share --fps 60                15, 24, 30 or 60 frames per second; turns auto off
  /share windows                 numbered list of windows you can share
  /share --window 3              share window number 3 from that list
  /share --window "notepad"      or any part of its title
  /share --monitor 2             share display 2
  /share --audio                 send system sound with the picture
  /share --no-audio              leave system sound out
  /share stats                   capture/encode fps, encoder, bitrate, loss, RTT, latency
  /share pause | resume | stop

Options can be combined: /share --window 2 --fps 60 --audio
Automatic quality probes the link and encoder at the start (bandwidth,
hardware vs CPU encoder) and picks from 1440p60, 1080p60, 1080p30, 900p30,
720p30, 540p30; it steps down on sustained loss, delay or encoder overrun and
back up after a stable period. /share stats shows the level, e.g. auto: 1080p60.
It follows the "auto" share profile in /settings.
The GPU encoder (NVENC, AMF, Quick Sync or VAAPI) is used when it works,
otherwise x264. On a weak connection the bitrate drops first, then the
resolution, so the picture gets softer instead of freezing.
System audio: Windows WASAPI loopback; Linux records the default output's
monitor through PipeWire or PulseAudio. Wayland needs wf-recorder.""",
    "send": """/send <path> - send an image, video, file or folder

  /send ~/Pictures/cat.png       images go through the image flow
  /send report.pdf               anything else is an encrypted file transfer
  /file accept 3f2a              the receiver answers with the code shown""",
    "group": """/group - group chats

  /group list                    your groups
  /group create band ann bob     create "band" with ann and bob
  /group open band               chat in it; plain text goes to everyone
  /group invite band carol       invite, accept, kick, admin, member
  /group pin band 9c1e           pin a message; /group pins band lists them
  /group leave band""",
    "call": """/call - voice calls (Opus 48 kHz, echo/noise cancelling)

  /call                          call the person in the current chat
  /call ann bob                  add people: group voice, everyone hears everyone
  /acceptcall ann                answer; /declinecall ann refuses
  /hangup                        end the call
  /voice                         see help voice for mute, devices, push-to-talk""",
    "voice": """/voice - during and around calls

  /voice stats                   codec, bitrate, loss, jitter, rtt, latency
  /voice mute | unmute           stop sending your microphone
  /voice deafen | undeafen       silence everyone (also mutes you)
  /voice volume ann 150          per-person volume, 0-200 %
  /voice ptt f8                  push-to-talk key (f1-f24, a letter, space, ctrl_r...)
  /voice ptt off                 always on: sends only while you speak
  /voice devices                 list microphones and speakers
  /voice input 3 | output 5      choose devices (unplugged headset falls back)
On Wayland the push-to-talk key only works while an X11 window has the focus,
and without XWayland not at all. /voice ptt off works everywhere.
Echo cancellation, noise removal and auto volume are in /settings.""",
    "history": """/history <name> [ids]

  /history ann                   saved messages with ann
  /history ann ids               same, with codes for /reply /react /edit /delete""",
    "friend": """friend add|accept|decline|remove <name>

  friend add ann                 send a request
  friends                        see who is online and pending requests""",
    "settings": """/settings - arrow-key menu, changes save automatically

  Up/Down choose, Left/Right change, Enter or Esc leaves.
  Screen share defaults live here: source (monitor or window), resolution,
  frame rate, bitrate, codec, hardware encoding and system audio.
  /settings delete removes this device's local account data.""",
    "diagnose": """/diagnose [network]

  /diagnose                      client, codecs, GPU encoder, audio devices
  /diagnose network              also tests real ICE, STUN and TURN candidates""",
}
HELP_ALIASES = {"mute": "voice", "deafen": "voice", "sendfile": "send", "file": "send", "image": "send", "acceptcall": "call", "declinecall": "call",
                "hangup": "call", "friends": "friend", "setting": "settings"}


def render_help(topic: str = "") -> str:
    """Grouped command list with aligned columns, or details for one command."""
    topic = topic.strip().lstrip("/").lower()
    if topic:
        key = HELP_ALIASES.get(topic, topic)
        if key in HELP_DETAILS:
            return HELP_DETAILS[key]
        rows = [(usage, text) for _, entries in HELP_SECTIONS for usage, text in entries
                if re.search(rf"(^|[ /|]){re.escape(topic)}\b", usage)]
        if not rows:
            return f"no help for {topic}; type /help for the full list"
        width = max(len(usage) for usage, _ in rows)
        return "\n".join(f"  {usage:<{width}}  {text}" for usage, text in rows)
    width = min(34, max(len(usage) for _, entries in HELP_SECTIONS for usage, _ in entries))
    lines = ["WIRE HELP", ""]
    for title, entries in HELP_SECTIONS:
        lines.append(title)
        for usage, text in entries:
            if len(usage) > width:
                lines.append(f"  {usage}")
                lines.append(f"  {'':<{width}}  {text}")
            else:
                lines.append(f"  {usage:<{width}}  {text}")
        lines.append("")
    lines.append("help <command> shows examples, for example: help share")
    return "\n".join(lines)


HELP = render_help()


def main() -> None:
    if len(sys.argv) > 1 and sys.argv[1] in ("--version", "-V"):
        print(wire_version())
        return
    if len(sys.argv) > 1 and sys.argv[1] in ("--help", "-h"):
        print(render_help(" ".join(sys.argv[2:])))
        return
    enable_terminal_color()
    global LOCAL_DIRECTORY
    LOCAL_DIRECTORY = LocalDirectory()
    if local_directory_requested():
        LOCAL_DIRECTORY.ensure(starting=True)
    try:
        run_client()
    finally:
        LOCAL_DIRECTORY.stop()


def run_client() -> None:
    app = Wire()
    print(f"wire  {wire_version()}\ntype /help")
    # Do not make startup depend on GitHub being reachable. The background
    # check reports only a newer version; use /update for its full result.
    threading.Thread(target=check_for_update, kwargs={"quiet": True}, daemon=True).start()
    # Some Windows launchers provide stdin/stdout but not a full console
    # screen buffer.  prompt_toolkit cannot attach there, so use normal
    # input() rather than crashing before Wire can start.
    load_prompt_toolkit()
    try:
        typing_toolbar = ConditionalContainer(
            Window(content=FormattedTextControl(text=app.typing_label), height=1),
            filter=Condition(lambda: bool((app.room or app.voice_hub) and app.typing_label())),
        )
        session = PromptSession(top_toolbar=typing_toolbar) if PromptSession else None
    except Exception:
        session = None
    global SAFE_PROMPT_ACTIVE, PROMPT_APPLICATION, PROMPT_WAITING, PROMPT_REFRESH_TIMER
    dumb_prompt = bool(session and is_dumb_terminal and is_dumb_terminal())
    SAFE_PROMPT_ACTIVE = session is not None and not dumb_prompt
    if SAFE_PROMPT_ACTIVE:
        PROMPT_APPLICATION = session.app
        # Typing packets and their expiry timers run on worker threads. Never
        # mutate prompt_toolkit's renderer from those threads directly.
        app.typing_notifier = refresh_prompt_display
        def announce_typing(_buffer: object) -> None:
            try:
                app.send_typing()
            except (OSError, ConnectionError):
                pass
        session.default_buffer.on_text_changed += announce_typing
    stdout_context = patch_stdout(raw=True) if SAFE_PROMPT_ACTIVE and patch_stdout else None
    if stdout_context:
        stdout_context.__enter__()
    try:
        while True:
            try:
                room_peer = app.peers.get(app.room or "")
                prompt = app.name or "wire"
                global ACTIVE_PROMPT
                ACTIVE_PROMPT = prompt
                flush_pending_output()
                if session:
                    # Incoming messages print above the prompt, then this redraws
                    # whatever the person was already typing without losing it.
                    PROMPT_WAITING = True
                    try:
                        line = session.prompt(f"{prompt} > ").strip()
                    finally:
                        PROMPT_WAITING = False
                else:
                    line = input(f"{prompt} > ").strip()
            except (EOFError, KeyboardInterrupt):
                print()
                break
            if not line:
                continue
            # A room is normal chat: plain text goes straight to the active person.
            # Prefix commands with / while inside a room, for example /leave.
            room_peer = app.peers.get(app.room or "")
            if not line.startswith("/") and (app.group_room or room_peer):
                app.room_wanted = ""  # they went on writing here, so do not switch under their fingers
            if app.group_room and not line.startswith("/"):
                try:
                    app.send_group_message(app.group_room, line)
                except (OSError, ConnectionError, ValueError) as exc:
                    print(f"error: {exc}")
                continue
            if room_peer and not line.startswith("/"):
                try:
                    app.send_message(room_peer, line)
                except (OSError, ConnectionError, ValueError) as exc:
                    print(f"error: {exc}")
                continue
            if line.startswith("/"):
                line = line[1:]
            # An asynchronous status update can coincide with a bare slash.
            # Do not let that turn into an empty command and crash Wire.
            if not line.strip():
                continue
            command, *rest = line.split(maxsplit=1)
            argument = rest[0] if rest else ""
            try:
                if command == "help":
                    print(render_help(argument))
                elif command == "settings":
                    pieces = argument.split()
                    if not pieces:
                        app.settings_menu()
                    elif pieces == ["delete"]:
                        app.delete_account()
                        break
                    else:
                        raise ValueError("use: /settings (use the arrow-key menu); /settings delete deletes your local account")
                elif command == "signup":
                    app.signup(argument or input("username: ").strip())
                elif command == "login":
                    name = argument or input("username: ").strip()
                    if app.name and name.lower() != app.name.lower():
                        # The open rooms belong to this account: the others would go on seeing its name.
                        raise ValueError(f"signed in as {app.name}; type /logout first")
                    app.login(name)
                elif command == "private":
                    if not argument:
                        configured = load_directory_config()
                        if configured["mode"] == "private":
                            print(f"private server: {configured['host']}:{configured['port']}")
                        else:
                            raise ValueError("use: /private <server-ip-or-name>[:port]")
                    else:
                        host, port = parse_directory_endpoint(argument)
                        app.switch_directory("private", host, port)
                elif command == "public":
                    app.switch_directory("public", DEFAULT_DIRECTORY_HOST, DEFAULT_DIRECTORY_PORT)
                elif command == "discover":
                    app.server_send({"type": "discover", "query": argument})
                elif command == "friends":
                    app.show_friends()
                elif command == "friend":
                    friend_parts = argument.split(maxsplit=1)
                    if len(friend_parts) != 2:
                        raise ValueError("use: /friend add|accept|decline|remove <username>")
                    action, username = friend_parts
                    if action == "add":
                        app.server_send({"type": "friend_request", "to": username})
                    elif action in ("accept", "decline"):
                        app.server_send({"type": f"friend_{action}", "from": username})
                    elif action == "remove":
                        app.server_send({"type": "friend_remove", "name": username})
                    else:
                        raise ValueError("use: /friend add|accept|decline|remove <username>")
                elif command == "block":
                    app.edit_contact("blocked", argument, add=True)
                    print(f"blocked: {argument}")
                elif command == "unblock":
                    app.edit_contact("blocked", argument, add=False)
                    print(f"unblocked: {argument}")
                elif command == "contacts":
                    if argument.strip().lower() != "reset":
                        raise ValueError("use: /contacts reset (starts a new contacts file when the old one cannot be read)")
                    app.reset_contacts()
                elif command == "blocked":
                    print("\n".join(app.contacts()["blocked"]) or "no blocked users")
                elif command == "history":
                    if not argument:
                        raise ValueError("use: history <username>")
                    pieces = argument.split()
                    if len(pieces) not in (1, 2) or (len(pieces) == 2 and pieces[1] != "ids"):
                        raise ValueError("use: /history <username> [ids]")
                    app.show_history(pieces[0], show_ids=len(pieces) == 2)
                elif command == "search":
                    app.search_history(argument)
                elif command == "group":
                    pieces = argument.split()
                    if not pieces or pieces[0] == "list":
                        app.groups.clear()
                        app.server_send({"type": "group_list"})
                    elif pieces[0] == "create" and len(pieces) >= 2:
                        app.server_send({"type": "group_create", "name": pieces[1], "members": pieces[2:]})
                    elif pieces[0] == "open" and len(pieces) == 2:
                        group = app.groups.get(pieces[1].lower())
                        if not group:
                            # Right after login the group list may not have arrived yet.
                            app.server_send({"type": "group_list"})
                            deadline = time.monotonic() + 5
                            while not group and time.monotonic() < deadline:
                                time.sleep(0.1)
                                group = app.groups.get(pieces[1].lower())
                        if not group:
                            raise ValueError(f"no group named {pieces[1]}; /group list shows yours")
                        app.group_room = group["name"].lower()
                        app.room = None
                        app.room_wanted = ""
                        print(f"group open: {group['name']} (type normally; /group leave {group['name']} to leave)")
                        app.show_group_members(group)
                        app.show_history(f"group-{group['name']}")
                    elif pieces[0] == "members" and len(pieces) == 2:
                        group = app.groups.get(pieces[1].lower())
                        if not group:
                            raise ValueError("unknown group; use /group list first")
                        app.show_group_members(group)
                    elif pieces[0] in ("add", "invite") and len(pieces) == 3:
                        app.server_send({"type": "group_invite", "group": pieces[1], "member": pieces[2]})
                    elif pieces[0] == "accept" and len(pieces) == 2:
                        app.server_send({"type": "group_accept_invite", "group": pieces[1]})
                    elif pieces[0] == "kick" and len(pieces) == 3:
                        app.server_send({"type": "group_kick", "group": pieces[1], "member": pieces[2]})
                    elif pieces[0] in ("admin", "member") and len(pieces) == 3:
                        app.server_send({"type": "group_admin", "group": pieces[1], "member": pieces[2], "enabled": pieces[0] == "admin"})
                    elif pieces[0] in ("pin", "unpin") and len(pieces) == 3:
                        app.group_pin(pieces[1], pieces[2], remove=pieces[0] == "unpin")
                    elif pieces[0] == "pins" and len(pieces) == 2:
                        app.show_group_pins(pieces[1])
                    elif pieces[0] == "jump" and len(pieces) == 3:
                        app.jump_group_message(pieces[1], pieces[2])
                    elif pieces[0] == "leave" and len(pieces) == 2:
                        app.server_send({"type": "group_leave", "group": pieces[1]})
                    else:
                        raise ValueError("use: /group create <name> <people...> | list | open|members <name> | invite <name> <user> | accept <name> | kick <name> <user> | admin|member <name> <user> | pin|unpin <name> <message-code> | pins <name> | jump <name> <message-code> | leave <name>")
                elif command == "send":
                    room_peer = app.peers.get(app.room or "")
                    if not room_peer:
                        raise ValueError("open a room before sending a file")
                    if not argument:
                        raise ValueError("use: /send <file, image, video, or folder path>")
                    app.send_attachment(room_peer, argument)
                elif command == "sendfile":
                    room_peer = app.peers.get(app.room or "")
                    if not room_peer:
                        raise ValueError("open a room before sending a file")
                    if not argument:
                        raise ValueError("use: /sendfile <file path>")
                    app.send_attachment(room_peer, argument)
                elif command in ("reply", "react", "edit", "delete"):
                    room_peer = app.peers.get(app.room or "")
                    if not room_peer:
                        raise ValueError("open a room first")
                    pieces = argument.split(maxsplit=1)
                    if not pieces:
                        raise ValueError(f"use: /{command} <message-code>" + (" <text>" if command != "delete" else ""))
                    if command == "delete":
                        app.delete_message(room_peer, pieces[0])
                    elif len(pieces) != 2:
                        raise ValueError(f"use: /{command} <message-code> <text>")
                    elif command == "reply":
                        app.reply_message(room_peer, pieces[0], pieces[1])
                    elif command == "react":
                        app.react_message(room_peer, pieces[0], pieces[1])
                    else:
                        app.edit_message(room_peer, pieces[0], pieces[1])
                elif command == "file":
                    pieces = argument.split(maxsplit=1)
                    if len(pieces) != 2 or pieces[0] not in ("accept", "decline", "resume"):
                        raise ValueError("use: /file accept|decline|resume <code>")
                    if pieces[0] == "resume":
                        app.resume_file(pieces[1])
                    else:
                        app.answer_file_offer(pieces[1], accept=pieces[0] == "accept")
                elif command == "preview":
                    if not argument:
                        raise ValueError("use: /preview <video path>")
                    app.preview_video(argument)
                elif command == "share":
                    pieces = argument.split(maxsplit=1)
                    if not pieces or pieces[0].startswith("--"):
                        room_peer = app.peers.get(app.room or "")
                        if not room_peer:
                            raise ValueError("open a room before sharing your screen")
                        app.start_share(room_peer, parse_share_options(argument, app.share_windows))
                    elif pieces == ["windows"]:
                        app.list_share_windows()
                    elif len(pieces) == 2 and pieces[0] in ("accept", "decline"):
                        app.answer_share_offer(pieces[1], accept=pieces[0] == "accept")
                    elif pieces in (["stop"], ["close"]):
                        app.stop_screen_share()
                    elif pieces == ["stats"]:
                        app.show_share_stats()
                    elif pieces == ["pause"]:
                        app.pause_screen_share(True)
                    elif pieces == ["resume"]:
                        app.pause_screen_share(False)
                    else:
                        raise ValueError("use: /share [--fps 60] [--window <n|title>] [--monitor <n>] [--audio|--no-audio] | /share windows | /share accept|decline <code> | /share pause|resume|stop|stats")
                elif command == "ping":
                    ping_id = uuid.uuid4().hex
                    app.pending_pings[ping_id] = time.monotonic()
                    app.server_send({"type": "ping", "id": ping_id})
                elif command == "diagnose":
                    if argument not in ("", "network"):
                        raise ValueError("use: /diagnose or /diagnose network")
                    app.diagnose(network=argument == "network")
                elif command == "update":
                    print("Wire will close, then install the newest version in a separate window.")
                    start_update_after_exit()
                    break
                elif command == "checkupdate":
                    check_for_update()
                elif command == "testnotify":
                    toast("Wire notifications are working.")
                    print("sent Windows notification test")
                elif command == "image":
                    room_peer = app.peers.get(app.room or "")
                    pieces = argument.split(maxsplit=1)
                    if not room_peer or len(pieces) != 2 or pieces[0] not in ("accept", "decline"):
                        raise ValueError("use: /image accept <code> or /image decline <code>")
                    app.answer_image_offer(room_peer, pieces[1], accept=pieces[0] == "accept")
                elif command == "call" and argument.strip().lower() == "stats":
                    app.show_call_stats()
                elif command == "voice":
                    app.voice_command(argument, room_peer)
                elif command == "call":
                    # /call adds people to the current call: mesh group voice.
                    if argument:
                        targets = [app.peers.get(name.lower()) for name in argument.split()]
                        if not all(targets):
                            raise ValueError("use: /call [name ...] (each person must be connected)")
                    else:
                        targets = [app.peers.get(app.room or "")]
                        if not targets[0]:
                            raise ValueError("open a room before calling")
                    for target in targets:
                        app.request_call(target)
                elif command == "acceptcall":
                    peer = app.peers.get(argument.lower())
                    if not peer:
                        raise ValueError("that person is not in a room")
                    app.accept_call(peer)
                elif command == "declinecall":
                    peer = app.peers.get(argument.lower())
                    if not peer:
                        raise ValueError("that person is not in a room")
                    app.call_requests.pop(peer.name.lower(), None)
                    peer.send_voice_frame({"kind": "end"})
                    print("voice call declined")
                elif command == "hangup":
                    app.hang_up()
                elif command == "server":
                    pieces = argument.split()
                    if pieces == ["stats"]:
                        app.server_send({"type": "server_stats"})
                        continue
                    raise ValueError("use /private <server-ip-or-name> or /public; /server stats shows health")
                elif command == "open":
                    if not argument:
                        raise ValueError("use: open <username>")
                    if app.name:
                        app.contacts()  # says so when the block list cannot be read
                    if app.is_blocked(argument):
                        raise ValueError("unblock that user before opening a room")
                    app.ask_room(argument, {"type": "open", "to": argument})
                elif command == "accept":
                    if app.name:
                        app.contacts()  # says so when the block list cannot be read
                    if app.is_blocked(argument):
                        raise ValueError("unblock that user before accepting")
                    public = app.requests.get(argument.lower())
                    if not public:
                        raise ValueError("no pending request from that user")
                    app.ask_room(argument, {"type": "accept", "from": argument})
                elif command == "listen":
                    app.listen(int(argument or PORT))
                elif command == "connect":
                    pieces = argument.split()
                    if len(pieces) not in (2, 3):
                        raise ValueError("use: connect <username> <ip-or-host> [port]")
                    app.connect(pieces[0], pieces[1], int(pieces[2]) if len(pieces) == 3 else PORT)
                elif command == "msg":
                    user, text = argument.split(maxsplit=1)
                    peer = app.peers.get(user.lower())
                    if not peer:
                        raise ValueError(f"not connected to {user}")
                    app.send_message(peer, text)
                elif command == "peers":
                    if not app.peers:
                        print("no peers")
                    for peer in app.peers.values():
                        here = "  (current chat)" if app.room == peer.name.lower() else ""
                        print(f"  {peer.name}{here}")
                elif command == "room":
                    peer = app.peers.get(argument.lower())
                    if not peer:
                        raise ValueError("not connected to that user")
                    app.room = peer.name.lower()
                    app.group_room = None
                    app.room_wanted = ""
                    print(f"room open: {peer.name}")
                elif command == "leave":
                    if app.group_room:
                        app.group_room = None
                        print("group closed")
                    else:
                        app.room = None
                        print("room closed")
                elif command == "identity":
                    app.require_login()
                    print(fingerprint(app.public))
                elif command == "fingerprint":
                    peer = app.peers.get(argument.lower())
                    if not peer:
                        raise ValueError("not connected to that user")
                    print(fingerprint(peer.public_key))
                elif command == "safety":
                    peer = app.peers.get(argument.lower())
                    if not peer or not peer.sign_public:
                        raise ValueError("open a direct room with that user first")
                    print(f"safety number with {peer.name}: "
                          f"{safety_number(app.public, app.sign_public, peer.public_key, peer.sign_public)}")
                    print("they should see the same number; if not, someone is in the middle")
                    print("forward secrecy: " + ("on" if peer.forward_secret else "off (old Wire on their side)"))
                elif command == "exit":
                    app.close_active_chat()
                elif command == "logout":
                    if not app.name:
                        raise ValueError("not signed in")
                    who = app.name
                    app.close()
                    app = Wire()
                    if SAFE_PROMPT_ACTIVE:
                        app.typing_notifier = refresh_prompt_display
                    print(f"signed out of {who}")
                elif command == "quit":
                    break
                else:
                    print("unknown command; open a chat to send messages, or type /help")
            except (ValueError, OSError, ConnectionError) as exc:
                print(f"error: {exc}")
    finally:
        with PROMPT_REFRESH_LOCK:
            if PROMPT_REFRESH_TIMER is not None:
                PROMPT_REFRESH_TIMER.cancel()
                PROMPT_REFRESH_TIMER = None
        app.close()
        PROMPT_APPLICATION = None
        PROMPT_WAITING = False
        if stdout_context:
            stdout_context.__exit__(*sys.exc_info())


if __name__ == "__main__":
    mp.freeze_support()
    main()
