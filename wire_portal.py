"""Wayland screen capture through xdg-desktop-portal ScreenCast + PipeWire.

The portal hands us a PipeWire node; GStreamer's pipewiresrc receives the
compositor's frames as DMA-BUFs and a VA-API post-processor scales and
converts them to NV12 on the GPU. Only the small NV12 result (1.5 bytes per
pixel at the share size) ever reaches the CPU, which can pass it straight to
the VA-API H.264 encoder. That replaces wf-recorder's CPU screencopy path,
which read back every full-resolution frame and slowed the sharer's games.

The portal shows its picker once; the restore token it returns is saved so
later shares of the same screen start without a dialog.
"""
import os
import secrets
import shutil
import subprocess
from pathlib import Path

try:
    from jeepney import DBusAddress, new_method_call
    from jeepney.bus_messages import MatchRule, message_bus
    from jeepney.io.blocking import open_dbus_connection
except ImportError:  # optional: only needed for the portal path
    open_dbus_connection = None

PORTAL = DBusAddress("/org/freedesktop/portal/desktop", bus_name="org.freedesktop.portal.Desktop",
                     interface="org.freedesktop.portal.ScreenCast")
SOURCE_MONITOR, SOURCE_WINDOW = 1, 2
CURSOR_HIDDEN, CURSOR_EMBEDDED, CURSOR_METADATA = 1, 2, 4
PERSIST_UNTIL_REVOKED = 2


class PortalError(RuntimeError):
    pass


def token_path():
    base = os.environ.get("XDG_STATE_HOME") or os.path.join(os.path.expanduser("~"), ".local", "state")
    return Path(base) / "wire" / "screencast-restore-token"


def _variant_value(value):
    """jeepney returns a{sv} values as (signature, value) pairs."""
    return value[1] if isinstance(value, tuple) and len(value) == 2 and isinstance(value[0], str) else value


def parse_streams(results):
    """[(node_id, {"size": (w, h), ...})] from a Start response."""
    streams = []
    for node, props in _variant_value(results.get("streams", ("a(ua{sv})", []))) or []:
        streams.append((int(node), {key: _variant_value(value) for key, value in props.items()}))
    return streams


def gst_element_available(name):
    if not shutil.which("gst-inspect-1.0"):
        return False
    try:
        return subprocess.run(["gst-inspect-1.0", "--exists", name], capture_output=True, timeout=5).returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def available():
    """True when the portal path can work: D-Bus session, jeepney and GStreamer pipewiresrc."""
    if os.name == "nt" or open_dbus_connection is None or not os.environ.get("WAYLAND_DISPLAY"):
        return False
    if os.environ.get("WIRE_WAYLAND_CAPTURE", "").lower() in ("wf-recorder", "screencopy"):
        return False
    return bool(shutil.which("gst-launch-1.0")) and gst_element_available("pipewiresrc")


def va_postproc_element(render_node=None):
    """GStreamer VA post-processor for a DRM render node (vapostproc is the first device)."""
    names = []
    if render_node:
        names.append(f"varender{os.path.basename(render_node).replace('render', '')}postproc")
    names.append("vapostproc")
    for name in names:
        if gst_element_available(name):
            return name
    return None


def stream_target(node, props):
    """pipewiresrc target: PipeWire >= 0.3.64 wants the object serial, not the id."""
    serial = (props or {}).get("pipewire-serial")
    return f"target-object={int(serial)}" if serial is not None else f"path={int(node)}"


def gst_command(fd, target, width, height, fps, postproc=None):
    """pipewiresrc -> (GPU scale/convert to NV12) -> raw NV12 frames on stdout."""
    source = ["pipewiresrc", f"fd={fd}", target, "do-timestamp=true", "keepalive-time=1000", "!",
              # The compositor delivers frames at the display rate (165 Hz on
              # this laptop); drop extras before they cost any conversion.
              "videorate", "drop-only=true", f"max-rate={int(fps)}", "!"]
    if postproc:
        convert = [postproc, "add-borders=true", "!",
                   f"video/x-raw,format=NV12,width={width},height={height}", "!"]
    else:
        convert = ["videoconvert", "!", "videoscale", "add-borders=true", "!",
                   f"video/x-raw,format=NV12,width={width},height={height}", "!"]
    return ["gst-launch-1.0", "-q", *source, *convert, "fdsink", "fd=1", "sync=false"]


