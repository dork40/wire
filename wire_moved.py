"""For later, when Wire 2 is there for Windows too. NOT part of the package now: pipx still installs 1.9.0 from here.

Wire 2 is one program without Python. This is what `/update` and pipx of Wire 1.x will get then: it fetches the real one.

Wire 1.x installs a commit that the release key has signed. So nothing unsigned may run from here either: the installers are part
of this package, and the program is only handed to them after its signature has been checked."""
import base64
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path

RELEASE_KEY = "BRO0YhoJwdmaB3ezYutx7VVbaSI205xR2x0pjS+H53M="
MANIFEST = "https://api.github.com/repos/dork40/wire/contents/release-manifest-2.json?ref=main"
FILES = "https://github.com/dork40/wire/releases/download/v{version}/{name}"
WINDOWS = os.name == "nt"
PROGRAM = "wire-windows-x86_64.exe" if WINDOWS else "wire-linux-x86_64"
INSTALLER = "install-windows.ps1" if WINDOWS else "install-wire.sh"


def get(address: str, limit: int) -> bytes:
    request = urllib.request.Request(address, headers={
        "User-Agent": "Wire-Updater", "Accept": "application/vnd.github.raw+json, */*"})
    with urllib.request.urlopen(request, timeout=60) as answer:
        data = answer.read(limit + 1)
    if len(data) > limit:
        raise ValueError("the download is too large")
    return data


def check(sums: bytes, signature: bytes, version: str, program: bytes, key: str = RELEASE_KEY) -> None:
    from cryptography.exceptions import InvalidSignature
    from cryptography.hazmat.primitives.asymmetric import ed25519
    public = ed25519.Ed25519PublicKey.from_public_bytes(base64.b64decode(key))
    try:
        public.verify(base64.b64decode(signature), b"wire-files-v1\0" + sums)
    except InvalidSignature:
        raise ValueError("the signature is wrong") from None
    lines = sums.decode("ascii").splitlines()
    if lines[0] != f"wire {version}":
        raise ValueError("the files are of another version")
    if f"{hashlib.sha256(program).hexdigest()}  {PROGRAM}" not in lines[1:]:
        raise ValueError("the checksum is wrong")


def fetch(folder: Path) -> None:
    version = json.loads(get(MANIFEST, 1 << 16))["version"]
    parts = {name: get(FILES.format(version=version, name=name), 1 << 28) for name in
             ("SHA256SUMS", "SHA256SUMS.sig", PROGRAM)}
    check(parts["SHA256SUMS"], parts["SHA256SUMS.sig"], version, parts[PROGRAM])
    for name, data in parts.items():
        (folder / name).write_bytes(data)
    # A copy, because the installer removes the environment this runs in.
    shutil.copy(Path(__file__).parent / "wire_installers" / INSTALLER, folder / INSTALLER)


def main() -> int:
    print("Wire 2 no longer needs Python. Getting it now; your account and history stay.", flush=True)
    folder = Path(tempfile.mkdtemp(prefix="wire-2-"))
    try:
        fetch(folder)
    except Exception as error:
        shutil.rmtree(folder, ignore_errors=True)
        print(f"That did not work: {error}\nNothing was changed. Try again later, or see https://github.com/dork40/wire",
              file=sys.stderr)
        return 1
    if WINDOWS:
        # This program cannot be replaced while it runs, so the installer waits for its end, in a window of its own.
        script = ("Wait-Process -Id $env:WIRE_OLD -ErrorAction SilentlyContinue; "
                  "& (Join-Path $env:WIRE_NEW 'install-windows.ps1') $env:WIRE_NEW; "
                  "Remove-Item -LiteralPath $env:WIRE_NEW -Recurse -Force; Read-Host 'Press Enter to close this window'")
        subprocess.Popen(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script],
                         env={**os.environ, "WIRE_OLD": str(os.getpid()), "WIRE_NEW": str(folder)},
                         creationflags=subprocess.CREATE_NEW_CONSOLE)
        return 0
    try:
        return subprocess.call(["sh", str(folder / INSTALLER), str(folder)])
    finally:
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
