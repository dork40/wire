# wire

![Written in Rust](https://img.shields.io/badge/Rust-1.91+-b7410e?logo=rust&logoColor=white)
![Linux and Windows](https://img.shields.io/badge/Linux_%7C_Windows-x86--64-444)
[![MIT license](https://img.shields.io/badge/license-MIT-444)](LICENSE)

Encrypted chat for the terminal: usernames, rooms, groups, file transfer, voice and screen sharing, sent directly between computers.

## Install

One program, no Python and no other packages needed. The same command updates it.

**Linux** (Arch, Ubuntu, Debian, Fedora and others with glibc 2.28 or newer):

```sh
curl -fsSL https://raw.githubusercontent.com/dork40/wire/main/install-wire.sh | sh
```

**Windows** 10 or 11, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/dork40/wire/main/install-wire.ps1 | iex
```

From a plain Command Prompt:
`powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/dork40/wire/main/install-wire.ps1 | iex"`

Like to read a script before running it? [install-wire.sh](install-wire.sh) and [install-wire.ps1](install-wire.ps1) are short and
commented. They put `wire` into `~/.local/bin` (`%USERPROFILE%\.local\bin`) and check its checksum. The list of checksums is signed
with wire's release key: the Linux installer checks that where OpenSSL 3 is installed, and `/update` inside wire always does. The files are
on the [release page](https://github.com/dork40/wire/releases) too.

On the first screen share wire downloads Cisco's H.264 encoder (less than 2 MB) from Cisco and checks it.

### Coming from wire 1.x

The commands above replace the Python version. Your account, contacts, history and settings stay where they are. A copy is made
first, next to them: `~/.local/share/wire-before-2.0`, on Windows `%LOCALAPPDATA%\Wire-before-2.0`. It holds your keys, so delete
it when you no longer need it.

To go back to 1.9.0, close wire and install that version with [pipx](https://pipx.pypa.io/):
`pipx install --force https://github.com/dork40/wire/archive/refs/tags/v1.9.0.zip`
(on Linux delete `~/.local/bin/wire` before, on Windows `%USERPROFILE%\.local\bin\wire.exe`). It reads the same data. If something is wrong
with that, put the copy back in its place.

## Getting started

```text
wire
/signup kai         create an account (pick your own name)
/login kai          sign in next time
/open sam           ask sam to open a room
/accept kai         (sam) accept the request
```

Once the room opens, everything you type is sent as a message. `/help` lists commands grouped
by topic. `/leave` closes a chat, `/quit` ends the program, and `wire --version` shows the version you have.

By default wire connects to the public directory at `wirecmd.ddns.net`, so there's nothing to
configure.

## What it does

- One-to-one rooms and group rooms, typed straight into your terminal
- Files and images sent peer to peer, checked with SHA-256, resumable with `/file resume <code>`
- Voice calls and screen sharing over WebRTC: a monitor or a single window, with the sound of your computer if you like
- In a call your microphone is on, like on a phone. Ctrl+T or `/mute` mutes it, and the line above the prompt says so
- Webcam sharing with `/camera`, next to a screen share
- Rooms survive a change of network when both sides have wire 2
- Friends, blocking, message history and search, safety numbers to confirm who you're talking to
- A ringtone and a sound for messages, `/dnd on` for quiet
- Encrypted identity backup and settings sync, so you can sign in on another computer
- Works with the public username directory out of the box, or with your own server
- Talks to phones too: see [wire for Android](https://github.com/dork40/wire-android)

## Known limits

- Screen shares are encoded by the processor. On a laptop (Ryzen 7 7735HS) that gives 1080p at 30 pictures per second; slower computers
  get smaller pictures. `/settings` can hand this to the graphics card, but the video engine of an AMD card hung twice in tests.
- On a slow line a share gets fewer pictures and then smaller ones. When a line suddenly gets much worse, the picture can stand still for up to
  a second, and a call next to it can lag for two or three seconds.
- You can share from an X11 desktop but not watch there. GNOME and KDE were only tried in containers.
- Voice calls were judged mostly by measurements, not by many ears.
- Push-to-talk (`/voice mode ptt`) has no key of its own: type `/voice talk on` and `off`, or bind `wire talk toggle` to a key in your desktop.
- x86-64 only. No macOS.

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
- **Signed updates.** `/checkupdate` only believes a version note signed with the wire release key (Ed25519). `/update` checks the
  signature and checksum of the new program before it replaces the old one. Nothing is installed without you asking.
- **Nobody opens a room with you, or switches your microphone on, unless you asked or accepted.** It goes on when a call
  you started or accepted connects, and off when that ends.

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

- Linux with glibc, or Windows 10 and newer, on x86-64
- For notifications on Linux: `notify-send` (libnotify)
- Video on the graphics card on Linux needs FFmpeg 9 at run time. Without it the processor does the work.
- It talks to wire 1.6 and newer, and to wire for Android.

## FAQ

**Do both people need to be online?** Yes. Nothing is stored on the server, so messages and
files are delivered while both of you are connected.

**It says a direct connection wasn't possible.** Some networks block peer-to-peer traffic.
wire then uses a TURN relay, which only passes along encrypted data. Self-hosters can set
`WIRE_TURN_URL`, `WIRE_TURN_USERNAME` and `WIRE_TURN_CREDENTIAL`.

**wire says an identity changed.** Compare safety numbers with that person before carrying on.

## Build it

You need Rust 1.91 or newer, a C compiler, `cmake`, `clang`, and FFmpeg 9 with its headers. On Arch:

```sh
sudo pacman -S --needed git base-devel rust cmake clang ffmpeg
git clone https://github.com/dork40/wire wire && cd wire/rust
cargo build --release --locked -p wire-cli
XDG_DATA_HOME=~/wire-test ./target/release/wire
```

The last line gives it an empty data folder. Leave `XDG_DATA_HOME` out to use your real account.

Most other distributions don't have FFmpeg 9 yet. [build-linux.sh](rust/scripts/build-linux.sh) builds in a
container instead (it needs podman), and the program it makes runs without FFmpeg. Windows is built and
tested by [this workflow](.github/workflows/windows.yml).

The tests for the protocol, the encryption and the files on disk:

```sh
cargo test --locked -p wire-core
```

## What's in here

| Crate | |
|---|---|
| [`wire-core`](rust/crates/wire-core) | accounts, encryption, files on disk, the directory connection, room and transfer rules |
| [`wire-p2p`](rust/crates/wire-p2p) | the direct WebRTC connections, STUN and TURN, and the client engine |
| [`wire-media`](rust/crates/wire-media) | capture, encoding and viewing of screens, windows and webcams |
| [`wire-voice`](rust/crates/wire-voice) | calls: Opus, jitter buffer, echo and noise handling, sound devices |
| [`wire-cli`](rust/crates/wire-cli) | `wire`, the terminal program |

`wire-core`, `wire-p2p` and `wire-cli` have no `unsafe` code, and the compiler refuses any. The media and voice
crates allow it in a few small modules around system libraries.

[PROTOCOL.md](rust/PROTOCOL.md) describes the protocol, [DECISIONS.md](rust/DECISIONS.md) explains why things
are the way they are, and [PARITY.md](rust/PARITY.md) lists every command and how it was tested. The directory
server is Python (`wire-server.py`). The Python client of wire 1.x has its own branch, [`python`](https://github.com/dork40/wire/tree/python); its files
are still here because the tests make both versions talk to each other.

## License

[MIT](LICENSE). In short: free to use, change and fork, without any warranty, and at your own risk.
See the [disclaimer](DISCLAIMER.md).
