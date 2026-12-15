"""Drive two real Wire terminals against a local directory and record what they print.

Developer tool for the "the look must not change" check: run it against two
checkouts and diff the normalized transcripts.

    python scripts/capture_flows.py <checkout> <output-dir>

Both clients run as real processes on pseudo-terminals (so password prompts
work), with throwaway HOME/XDG_DATA_HOME directories. Nothing touches the real
Wire account or the public directory.
"""
from __future__ import annotations

import os
import pty
import re
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PASSWORD = "correct horse battery staple"
ANSI = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07|\x1bP.*?\x1b\\|\r")


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Terminal:
    def __init__(self, checkout: Path, home: Path, name: str) -> None:
        self.name, self.log = name, ""
        env = dict(os.environ, HOME=str(home), XDG_DATA_HOME=str(home / "data"), TERM="dumb",
                   COLUMNS="100", LINES="40", PYTHONUNBUFFERED="1")
        env.pop("KITTY_WINDOW_ID", None); env.pop("WT_SESSION", None)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(home)
            os.execve(sys.executable, [sys.executable, str(checkout / "wire.py")], env)

    def pump(self, seconds: float = 0.2) -> None:
        end = time.monotonic() + seconds
        while (left := end - time.monotonic()) > 0:
            ready, _, _ = select.select([self.fd], [], [], left)
            if not ready:
                continue
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                return
            if not data:
                return
            self.log += data.decode("utf-8", "replace")

    def wait_for(self, pattern: str, timeout: float = 60, start: int = 0) -> re.Match:
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            match = re.search(pattern, ANSI.sub("", self.log[start:]))
            if match:
                return match
            self.pump(0.1)
        raise TimeoutError(f"{self.name}: never saw {pattern!r}\n---\n{ANSI.sub('', self.log)[-3000:]}")

    def type(self, line: str, settle: float = 0.4) -> int:
        mark = len(self.log)
        os.write(self.fd, (line + "\n").encode("utf-8"))
        self.pump(settle)
        return mark


def normalize(text: str, home: Path) -> str:
    text = ANSI.sub("", text)
    text = text.replace(str(home), "<HOME>")
    text = re.sub(r"\b[0-9a-f]{6}\b", "<code>", text)
    text = re.sub(r"\b[0-9a-f]{16,64}\b", "<hex>", text)
    text = re.sub(r"(fingerprint: )\S+", r"\1<fp>", text)
    text = re.sub(r"\d+ ms", "<n> ms", text)
    text = re.sub(r"wire  \S+", "wire  <version>", text)
    text = re.sub(r"server \d+\.\d+\.\d+", "server <version>", text)
    text = re.sub(r"\d+(\.\d+)?/\d+(\.\d+)? MB.*", "<progress>", text)
    text = re.sub(r"\s+\d+\.\d%.*", " <progress>", text)
    lines = [line.rstrip() for line in text.split("\n")]
    # Progress lines are timing dependent; keep one marker per run of them.
    out: list[str] = []
    for line in lines:
        if line.endswith("<progress>") and out and out[-1].endswith("<progress>"):
            continue
        out.append(line)
    return "\n".join(out)


def main() -> None:
    checkout, output = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    output.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="wire-flows-"))
    port = free_port()
    server = subprocess.Popen([sys.executable, str(checkout / "wire-server.py")],
                              env=dict(os.environ, WIRE_STATE=str(root / "server"), WIRE_HOST="127.0.0.1",
                                       WIRE_PORT=str(port)), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    terminals: list[Terminal] = []
    try:
        time.sleep(1.0)
        payload = root / "payload"
        payload.mkdir()
        (payload / "notes.bin").write_bytes(os.urandom(3 * 1024 * 1024 + 123))
        from PIL import Image
        Image.new("RGB", (64, 48), (200, 40, 40)).save(payload / "red.png")
        people = {}
        for name in ("alice", "bob", "carol"):
            home = root / name
            (home / "data").mkdir(parents=True)
            term = Terminal(checkout, home, name)
            terminals.append(term)
            term.wait_for(r"type help")
            term.type(f"/private 127.0.0.1:{port}")
            term.type(f"/signup {name}")
            term.wait_for(r"password:"); term.type(PASSWORD)
            term.wait_for(r"again:"); term.type(PASSWORD)
            term.wait_for(rf"made user {name}")
            start = term.type(f"/login {name}")
            term.wait_for(r"password:", start=start); term.type(PASSWORD)
            term.wait_for(r"username directory online", start=start)
            people[name] = term
        alice, bob, carol = people["alice"], people["bob"], people["carol"]
        alice.type("help", 0.5)
        alice.type("/open bob")
        bob.wait_for(r"alice wants to open a room")
        bob.type("accept alice")
        alice.wait_for(r"room open: bob"); bob.wait_for(r"room open: alice")
        alice.type("hello bob, this is alice")
        bob.wait_for(r"hello bob, this is alice")
        bob.type("hi alice")
        alice.wait_for(r"hi alice")
        start = alice.type(f"/send {payload / 'notes.bin'}")
        code = bob.wait_for(r"/file accept ([0-9a-f]{6})").group(1)
        bob.type(f"/file accept {code}")
        bob.wait_for(r"file received and verified", timeout=120)
        alice.wait_for(r"file sent and verified", timeout=60, start=start)
        alice.type(f"/send {payload / 'red.png'}")
        code = bob.wait_for(r"/image accept ([0-9a-f]{6})").group(1)
        bob.type(f"/image accept {code}")
        bob.wait_for(r"image received: red.png", timeout=60)
        alice.wait_for(r"sent image: red.png")
        alice.type("/safety bob")
        alice.type("/peers")
        alice.type("/group create crew bob carol")
        for term in (bob, carol):
            term.wait_for(r"invited you to group crew")
            term.type("/group accept crew", 0.8)
        alice.type("/group list", 0.8)
        alice.type("/group open crew", 0.8)
        bob.type("/group open crew", 0.8)
        carol.type("/group open crew", 0.8)
        alice.type("hello crew")
        bob.wait_for(r"\[crew\] alice > hello crew", timeout=60)
        carol.wait_for(r"\[crew\] alice > hello crew", timeout=60)
        carol.type("carol here")
        alice.wait_for(r"carol > carol here", timeout=60)
        for term in (alice, bob, carol):
            term.type("/leave")
        alice.type("/exit", 1.0)
        bob.pump(1.0)
        for term in (alice, bob, carol):
            term.type("/quit", 1.5)
        for term in terminals:
            (output / f"{term.name}.txt").write_text(normalize(term.log, root), encoding="utf-8")
        print(f"captured flows in {output}")
    finally:
        for term in terminals:
            try:
                os.kill(term.pid, 9)
            except OSError:
                pass
        server.kill()
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
