# wire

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

No license file has been added yet.
