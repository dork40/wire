# Changelog

## 2.0.0

wire is a new program, written in Rust. It has the same accounts, contacts, history, settings, commands and server as before, and it
talks to wire 1.6 and newer and to wire for Android.

**It is for Linux for now.** On Windows wire 1.9.0 stays the newest version. It keeps working, is not offered this one, and talks to it.

- One file without Python. It starts in a few milliseconds and needs a fraction of the memory.
- `/camera` shares your webcam, next to a screen share if you like.
- Screen shares repair lost packets much faster, and adapt to slow lines: they begin small, use what the line carries, and
  leave room for a call that is going on.
- Rooms, calls and shares survive a change of network when both sides have 2.0.
- wire rings when somebody calls, and has a sound for new messages. `/settings` switches each of them off, `/dnd on` everything.
- Shares are encoded by the processor. The graphics card can do it if you switch that on in `/settings`, at your own risk: the video engine
  of an AMD card hung in tests.
- Ctrl+T or `/mute` mutes you in a call, and the line above the prompt always shows whether you are heard.
- Tidier menus and lists that fit narrow terminals, and a viewer window that opens at once and keeps the picture in the middle.
- A package for Arch Linux: `wire-messenger` in [my pacman repo](https://github.com/dork40/arch-repo).
- `/update` works on Linux too, and checks the signature and checksum of the new program first. A wire from a package is left to the
  package manager.
- The first start copies the data of wire 1.x before it changes anything. The README says how to come from 1.x and how to go back.

What is different: in calls the microphone is now on from the start, like on a phone, also if you come from 1.x and never
chose anything else. `/voice mode ptt` brings push-to-talk back; if you had set a key of your own for it, it stays.
Push-to-talk no longer has a key of its own (it was F12): bind `wire talk toggle` in your desktop or type `/voice talk on`. Watching a share is
not possible on X11 yet. For a server of your own on the same computer use Docker (`compose.yaml`); wire no longer starts one by itself.

## 1.9.0

A big round of fixes. The short version:

- Rooms and calls only start with people you asked or accepted.
- `/open` and `/accept` can be typed again after a try that failed, and both of you
  can share your screens at the same time.
- Your microphone goes off when it should: when you let go of the push-to-talk key,
  hang up, or lose the connection.
- A damaged file is never saved over, and settings changed on one device no longer
  get lost on the way to your others.

Wire 1.9.0 still talks to 1.8 and to the server you already use. Everything in detail:

- You can share your screen while watching the other person's.
- `/share stop` ends only your own share and leaves theirs open. When you are not
  sharing, it closes the share you are watching.
- After the other side vanished during your share, `/share` works again without
  `/share stop` first.
- A message that is sent again after a dropped connection is shown once.
- `/open` or `/accept` typed again while the first try is still running now starts
  over. Before, the second try hung on the lost first one and usually failed too.
- `/login` with another name while signed in asks you to `/logout` first. Before,
  open rooms stayed open and the others still saw the old name.
- A contacts or history file that cannot be read is no longer treated as empty
  and saved over. Wire tells you, saves a copy next to it
  (`<file>.unreadable-...`), and leaves the bytes alone. Damaged history: new
  messages start a new file. Damaged contacts: new rooms are refused, because
  safety keys cannot be checked; put back a good copy or type `/contacts reset`.
- The same goes for the saved server identities (`directory-keys.json`).
- A damaged `settings.json` was silently replaced with default settings. Wire now
  tells you and keeps the old file as `settings.json.unreadable-...`. If the file
  cannot be opened at all it is left alone, and defaults are not sent to your
  other devices.
- Changing a setting before the first sign-in on a new install, or after a damaged
  `settings.json`, no longer replaces the settings on your other devices with
  defaults. Your synced settings are used, with the ones you changed on top.
- A setting changed while signed out now reaches your other devices at the next
  sign-in instead of waiting for another change.
- A setting changed right after signing in, before your synced settings have
  arrived, no longer overwrites a newer copy from another device.
- `/voice volume <name> <n>` now reaches your other devices within about a second.
  Before, it waited for the next setting change or sign-in.
- A setting changed at the very moment your synced settings arrive is no longer
  lost. During a call, settings that arrive from another device no longer cut the
  call off from later changes to your voice settings.
- Holding an arrow key in `/settings` sends the changes together, about once a
  second and when you close the menu. With a fast key repeat the directory used to
  drop the connection.
- Voice settings that arrive from another device during a call (noise removal, echo
  cancellation, auto volume, a person's volume, the push-to-talk key) now apply to
  that call.
- Changing the push-to-talk key while holding the old one no longer leaves the
  microphone on, and changing voice processing during a call keeps the measured
  sound delay that echo cancellation needs.
- A push-to-talk key set on another device that does not exist here (F21 to F24 on
  Linux, for example) no longer stops calls from starting. Wire uses F12 on this
  device, says so, and leaves the saved key alone.
- `/settings` shows the push-to-talk key you set instead of always F12.
- Push-to-talk with a letter, digit, symbol or Tab: pressing Shift while talking no
  longer leaves the microphone on after you let go, and the key also works while
  Shift is down.
- `/acceptcall` without a working microphone or speaker no longer closes Wire. It
  says what is wrong, the caller sees that you did not take the call, and
  `/acceptcall` calls them back once it works. A declined call is shown too.
- A room only opens with someone you asked with `/open` or answered with `/accept`.
  Anything else is ignored, and Wire says so in one line.
- A call only connects if you called that person or accepted their call. Before, a
  modified Wire in an open room could turn on your microphone by itself.
- A call that fails to start no longer keeps the microphone open.
- Push-to-talk on Linux: letting go of the key could go unnoticed, with the
  microphone left on, while the focus was in an X11 window that does not listen for
  it, or when the X server went away. Wire now checks that the key is still down.
- Push-to-talk on Wayland only works while an X11 (XWayland) window has the focus.
  Wire now says so when a call starts and when you choose push-to-talk.
- A call ends when its room closes or the connection is lost for good. Before, the
  microphone stayed open. `/hangup` without an open room ends every call.
- Blocking someone closes the open connection with them.
- A call request runs out after 90 seconds and the caller is told. Before, an answer
  hours later still turned on the caller's microphone. `/acceptcall` after that calls
  them back.
- Voice calls work without an X server (Wayland without XWayland). Before, Wire said
  voice support was not installed. Only push-to-talk needs X: Wire says that it does
  not work there and keeps the microphone off until you type `/voice ptt off`.
- `/accept` and `/open` switch to that person when another chat or a group is open.
  Before, Wire said "room open" but went on sending what you typed to the old chat.
  If you go on writing there before they connect, you stay, and Wire says
  `/room <name>` switches.
- When `/connect`, `/open` or `/accept` fails, Wire no longer waits for that person.
  Before, a much later connection from them still switched the chat.
- `/voice ptt <key>` also refuses a key that does not exist where Wire cannot read
  the keyboard. Before, a typo was saved there and sent to your other devices.
- Opening a room with someone from a group who had just restarted Wire or lost the
  network could end in a dead room, or in "could not reach", until `/open` was typed
  again. A screen share from them was then refused.
- `/share accept` and `/file accept` without an open room no longer use up the
  request; it can be accepted once the room is open.
- Two people connecting at the same moment could lose one saved safety key.
- A room request from someone whose key changed no longer drops the directory
  connection.
- A friend's connection offer that arrived right after they accepted could be
  dropped, ending in "could not reach" after 45 seconds or more.
- With a private server on this machine at another port, Wire no longer starts a
  second server of its own on 47666. When it does start one (localhost:47666 or
  `WIRE_LOCAL_DIRECTORY=1`), it listens on this machine only, unless `WIRE_HOST`
  is set, and stops when Wire exits.
- Several Wires on one machine can share that server: when the one that started it
  exits, another one starts it again and reconnects within a few seconds. It stops
  with the last one. A server you run yourself is never replaced.
- A Wire that is killed or crashes no longer leaves that server running.

Server 1.6.1 and 1.6.2 (for people who run their own):

- A phone that lost its network can sign in again within seconds. Before, the dead
  connection could keep its name taken for hours.
- Two people signing up for the same new name at the same moment: one gets it, the
  other is told that it is taken.
- Everyone has to accept before they are in a group, also when the invitation comes
  from a very old Wire.

## 1.8.1

Fixes from the laptop full test (live multi-client harness in `tests/harness.py`,
`WIRE_E2E=1 python -m unittest tests.test_e2e_live`):

- Group voice: adding a third person now completes the mesh (call partners get
  a roster and dial each other), so everyone hears everyone, not only the host.
- Group messages to an offline member are held and retried while you stay
  online instead of being dropped silently.
- The directory reconnects by itself (with backoff) after a server restart or
  network drop; open rooms keep running.
- `/logout` signs out without closing Wire.
- `/group open` right after login no longer fails with "groups refreshed".
- Voice devices are remembered by name (PortAudio numbers shift when audio apps
  start), and device/display picks are no longer synced to your other devices.
- `/voice stats` drops to 0 kbps while muted or with push-to-talk released; the
  push-to-talk message names the configured key instead of always F12.
- Files up to 2 GB (was 500 MB); 1 GB tested with a mid-transfer drop + resume.
- A changed identity key now shows the SAFETY WARNING line instead of a traceback;
  background errors no longer print tracebacks over the prompt.
- Help lists slash forms (`/friends`, `/open`, ...) that also work inside a room.

## 1.8.0

- Voice: Opus 48 kHz (32-64 kbps, adapts to reported loss/jitter/RTT) with
  in-band FEC and DTX, replacing 768 kbps raw PCM. libopus comes from the PyAV
  wheel aiortc already installs: no new dependency. Older clients still get PCM.
- Adaptive jitter buffer (20 ms on a clean LAN, grows with jitter, shrinks
  back), FEC recovery and Opus packet-loss concealment.
- Group voice: `/call ann bob` builds a mesh; audio is mixed on the receiver
  with a soft limiter and per-person volume (`/voice volume ann 150`).
- Speaking indicator in the status line; WebRTC APM speech probability + an
  energy gate drive voice activity (always-on mode only sends while speaking).
- `/voice mute|deafen|ptt <key>|devices|input <n>|output <n>|stats`.
- Headset unplug/replug: streams reopen on the default device automatically.
- Echo cancelling uses what was actually played; DSP/encoding runs on a
  below-normal-priority thread, only the sound-card callbacks are real-time.
- `scripts/voice_loopback.py`, `voice_realtime.py`, `voice_netem.sh` measure
  latency (click track) and PESQ under simulated or tc-netem loss/jitter.

## Unreleased

- Screen share: automatic quality (default, `/share --quality auto`) picks
  1440p60/1080p60/1080p30/900p30/720p30/540p30 from a start probe and adjusts
  live with back-off; `--res`/`--fps` override it.
- Fix: Linux viewer closed instantly when Tk was missing; it now uses SDL
  (pygame-ce) on every platform and refuses to accept with a clear message
  when no viewer toolkit exists.
- Fix: VA-API encoding actually works (hwaccel context + NV12); install-wire.sh
  rebuilds PyAV against system FFmpeg when the GPU supports it.
- Fix: noisy loss samples on a static desktop and an over-eager CPU check
  shrank LAN shares to 720x404/30 fps; send pacing dropped ~18% of frames.
- Fix: x264 low-latency settings were silently ignored (now via x264-params).
- Share capture runs below normal priority.

## 1.7.0

- Screen share: hardware encoder selection (NVENC, AMF, QSV, VAAPI) with
  automatic fallback to software H.264; up to 60 fps.
- Adaptive bitrate driven by receiver REMB estimates, without encoder rebuilds.
- System audio: WASAPI loopback on Windows, PipeWire/Pulse monitor on Linux.
- Real cursor drawn into the stream; share a single window; Wayland capture.
- Latency and fps statistics during a share.
- Help and menus regrouped by topic, aligned, with `help <command>`.
- `wire --version` prints the version and exits.

## 1.6.0

- **Breaking:** no compatibility with Wire 1.4.x/1.5.x. The directory refuses
  clients older than 1.6.0 at login ("this server needs Wire 1.6.0 or newer;
  run /update"), and peers without the v3 handshake are refused.
- Peer-to-peer: rooms, chat, images, files, video, voice and screen share use
  WebRTC data channels (aiortc). STUN for NAT traversal; TURN only as a last
  resort, announced in the terminal, carrying DTLS it cannot read.
- Wire's v3 end-to-end encryption runs on top of DTLS unchanged.
- Server: presence, rendezvous and SDP signaling (`p2p_signal`) only. Removed
  the payload relay, group fan-out, offline queue, file-offer forwarding and
  message-history sync storage. Settings sync and identity backup remain.
- Files: 128 KiB chunks with per-chunk SHA-256, final SHA-256, `/file resume`
  after a dropped connection, backpressure via `bufferedAmount`.
- Images over 256 KiB are re-encoded to WebP when that is at least 10% smaller;
  `/send --original` skips it. Videos are sent untouched.
- Groups: mesh with per-peer encrypted fan-out; offline members miss messages.
- Tests: in-process two-client P2P suite with an instrumented directory that
  asserts it never receives payload bytes. CI matrix: Python 3.11-3.14.

## 1.5.0

- Direct rooms: each connection adds a fresh X25519 key, signed with the
  Ed25519 identity (handshake v3). The session key is HKDF-SHA256 over the
  long-term and ephemeral secrets, salted with both handshake nonces.
  Forward secrecy for direct rooms; packets from one connection fail in any other.
- Peers on older Wire still connect with the v1 key, and Wire says so.
- `/safety <name>` prints a safety number both friends see the same.
- Rooms relayed through the directory are unchanged (long-term key only).
- Pillow 13.0.0, cryptography 51.0.1, aiortc 1.17.2, mss 10.2.0,
  prompt_toolkit 3.0.53, pynput 1.8.2, sounddevice 0.5.6.
  `osv-scanner scan source -r .` is clean.
- Server image: Python 3.14.
- TrueNAS app: library 2.3.23 (2.3.17 was removed upstream); test values fixed.
- README: "What the server sees".
