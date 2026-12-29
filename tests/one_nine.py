"""An installed Wire 1.9.0 after Wire 2 has come out for Linux: does it stay quiet, and does it survive an update from `main`?

    python tests/one_nine.py quiet <python of the pipx environment>             what everybody with 1.9.0 has now
    python tests/one_nine.py update <python of the environment> <commit>        Windows only: /update, if it were offered that commit

The installed client is the real one, on a server of its own. Only GitHub's answer about the newest version is made up, and every
other address it asks for is a failure. `update` signs that answer with a key made for the test, so it shows the worst case: the
note of 1.x says 2.0.0 by mistake. For throwaway computers, because /update changes the real installation."""
import base64
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PASSWORD = "correct horse battery 9"


def client() -> None:
    """Runs in the environment of the installed Wire."""
    import getpass
    import io
    import urllib.request
    import wire
    note, asked = os.environ["TRIAL_NOTE"], os.environ["TRIAL_ASKED"]
    wire.RELEASE_SIGNING_PUBLIC_KEY = os.environ.get("TRIAL_KEY") or wire.RELEASE_SIGNING_PUBLIC_KEY

    def github(request, *_args, **_options):
        address = getattr(request, "full_url", request)
        with open(asked, "a", encoding="utf-8") as file:
            file.write(address + "\n")
        if not address.startswith("https://api.github.com/repos/dork40/wire/contents/release-manifest.json?ref=main"):
            raise OSError("not in this test")
        return io.BytesIO(Path(note).read_bytes())
    urllib.request.urlopen = github
    getpass.getpass = lambda prompt="": input(prompt)  # Windows would read from a console
    sys.argv = ["wire"]
    wire.main()


class Wire:
    def __init__(self, python: str, home: Path, port: int, note: Path, key: str = ""):
        data = home / ("Wire" if os.name == "nt" else "wire")
        data.mkdir(parents=True, exist_ok=True)
        (data / "server.json").write_text(json.dumps({"mode": "private", "host": "127.0.0.1", "port": port}))
        self.asked = home / "asked"
        self.asked.unlink(missing_ok=True)
        # The home folder stays the real one: pipx has to find its environment.
        environment = {**os.environ, "LOCALAPPDATA" if os.name == "nt" else "XDG_DATA_HOME": str(home), "TERM": "dumb",
                       "PYTHONUNBUFFERED": "1", "PYTHONIOENCODING": "utf-8", "PYNPUT_BACKEND": "dummy",
                       "TRIAL_NOTE": str(note), "TRIAL_ASKED": str(self.asked), "TRIAL_KEY": key}
        if os.name == "nt":  # where pipx is, although the data is elsewhere
            environment["PIPX_HOME"] = str(Path(python).parents[3])
            environment["PY_PYTHON"] = "3.13"  # /update takes the usual Python of `py`, which has to be the one with pipx
        self.process = subprocess.Popen([python, str(Path(__file__).resolve()), "client"], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=environment, cwd=home)
        self.said = ""
        threading.Thread(target=self.read, daemon=True).start()
        self.wait("type /help")

    def read(self) -> None:
        while data := os.read(self.process.stdout.fileno(), 65536):
            self.said += data.decode(errors="replace")

    def wait(self, text: str, seconds: float = 60) -> None:
        end = time.monotonic() + seconds
        while text not in self.said:
            if time.monotonic() > end:
                raise SystemExit(f"FAILED: it never said {text!r}:\n{self.said}")
            time.sleep(0.05)

    def send(self, *lines: str) -> None:
        for line in lines:
            self.process.stdin.write((line + "\n").encode())
            self.process.stdin.flush()
            time.sleep(0.5)

    def quit(self) -> None:
        self.send("/quit")
        self.process.wait(20)


def quiet(python: str, home: Path, port: int, new: bool) -> None:
    """Start, sign in, look for an update, try to update. Twice, because a message may come at every start."""
    for start in range(2):
        wire = Wire(python, home, port, ROOT / "release-manifest.json")
        assert "Wire v1.9.0" in wire.said, wire.said
        if new and not start:
            wire.send("/signup trial1", PASSWORD, PASSWORD)
            wire.wait("made user")
        wire.send("/login trial1", PASSWORD)
        wire.wait("signed in as")
        wire.wait("username directory online")
        end = time.monotonic() + 20
        while not wire.asked.exists() and time.monotonic() < end:
            time.sleep(0.1)
        time.sleep(2)
        asked = wire.asked.read_text().splitlines()
        assert len(asked) == 1, asked
        assert "update" not in wire.said.lower(), wire.said
        wire.send("/checkupdate")
        wire.wait("Wire is up to date (1.9.0)")
        wire.send("/update")
        wire.wait("already up to date (1.9.0)" if os.name == "nt" else "available on Windows only")
        wire.send("/help update")  # still there
        time.sleep(1)
        assert wire.process.poll() is None, wire.said
        assert all("/release-manifest.json?" in address for address in wire.asked.read_text().splitlines())
        wire.quit()
    print("ok: 1.9.0 signs in, says nothing about an update, and stays 1.9.0")


def update(python: str, home: Path, port: int, commit: str) -> None:
    from cryptography.hazmat.primitives.asymmetric import ed25519
    key = ed25519.Ed25519PrivateKey.generate()
    signature = key.sign(b"wire-update-v1\0" + commit.encode() + b"\0" + b"2.0.0")
    note = home / "note"
    note.write_text(json.dumps({"version": "2.0.0", "commit": commit, "signature": base64.b64encode(signature).decode()}))
    wire = Wire(python, home, port, note, base64.b64encode(key.public_key().public_bytes_raw()).decode())
    wire.wait("update available: 1.9.0 -> 2.0.0")  # so the silence of the other test means something
    print("a note with 2.0.0 makes it say at every start: update available: 1.9.0 -> 2.0.0. Re-run the Wire install command.")
    wire.send("/update")
    wire.process.wait(30)
    environment = Path(python).parents[1]
    end = time.monotonic() + 300
    while not any(commit in file.read_text() for file in environment.glob("Lib/site-packages/wire_messenger-*/direct_url.json")):
        if time.monotonic() > end:
            raise SystemExit(f"FAILED: /update did not install {commit}; left: {sorted(environment.glob('*'))}")
        time.sleep(1)
    time.sleep(20)  # pipx still makes the command
    print("/update has installed", commit)


def main() -> None:
    mode, python, *rest = sys.argv[1:]
    with socket.socket() as free:
        free.bind(("127.0.0.1", 0))
        port = free.getsockname()[1]
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
        home = Path(folder)
        server = subprocess.Popen([sys.executable, str(ROOT / "wire-server.py")], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  env={**os.environ, "WIRE_HOST": "127.0.0.1", "WIRE_PORT": str(port), "WIRE_STATE": str(home / "state")})
        try:
            for _ in range(100):
                try:
                    socket.create_connection(("127.0.0.1", port), 1).close()
                    break
                except OSError:
                    time.sleep(0.1)
            quiet(python, home, port, True)
            if mode == "update":
                update(python, home, port, rest[0])
                quiet(python, home, port, False)
        finally:
            server.kill()
            server.wait()


if __name__ == "__main__":
    client() if sys.argv[1:] == ["client"] else main()
