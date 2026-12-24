# wire

![current version: Python](https://img.shields.io/badge/current_version-Python-3776ab?logo=python&logoColor=white)
[![Rust rewrite: preview](https://img.shields.io/badge/Rust_rewrite-preview-b7410e?logo=rust&logoColor=white)](https://github.com/dork40/wire/tree/rust)

Encrypted chat for the terminal: usernames, rooms, groups, file transfer, voice and screen sharing, sent directly between computers.

## What it does

- One-to-one rooms and group rooms, typed straight into your terminal
- Files and images sent peer to peer, checked with SHA-256, resumable with `/file resume <code>`
- Voice calls and screen sharing over WebRTC: a monitor or a single window, up to 60 fps,
  with system audio, your real cursor, and hardware encoding (NVENC, AMF, QSV, VAAPI) when available
- Friends, blocking, message history and search, safety numbers to confirm who you're talking to
- Encrypted identity backup and settings sync, so you can sign in on another computer
- Works with the public username directory out of the box, or with your own server
- Talks to phones too: see [wire for Android](https://github.com/dork40/wire-android)

## The Rust rewrite (preview)

I'm rewriting wire in Rust. It's called `wire-rs` and lives on the
[`rust` branch](https://github.com/dork40/wire/tree/rust). It speaks the same protocol and uses the
same account and files, so it can chat with people on today's wire.

**It isn't released yet.** The install commands below still give you the Python version.

| | Python | Rust |
|---|---|---|
| Start until `/help` answers | 396 ms | 3 ms |
| Memory at that point | 129 MB | 7 MB |
| Memory, signed in and idle | 146 MB | 28.5 MB |
| Screen share, 5 % packet loss: pictures per second | 50.5 | 56.7 |
| Screen share, 5 % packet loss: longest freeze | 1829 ms | 61 ms |

<sub>Measured in December 2026 on one laptop (Ryzen 7 7735HS, Arch Linux). Start and memory: median of
10 runs. Screen share: 1080p60 between two simulated networks, 5 ms delay each way. That comparison is
rough: Rust ran at up to 20 Mbit/s and counted pictures on the screen, Python ran at up to 12 Mbit/s and
counted decoded pictures. The rest of the numbers are in
[DECISIONS.md](https://github.com/dork40/wire/blob/rust/rust/DECISIONS.md).</sub>

It also has webcam sharing (`/camera`), and a room between two Rust clients survives a change of network.

What isn't finished:

- On a slow line, a screen share can freeze for about a second when the line gets worse. In a test
  like that the graphics card's video encoder also hung twice, so don't rely on it for that yet.
- You can share from an X11 desktop but not watch there. GNOME and KDE were only tried in containers.
- Calls work, but so far they were judged by measurements and not by ear.
- There's no download yet, so you have to build it.

To try it on Arch, next to your normal wire:

```sh
sudo pacman -S --needed git rust cmake clang ffmpeg
git clone -b rust https://github.com/dork40/wire wire-rs && cd wire-rs/rust
cargo build --release -p wire-cli
XDG_DATA_HOME=~/wire-rs-test ./target/release/wire-rs
```

The last line gives it an empty data folder. Leave `XDG_DATA_HOME` out to use your real account.
[PARITY.md](https://github.com/dork40/wire/blob/rust/rust/PARITY.md) lists every command and how it
was tested.

## Install

One command installs wire 1.8.0 with voice and screen sharing, and runs again to update.

**Linux** (Arch, Ubuntu/Debian, Fedora):

```sh
curl -fsSL https://raw.githubusercontent.com/dork40/wire/main/install-wire.sh | sh
```

**Windows** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/dork40/wire/main/install-wire.ps1 | iex
```

Like to read a script before running it? [install-wire.sh](install-wire.sh) and
[install-wire.ps1](install-wire.ps1) are short and commented.

They install Python 3.11+ and [pipx](https://pipx.pypa.io/) if needed (plus PortAudio and the
audio/screen-capture helpers on Linux), then put wire in its own environment as the `wire`
command. Your account and settings are kept when you update.

Other ways:

- From plain Command Prompt:
  `powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/dork40/wire/main/install-wire.ps1 | iex"`
- With pipx yourself: `pipx install https://github.com/dork40/wire/archive/refs/heads/main.zip`
  (on Linux, also install PortAudio: `libportaudio2` or `portaudio`)

## Getting started

```text
wire
signup kai          create an account (pick your own name)
login kai           sign in next time
open sam            ask sam to open a room
accept kai          (sam) accept the request
```

Once the room opens, everything you type is sent as a message. `/help` lists commands grouped
by topic, and `help <command>` explains one. `/leave` and `/exit` get you out. `/update` checks
for a new version, and `wire --version` shows the one you have.

By default wire connects to the public directory at `wirecmd.ddns.net`, so there's nothing to
configure.

## Privacy & security

- **Messages, files, voice and screen shares go directly between the two computers** over
  WebRTC (DTLS), with wire's own end-to-end encryption on top: X25519 key exchange,
  HKDF-SHA256 and AES-256-GCM.
- **Forward secrecy.** Every connection uses a fresh X25519 key signed by your Ed25519
  identity. When the connection ends, that key is gone.
- **Your keys stay on your computer.** Your password is never stored; it derives (with scrypt)
  the key that encrypts your private identity on disk. Local message history is encrypted too.
- **Check who you're talking to.** `/safety <name>` shows a safety number you and your friend
  can compare in person or on a call. Peer and directory identities are pinned after first
  contact, and wire tells you if one ever changes.
- **Signed updates.** In-app updates only install a release whose manifest is signed with the
  wire release key (Ed25519). The public key is built into `wire.py`.

## What the server sees

The directory server (yours, if you self-host) can see:

- usernames, public identity keys, and when each user is online
- IP addresses of connected clients
- who opens a room with whom, and group names and membership
- WebRTC connection setup (SDP): the IP addresses and ports each side offers
- encrypted blobs it stores for you: identity backup and synced settings

It never receives message text, images, files, video, voice, or screen share
contents, not even encrypted: those travel peer-to-peer over WebRTC (DTLS),
with Wire's own AES-256-GCM encryption on top using keys only the two people
have. It stores no messages and has no offline queue, so a message reaches
someone only while they are online. When no direct path exists, a TURN
relay forwards DTLS records it cannot decrypt.

## Run your own server

You can host the directory yourself, for example on a home NAS:

- `truenas-app/` is a TrueNAS app with local-only defaults, persistent state, backups, a status
  page and an optional TURN relay.
- `compose.yaml` runs the same setup with plain Docker Compose.

Then point each client at it with `/private <server address>` (a LAN or Tailscale address works
fine). `/public` switches back to the public directory. Nothing is opened on your router
unless you do it yourself.

## Requirements

- Python 3.11+
- Linux or Windows
- Screen sharing works on Windows and on Linux (X11 and Wayland).
- wire 1.7 talks to 1.6 and newer clients and servers (and wire for Android). If a friend can't connect, have both of you run
  `/update`.

## FAQ

**Do both people need to be online?** Yes. Nothing is stored on the server, so messages and
files are delivered while both of you are connected.

**It says a direct connection wasn't possible.** Some networks block peer-to-peer traffic.
wire then uses a TURN relay, which only passes along encrypted data. Self-hosters can set
`WIRE_TURN_URL`, `WIRE_TURN_USERNAME` and `WIRE_TURN_CREDENTIAL`.

**wire says an identity changed.** Compare safety numbers with that person before carrying on.

## License

[MIT](LICENSE). In short: free to use, change and fork, without any warranty, and at your own risk.
See the [disclaimer](DISCLAIMER.md).
