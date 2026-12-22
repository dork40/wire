"""Headless multi-client harness: a private wire-server plus scripted wire clients.

Each client gets its own XDG_DATA_HOME so it never touches real accounts.
Clients run without a controlling tty, so wire.py falls back to input() and
getpass reads from stdin.
"""
import os
import queue
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PY = os.environ.get("WIRE_TEST_PYTHON", sys.executable)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    def __init__(self, port=None, state_dir=None, env=None):
        self.port = port or free_port()
        self.dir = Path(state_dir or tempfile.mkdtemp(prefix="wire-srv-"))
        self.env = env or {}
        self.proc = None

    def start(self):
        env = dict(os.environ, WIRE_HOST="127.0.0.1", WIRE_PORT=str(self.port),
                   WIRE_STATE=str(self.dir / "state.json"), **self.env)
        self.proc = subprocess.Popen([PY, str(ROOT / "wire-server.py")], env=env, cwd=self.dir,
                                     stdout=open(self.dir / "server.log", "ab"), stderr=subprocess.STDOUT,
                                     start_new_session=True)
        deadline = time.time() + 15
        while time.time() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), 0.3).close()
                return self
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("server did not start: " + (self.dir / "server.log").read_text()[-2000:])

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()


class Client:
    def __init__(self, name, server, home=None, env=None, password="correct horse battery 9", root=None):
        self.root = Path(root or ROOT)
        self.name = name
        self.server = server
        self.home = Path(home or tempfile.mkdtemp(prefix=f"wire-{name}-"))
        self.password = password
        self.env = env or {}
        self.command = [PY, str(self.root / "wire.py")]
        self.lines = []
        self.q = queue.Queue()
        self.proc = None

    def start(self):
        env = dict(os.environ, XDG_DATA_HOME=str(self.home / "data"), XDG_CONFIG_HOME=str(self.home / "cfg"),
                   HOME=str(self.home), PYTHONUNBUFFERED="1", WIRE_NO_UPDATE_CHECK="1",
                   PULSE_SINK="wire_test_null")
        env.update(self.env)
        self.proc = subprocess.Popen(self.command, env=env, cwd=self.home,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                     text=True, bufsize=1, start_new_session=True)
        threading.Thread(target=self._reader, daemon=True).start()
        return self

    def _reader(self):
        for line in self.proc.stdout:
            self.lines.append(line.rstrip("\n"))
            self.q.put(line)

    def send(self, text):
        try:
            self.proc.stdin.write(text + "\n")
            self.proc.stdin.flush()
        except OSError as exc:  # BrokenPipeError on Linux, EINVAL on Windows
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                raise exc from None  # still running: a real I/O error
            time.sleep(0.2)  # let the reader thread drain the traceback
            raise RuntimeError(f"{self.name}: wire client exited (code {self.proc.returncode}) before {text.split()[0]!r}; "
                               "missing deps? set WIRE_TEST_PYTHON to an env with `pip install .`; tail:\n"
                               + "\n".join(self.lines[-20:])) from None

    def output(self):
        return "\n".join(self.lines)

    def mark(self):
        return len(self.lines)

    def wait(self, needle, timeout=20, since=0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            joined = "\n".join(self.lines[since:])
            if (needle(joined) if callable(needle) else needle.lower() in joined.lower()):
                return joined
            time.sleep(0.1)
        raise AssertionError(f"{self.name}: timed out waiting for {needle!r}; tail:\n" + "\n".join(self.lines[-40:]))

    def cmd(self, text, expect=None, timeout=20):
        m = self.mark()
        self.send(text)
        if expect:
            return self.wait(expect, timeout, since=m)
        time.sleep(0.5)
        return "\n".join(self.lines[m:])

    def private(self):
        return self.cmd(f"/private 127.0.0.1:{self.server.port}", timeout=20)

    def signup(self):
        m = self.mark()
        self.private()
        self.send(f"signup {self.name}")
        self.send(self.password)
        self.send(self.password)
        self.wait("made user", 40, m)
        return self.login()

    def login(self):
        m = self.mark()
        self.send(f"login {self.name}")
        self.send(self.password)
        out = self.wait(lambda t: "signed in" in t.lower() and "directory" in t.lower().split("signed in", 1)[1], 40, m)
        # "directory online" can print before the server has stored the account,
        # so a friend request sent right away may hit "cannot be added". A
        # /friends round-trip is only answered after the login is registered.
        self.cmd("/friends", lambda t: "FRIENDS" in t, 20)
        return out

    def stop(self):
        if self.proc and self.proc.poll() is None:
            try:
                self.send("/quit")
                self.proc.wait(5)
            except Exception:
                self.proc.kill()


def udp_ports(pid) -> list[int]:
    out = subprocess.run(["ss", "-unapH"], capture_output=True, text=True).stdout
    ports = []
    for line in out.splitlines():
        if f"pid={pid}," in line:
            try:
                ports.append(int(line.split()[3].rsplit(":", 1)[1]))
            except (IndexError, ValueError):
                pass
    return sorted(set(ports))


class UdpBlock:
    """Drop UDP to/from the given local ports with nftables (needs passwordless sudo)."""

    TABLE = "wiretest"

    def __init__(self, ports=None, all_udp_except=None):
        self.ports, self.except_ports = ports, all_udp_except

    def _nft(self, *args, check=True):
        return subprocess.run(["sudo", "-n", "nft", *args], capture_output=True, text=True, check=check)

    def __enter__(self):
        self._nft("add", "table", "inet", self.TABLE)
        self._nft("add", "chain", "inet", self.TABLE, "out", "{ type filter hook output priority -10 ; }")
        if self.ports:
            ports = ", ".join(map(str, self.ports))
            self._nft("add", "rule", "inet", self.TABLE, "out", "udp", "sport", "{ " + ports + " }", "drop")
            self._nft("add", "rule", "inet", self.TABLE, "out", "udp", "dport", "{ " + ports + " }", "drop")
        else:
            keep = ", ".join(map(str, self.except_ports or [53]))
            self._nft("add", "rule", "inet", self.TABLE, "out", "udp", "dport", "!=", "{ " + keep + " }",
                      "udp", "sport", "!=", "{ " + keep + " }", "drop")
        return self

    def __exit__(self, *exc):
        self._nft("delete", "table", "inet", self.TABLE, check=False)