class PortalScreenCast:
    """One ScreenCast session; keep it open for as long as frames are needed."""

    def __init__(self, source_types=SOURCE_MONITOR, cursor_mode=CURSOR_EMBEDDED, timeout=120):
        if open_dbus_connection is None:
            raise PortalError("the screen-cast portal needs the jeepney package")
        self.timeout = timeout
        self.connection = open_dbus_connection(bus="SESSION", enable_fds=True)
        self.sender = self.connection.unique_name[1:].replace(".", "_")
        self.session = None
        self.streams = []
        self.restore_token = None
        try:
            self._start(source_types, cursor_mode)
        except Exception:
            self.close()
            raise

    def _property(self, name):
        message = new_method_call(DBusAddress(PORTAL.object_path, bus_name=PORTAL.bus_name,
                                              interface="org.freedesktop.DBus.Properties"),
                                  "Get", "ss", (PORTAL.interface, name))
        return _variant_value(self.connection.send_and_get_reply(message, timeout=10).body[0])

    def _request(self, method, signature, args, options):
        token = "wire" + secrets.token_hex(6)
        path = f"/org/freedesktop/portal/desktop/request/{self.sender}/{token}"
        rule = MatchRule(type="signal", interface="org.freedesktop.portal.Request", member="Response", path=path)
        self.connection.send_and_get_reply(message_bus.AddMatch(rule), timeout=10)
        options = dict(options, handle_token=("s", token))
        with self.connection.filter(rule) as responses:
            reply = self.connection.send_and_get_reply(new_method_call(PORTAL, method, signature, (*args, options)),
                                                       timeout=10)
            if reply.header.message_type.name == "error":
                raise PortalError(f"{method} failed: {reply.body}")
            response = self.connection.recv_until_filtered(responses, timeout=self.timeout)
        code, results = response.body
        if code == 1:
            raise PortalError("screen sharing was cancelled in the portal dialog")
        if code != 0:
            raise PortalError(f"{method} was refused by the screen-cast portal")
        return results

    def _start(self, source_types, cursor_mode):
        cursor_modes = int(self._property("AvailableCursorModes") or 0)
        results = self._request("CreateSession", "a{sv}", (),
                                {"session_handle_token": ("s", "wire" + secrets.token_hex(6))})
        self.session = _variant_value(results["session_handle"])
        options = {"types": ("u", source_types), "multiple": ("b", False),
                   "persist_mode": ("u", PERSIST_UNTIL_REVOKED)}
        if cursor_modes & cursor_mode:
            options["cursor_mode"] = ("u", cursor_mode)
        saved = token_path()
        if saved.exists():
            options["restore_token"] = ("s", saved.read_text().strip())
        self._request("SelectSources", "oa{sv}", (self.session,), options)
        results = self._request("Start", "osa{sv}", (self.session, ""), {})
        self.streams = parse_streams(results)
        if not self.streams:
            raise PortalError("the screen-cast portal returned no stream")
        token = _variant_value(results.get("restore_token")) if "restore_token" in results else None
        if token:
            self.restore_token = token
            try:
                saved.parent.mkdir(parents=True, exist_ok=True)
                saved.write_text(token)
                os.chmod(saved, 0o600)
            except OSError:
                pass

    def open_pipewire_remote(self):
        """A PipeWire socket fd that only exposes this session's streams."""
        reply = self.connection.send_and_get_reply(
            new_method_call(PORTAL, "OpenPipeWireRemote", "oa{sv}", (self.session, {})), timeout=10)
        if reply.header.message_type.name == "error":
            raise PortalError(f"OpenPipeWireRemote failed: {reply.body}")
        return reply.body[0].to_raw_fd()

    def close(self):
        try:
            if self.session:
                self.connection.send(new_method_call(
                    DBusAddress(self.session, bus_name=PORTAL.bus_name, interface="org.freedesktop.portal.Session"),
                    "Close"))
        except Exception:
            pass
        try:
            self.connection.close()
        except Exception:
            pass
