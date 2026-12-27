# Decisions

## 1. WebRTC stack: str0m (2026-12-21)

Compared: `str0m` 0.26.0 (2026-11-22) and `webrtc` 0.21.4 with its core `rtc` 0.21.4 (2026-12-14). Sources
read at those versions. `libwebrtc` (bindings to Google's C++ code) was left out: a very large native
dependency with its own pacing and jitter logic, which is what we want to control. `datachannel` has no media.

| | str0m 0.26 | webrtc / rtc 0.21 |
|---|---|---|
| Shape | no sockets, threads or clock inside; our loop sends every datagram | the same in `rtc`; `webrtc` adds its own background driver |
| Pacing | leaky bucket tied to its bandwidth estimate, which needs transport-cc. aiortc only offers REMB, so with today's Python peers we pace in our own send loop | separate pacer with `set_target_bitrate`, not in the default set |
| Loss recovery | NACK every 33 ms at the earliest; gives a frame up after its NACKs plus 3 RTT, 100 ms RTT until measured; 4096-packet limit | NACK default; jitter buffer optional, first SSRC only |
| Keyframes | `Event::KeyframeRequest` in, `Writer::request_keyframe` out | through RTCP packets |
| Media API | whole frames, or RTP packets with `set_rtp_mode` | RTP packets / samples |
| Data channels | reliable and `MaxRetransmits(0)`, can be added later | the same |
| STUN / TURN | **not included** | **included** |
| Crates in the tree | 105 | 226 |

Data channel test against aiortc 1.17.2 with Wire's own patches, one laptop, 24 MiB each way, three runs.
Both stacks passed as offerer and as answerer, including the late unordered `wire-voice` channel.

| | first message | Python to Rust MB/s | Rust to Python MB/s |
|---|---|---|---|
| str0m, offering | 0.07 s | 12.5, 12.2, 25.5 | 15.2, 23.3, 24.2 |
| str0m, answering | 0.06 s | 21.1, 20.4, 11.5 | 23.9, 24.3, 15.4 |
| webrtc, offering | 0.21 s | 10.9, 11.1, 17.8 | 15.3, 15.9, 12.5 |
| webrtc, answering | 0.21 s | 17.9, 15.6, 25.5 | 5.2, 12.1, 5.3 |

The spread between runs is large, so only "both work, str0m is not slower" follows from this.

**Why str0m.** The measured screen-share problems (8b: 1 s stalls after a lost packet, unanswered keyframe
requests, packet bursts) are all about timing and recovery. str0m's receiver gives up after a few round
trips, keyframe requests are plain events, and since every datagram passes through our loop we can pace it
even against peers without transport-cc.

**What it costs.** We gather addresses ourselves and need a TURN client: `rtc-turn` (the socket-free
TURN client of the webrtc-rs project) next to str0m, for STUN and TURN (`wire-p2p/src/network.rs`).

**Not tested yet:** media against aiortc, loss. If the media test in phase 2 fails for a reason in
str0m, `rtc` 0.21 is the alternative; only `wire-p2p/src/link.rs` depends on the choice.

## 2. Crypto crates

RustCrypto (`aes-gcm`, `hkdf`, `hmac`, `sha2`, `scrypt`), `ed25519-dalek`, `x25519-dalek`, and `rustls` with
aws-lc. `fernet` 0.2 (Mozilla) reads and writes the stored files; its last release is from 2024, but it only
combines RustCrypto's AES-CBC and HMAC. `unsafe` is forbidden in all three crates.

## 3. Deliberate differences from the Python client

- A history or contacts file that cannot be decrypted is an error and is left alone. Python treats it as
  empty, and its next write replaces it: history is lost, and stored identity keys are silently forgotten.
- Frames we sent ourselves are refused when they come back (PROTOCOL.md, section 11).
- A message id that is already in the history is confirmed again but not shown or stored twice. The Android
  app resends messages whose receipt was lost.
- The client pings the directory every 30 s and reconnects when nothing arrives for 75 s.

## 4. For later phases

- `/share stop` ends only your own share. Closing the viewer ends watching. Python ends both.
- File chunks go out as binary frames whenever the peer has `file-bin`. The JSON form costs 1.78 times the size.

## 5. Linux capture and encoder (2026-12-21)

`ext-image-copy-capture-v1` for monitors and single windows: the compositor copies straight into VA-API images, so
no picture passes through the CPU, and there is no portal dialog. Tested on Hyprland 0.57 only. Other desktops:
see section 16.

1080p60 test window, 1920x1200 monitor, RX 7700S, 20 Mbit/s, 4 to 10 s per run
(`cargo run -p wire-media --example capture`):

| | fps | longest gap | CPU, one core | drawn to encoded, median (p95) |
|---|---|---|---|---|
| monitor | 59.9 | 26 ms | 3.1 % | 9.2 ms (9.7) |
| window, visible | 59.8 | 32 ms | 3.3 % | 8.5 ms (9.2) |
| window, on a hidden workspace | 59.9 | 29 ms | 3.3 % | 8.5 ms (9.4) |
| window, covered by another | 53.6 to 58.2 | 34 to 40 ms | not measured alone | 8.5 ms (9.6) |
| webcam 1280x720, JPEG decoded by the GPU | 29.9 | 36 ms | 3.1 % | 31.8 ms (32.7) from exposure |

- **Hidden windows need help.** Hyprland copies a shared window only while it draws the monitor. With a still
  desktop a hidden window arrived 9 to 15 times a second with gaps of 1 s. An invisible 1x1 pixel surface that
  changes with every request makes it draw; the stamps in the test window then changed 51 to 58 times a second.
  Cost: the monitor is composed 60 times a second while a window is shared, also when nothing moves.
- Programs that stop drawing by themselves when hidden (mpv does) stay still whatever we do.
- The webcam drops to about 23 fps in poor light because its firmware lengthens the exposure
  (`exposure_dynamic_framerate`). Switching it on takes 1.0 to 1.5 s.
- Encoding uses `h264_vaapi` through FFmpeg's C API: real keyframes on demand, no other keyframes, one picture in,
  one out. `unsafe` lives in `wire-media/src/linux/gpu.rs` only.
- Hyprland takes no NV12 images from programs, so the viewer converts to RGB on the GPU before showing them.

## 6. Finding a path (2026-12-21)

- Tested against the Python client in network namespaces (`wire-cli/tests/nat_lab.sh`): two home routers with
  STUN only, and routers that let nothing through except to a coturn server, over UDP and over TCP.
- `turns:` (TLS) uses the Mozilla root certificates, plus those in the file `SSL_CERT_FILE` names, as OpenSSL and Python do. Tested between
  two Rust clients and with Python (2026-12-22): TLS ended in front of coturn's TCP port. An unknown certificate is refused.
- `WIRE_STUN=host:port` replaces Google's STUN server, empty turns it off.
- str0m starts its checks only after a first `Input::Timeout`. Without it the answering side stays silent, which
  works on one network and fails between two routers.
- The search for addresses may take 2 s (STUN) to 4 s (TURN) when a server does not answer. It runs in the
  background, so the client stays responsive.
- Group messages wait up to 45 s for a link, then are kept in memory and tried again every 20 s, like Python.

## 7. Older computers

Wire has to run well on old and weak machines, so nothing may depend on a GPU except fast video.

- Release builds target baseline x86-64, which is what `cargo build --release` does without `target-cpu`. Checked in
  the finished program: every function with AVX instructions belongs to a library that detects the CPU first
  (aes, sha2, curve25519-dalek, chacha20, rand_chacha, memchr). Not run on a CPU without AVX. The program needs glibc 2.34
  when built on this laptop; older distributions need a build in an older container.
- **FFmpeg is loaded when video is used, not with the program** (`wire-media/src/linux/ffmpeg.rs`). The program itself only needs
  the C and C++ libraries, checked by `wire-cli/tests/start.rs`. Its structures differ between major versions, so only the version it was
  built with is taken (9 today). Without it the client says so, shares and shows with the CPU, and has no camera. Tested with the
  real libraries hidden: two clients open a room, share and watch. AWS-LC is built in too; Arch has a shared one that others lack.
- Libraries that use AVX2 or AES instructions must detect them while running.
- Encoder, decoder and viewer sit behind interfaces in `wire-media` (`video.rs`), with a GPU and a CPU version. The
  CPU version (section 9) is used by itself when the video driver does not work.
- Chat, files and voice never load `wire-media`'s GPU code.

## 8. Screen share transport (2026-12-21)

One WebRTC connection per share, like Python. str0m packs, paces, estimates the bandwidth (transport-cc) and repeats
lost packets; `transport.rs` asks for keyframes, `rate.rs` picks the bitrate, `playout.rs` decides when to show.

1080p60 test window at 20 Mbit/s, 30 s each, two network namespaces with netem on both directions, 5 ms delay each
way. The viewer reads a time stamp out of every decoded picture and the compositor reports when it was on the screen
(`cargo run -p wire-media --example share`). Sender and viewer run on the same laptop and GPU.

| loss | shown per second | gaps p99 / longest | drawn to shown, median (p95) |
|---|---|---|---|
| 0 % | 57.9 | 30 / 48 ms | 55 ms (64) |
| 2 % | 57.0 | 36 / 48 ms | 75 ms (85) |
| 5 % | 56.7 | 36 / 61 ms | 91 ms (112) |
| 2 %, unchanged str0m | 14.7 | 1939 / 2982 ms | |
| 5 %, unchanged str0m | 9.9 | 1388 / 5860 ms | |

CPU 6 to 7 % of a core for the sender and 11 % for the viewer, which includes copying pictures out of the GPU to read
the stamp. These are debug builds.

What made the difference, each found by measuring:

- **A changed copy of str0m** (`vendor/str0m/WIRE.md`): the original forgets a lost packet after 100 more packets,
  50 ms at this bitrate, and the share then waits for keyframes that lose packets too.
- **Work ahead by up to 1 ms.** Timers have millisecond steps, the pacer sends in smaller ones. Waiting for every
  timer limited the share to about 7 Mbit/s, and str0m took that for the capacity of the network.
- **Playout** holds pictures until 95 % of the recent ones would have arrived in time, at most 60 ms. Without it, up
  to a third of the pictures fell into the same screen refresh as the next and were never seen.
- Do not wait for the compositor's frame callback before showing: it comes after the GPU has finished, 12 to 18 ms
  later, and cost 10 pictures per second.
- Changing the bitrate restarts the VA-API encoder and costs a keyframe, so `rate.rs` ignores small changes.

- **Throw away what is late.** When packets wait longer than 250 ms to be sent, the path has become narrower. The
  sender then drops everything unsent (`StreamTx::drop_unsent`, numbers are used again so there is no gap), halves the
  bitrate and starts with a keyframe. The receiver asks for a lost packet for 300 ms plus two round trips at most.

Bandwidth limit: 30 Mbit/s, then 3 Mbit/s (`tc tbf` with a queue of 100 ms, 5 ms delay), automatic quality, through
`wire-rs` itself:

| | before | now |
|---|---|---|
| picture stands still when the limit begins | 13.5 s and 11.6 s | 1.5 s, then 0.5 s once |
| after that, at 3 Mbit/s | 720p30 | 720p60 at 2.4 Mbit/s, 56 shown per second, gaps under 70 ms |
| back at 20 Mbit/s | 5 s to the first better level | 20 s to the first better level (900p60) |

Going up again is slow because the estimate only grows with what is sent. The 1.5 s are the time str0m's estimate
needs to notice.

### Both directions at once (2026-12-21)

Two `wire-rs` clients on this laptop, each sharing the 1080p60 test window at 20 Mbit/s and watching the other
(`/share stats`, pictures the compositor reports as shown, 15 to 20 s):

| loss | shown per second, a / b | longest gap, a / b |
|---|---|---|
| 0 % | 53.9 / 53.8 | 42 / 42 ms |
| 2 % | 50.7 / 50.5 | 48 / 48 ms |
| 2 %, another run | 23.1 / 23.5 | 133 / 133 ms |

Hyprland alone uses 95 % of a core then: it copies two windows and shows two viewers. The senders themselves only got
51 to 54 pictures per second. The run with 23 was not explained and did not come back. A test with two
computers is needed to say what each side can do. `/share stop` of one side left the other share running every time.

Still open: more than 60 fps, a real Wi-Fi link, H.264 above 1080p with old viewers.

### With the Python client (2026-12-21)

`scripts/share_peer.py` runs the Python client's share engine against `examples/share`, 12 Mbit/s maximum, 1080p60, 5 ms
delay each way, everything on one laptop, 15 to 20 s per run.

| direction | loss | per second | longest gap | counted |
|---|---|---|---|---|
| Python -> Rust | 0 % | 59.7 | 36 ms | on the screen |
| Python -> Rust | 2 %, three runs of 30 s | 56.2, 56.2, 55.8 | 303, 194, 188 ms | on the screen |
| Python -> Rust | 5 %, 30 s | 55.7 | 315 ms | on the screen |
| the same before the change below | 2 / 5 % | 36 to 42 / 18 to 26 | 1.3 to 2.1 s | on the screen |
| Rust -> Python, its window open | 0 % | 32.0 (42.3 decoded) | 67 ms | captured from its window |
| Rust -> Python, no window | 0 % | 55.9 | 62 ms | decoded only |
| Rust -> Python, no window | 2 % | 53.5 | 474 ms | decoded only |
| Python -> Python, no window | 0 / 2 / 5 % | 58.3 / 55.4 / 50.5 | 505 / 541 / 1829 ms | decoded only |

- **Python -> Rust with loss.** Every repeat request was logged inside the Python sender. All losses in ordinary
  pictures (about 16 packets) are repaired, mostly by the first request, 15 ms after sending. What cannot be repaired
  are the keyframes: every 2 s the Python client's VA-API encoder makes one of 400 to 500 packets, sent within 8 to 17 ms,
  while aiortc remembers 128 packets, 3 ms of that. All but a few of the packets that were never repeated belonged to such pictures (the
  others were sent just before one). At 2 % loss a picture of 500 packets practically never arrives whole.
- The receiver can only notice that sooner. It waited for ten requests, 0.57 s, before it asked for a new keyframe. Now
  it gives a packet up once 128 newer ones have arrived, measures the round trip from answered requests, and asks for
  keyframes every 50 ms plus 1.5 round trips. The gaps of 100 to 300 ms at those keyframes that remain are **the
  sender's limit** (4 to 5 in 10 s); smaller keyframes or a longer memory would need a change in the Python client.
- Showing damaged pictures instead of waiting was tried and gave no improvement, so it is not in the code.
- With Python's window open the Rust sender itself falls to about 42 per second. Hyprland used up to 94 % of a core
  then. Whether that is only because both ends share one laptop needs two computers.

## 9. H.264 on the CPU: OpenH264 (2026-12-21)

| | OpenH264 (crate `openh264` 0.9) | x264 |
|---|---|---|
| Licence | BSD-2-Clause, library and Rust wrapper; fits Wire's MIT licence | GPL-2.0-or-later: a program shipped with it has to be GPL as a whole |
| Needs | a download of about 0.6 MB at first use | |
| Works on Windows too | yes, the same code | |

**OpenH264**, for encoding and decoding. **wire uses Cisco's own prebuilt file (2.7.0), not a build of ours** (decided by the owner,
2026-12-21): H.264 is licensed through a patent pool, and Cisco pays only for the binary people download from Cisco.

- Fetched from `ciscobinary.openh264.org` when the CPU has to do video work for the first time, kept in `codec/` in the data
  folder, and loaded only when its SHA-256 is one of those built into the crate. The sum is checked at every start of the codec, so
  plain HTTP is enough. A wrong file is deleted and never loaded.
- Cisco's conditions, all from its `BINARY_LICENSE.txt`: the file is not part of our packages; the user can switch it (`/codec
  on|off`); the notice "OpenH264 Video Codec provided by Cisco Systems, Inc." stands there; the licence is shown by `/codec licence`.
- **The licence covers personal use and use without pay only**, and Cisco promises nothing about other patent holders.
- No connection, codec switched off, or a computer Cisco has no file for: a plain message, chat, files and hardware video go on.
- Same speed as our own build, and no C++ compiler, `nasm` or `libstdc++` needed any more.

Measured on two cores of the Ryzen 7735HS, scaling and colour conversion included:

| | encode, median (p95) | decode, median (p95) |
|---|---|---|
| 1280x720 | 8.6 ms (9.4) | 3.0 ms (3.7) |
| 1920x1080 | 8.8 ms (10.9) | 6.7 ms (7.9) |

Hardware video switched off, two cores for each program, through `wire-rs`: starts at 540p30, goes to 720p30 after about
6 s, then 30.0 shown per second with a longest gap of 48 to 75 ms; 29.4 and 133 ms counted from the start. With a video driver that
cannot be loaded the same path is taken without any setting. An old CPU is several times slower than these cores;
that is what the measured steps in `quality.rs` are for, and it was not tried on one.

- The encoder leaves pictures out when it cannot keep the bitrate. Its mode for screens compresses scrolling better, but takes
  up to three times as long for difficult pictures.
- `WIRE_SOFTWARE_VIDEO=1` forces this path.
- The colours assume BT.709. The Python client does not say what it sends, so its colours may be slightly off here.
- Capture still needs a compositor with `ext-image-copy-capture` (Hyprland, Sway, other wlroots). **Older computers often run
  GNOME, KDE or X11; those are in section 16.** Watching needs Wayland.

## 10. Camera (2026-12-21)

- A camera is an ordinary share offer with `"source": "camera"` on a connection of its own, so it runs next to a screen share and
  each ends without the other. Same encoder, transport and viewer. 720p30, at most 2.5 Mbit/s.
- **Capability `camera`** in the hello. Released clients have never heard of it and would show a camera as a screen, so they are not
  asked; the user reads that the other version does not support it.
- **Off unless asked for.** Only `/camera on` offers it. The device is opened after the other person has accepted and the connection
  stands. An offer accepted after more than 90 s does not switch it on. A picked camera that is gone is not replaced by another one.
- **Released** on `/camera off`, when the viewer leaves, the room closes, the program quits or is killed, and 10 s after the other
  side fell silent. A test found that the last case took more than 20 s with ICE's own timeout. Reading never blocks, so a stuck camera
  cannot keep the device open either.
- V4L2 through FFmpeg (already needed), JPEG first, any other format on the CPU. GPU decoding with a fallback to the CPU.

Measured with the laptop's webcam, next to a 1080p60 window share at 58 fps shown: 10 pictures per second, longest gap 109 ms, 0.8 Mbit/s.
The camera itself only delivered 10 per second; the picture was almost black, and webcams expose longer in the dark. **30 fps and
the colours of a real picture are therefore not checked.** The colour conversion has a test with made-up values.

## 11. Windows, first steps (2026-12-21)

- The whole workspace builds on Windows 10.0.26300 with Rust 1.100 and Visual Studio Build Tools. On Windows it needs
  no FFmpeg.
- **Capture: `windows-capture` 2 (MIT)**, a wrapper around Windows Graphics Capture, so there is no `unsafe` of our own for it. Monitor
  or one window; a new window size is followed without a new capture. Windows draws its coloured border around what is shared.
- Encoding is on the CPU for now. (Later: video engine, viewer window and camera are written, see PARITY.md.)
  The client does not announce `camera` there.

Measured on the PC (i9-12900K) with a test window of 962x572: 30.2 pictures per second at 30 fps wanted, longest gap 50 ms,
1.1 ms CPU each, colours right after decoding. PC to laptop over the real network through `wire-rs`: 38.1 per second shown,
longest gap 61 ms, the PC sent 42 to 45. The test window's own timer may be the limit; that was not checked. 1080p60 from the PC is not
tested.

### The line around what is shared (2026-12-21)

- Windows draws it (`GraphicsCaptureSession.IsBorderRequired`), not wire. `/share outline on|off`, on by default, also while a
  share runs. Windows is asked for permission (`GraphicsCaptureAccess`, `Borderless`) each time the program first needs it. If the
  version has no such setting or the user has refused, wire says so and the line stays.
- Without the line wire still says who sees what when the share starts, and in `/share status`.
- The choice is kept in `wire-rs.json`, a file of the Rust client alone: Python drops entries it does not know from
  `settings.json`, and the choice belongs to this computer.
- Linux: neither wire nor Hyprland draws anything around a shared monitor (no new layer surface appears during a capture), so the
  command says that there is nothing to switch.

## 11. Voice (2026-12-21)

| part | choice | why |
|---|---|---|
| codec | libopus through `opus` 0.4, built in | the same packets as Python; nothing to install; needs `cmake` and a C compiler to build |
| echo, noise, volume | `sonora` 0.3 (BSD-3), WebRTC's audio processing in Rust | what Python uses, without C++ |
| sound on Linux | the PulseAudio protocol directly (`pulseaudio` 0.3) | PipeWire and PulseAudio both speak it, no library to link. `cpal` always links ALSA, and then the program does not start without it. **ALSA alone is not supported** |
| sound on Windows | written | WASAPI, run under Wine only |

- Sound goes through the unordered `wire-voice` channel, straight from the sound thread to the room, not through the client's command queue.
- The microphone goes on when a call is accepted and off when it ends: after `/hangup`, a closed room and `/quit`, checked with the sound
  server. An offer lasts 90 s, and an "accept" nobody asked for is refused (Python starts the call).
- `/call` in a group calls everyone who is online and makes the links for that. All are connected with all, as in Python.
- **Push-to-talk:** Wayland gives programs in a terminal no keys of other windows. `wire-rs talk on|off|toggle` tells the running client through
  a socket in `$XDG_RUNTIME_DIR`; bind it to a key in the desktop. In Hyprland: `bind = , F12, exec, wire-rs talk on` and
  `bindr = , F12, exec, wire-rs talk off`.
- Microphone and speaker are kept in `wire-rs.json`, because Python numbers devices differently. All other voice settings are shared with Python.
- Tests run with a sound server of their own and an empty `/dev/snd` (`audio_lab.sh`): nothing is played or recorded.
- Not tried: real microphones and loudspeakers, echo in a real room, packet loss on a real network, long calls (clock drift).

## 12. Commands, installer and hostile input on Linux (2026-12-22)

- **Command list:** `PARITY.md` compares every command with the Python client and names the test. Left out on purpose:
  `/listen` and `/connect` (not in Python's `/help`), re-encoding large images as WebP (Python accepts them as they are).
- **Line editor:** our own on `crossterm` (`wire-cli/src/screen.rs`). It redraws the unfinished line under every text. Without a
  terminal everything is plain lines. `/settings` covers the screen and keeps what arrives meanwhile.
- **Settings:** `wire-core/src/settings.rs` has Python's names, limits and synchronisation. Settings of one computer stay there.
- **Share with sound:** a second track, Opus stereo, 20 ms, 128 kbit/s, recorded from the monitor of the default speaker. Linux only.
- **Group lists:** `wire-server.py` sends member lists after it has left its lock, so after two changes at once the older list can
  arrive last (26 of 180 in the test). The client asks once more a second after a change (0 of 180). The clean fix is in the server.
- **One program for all distributions:** `scripts/build-linux.sh` builds in AlmaLinux 8 (glibc 2.28, baseline x86-64). It also ran
  under qemu as `qemu64` and `core2duo`. `../install-wire-rs.sh` installs it as `wire-rs`, without root and without Python.
  The checksum comes from the same place as the program: it finds damage, it does not prove the origin. A release needs a signature.
- **GPU video needs FFmpeg 9**, the version of the bindings. Debian, Ubuntu and Fedora have others in most releases, and there the
  processor encodes. Support for more versions means one set of bindings for each.
- **Slow lines:** a keyframe that is being sent is finished before another one is made. Before, every request of the viewer threw
  the half-sent one away. The bitrate at most doubles per step and remembers for 6 to 12 s what was too much. Held at 3 Mbit/s
  (made-up pictures, CPU encoder): worst freeze after the first one 392 to 785 ms, with the old steps 677 to 2161 ms. The first
  freeze stays at 0.9 to 1.6 s, and full bitrate takes up to 30 s to come back in some runs. Not good yet.
- **Where that freeze comes from** (logged picture by picture, 2026-12-22): it does not begin with the limit but with the next picture in which
  everything changes. On the CPU such a picture has 0.7 to 1.3 Mbit at 720p, up to a second at this bitrate; OpenH264 does not make it
  smaller however low the bitrate is. Tried without a gain: keeping the size when the bitrate falls (9 runs), no keyframes at changes
  of scene (one picture then had 2.5 Mbit), lowering the bitrate of a running encoder (nothing at all for up to 4 s), raising it that way
  (costs a keyframe too). None of this is in the code. The VA-API encoder has a limit of 100 ms of bitrate for its buffer, so with a GPU
  this may be better; not measured.
- **Hostile input:** proptest for frames, a whole room with an authenticated but malicious peer, signals, sound packets and SDP.
  The third-party decoders (H.264, WebP, PNG) were not fuzzed.

## 13. Limits (2026-12-22)

- **A room never waits for its peer.** What cannot be sent yet is kept in a list, and the room goes on reading. Before, a peer who took
  nothing stopped the room, then the connection (confirmations were no longer read either), and could stop the whole client.
  After 1000 waiting answers nothing more is read from that peer. Closing sends what is left for at most 2 s.
- **Four connections at a time** can be begun by one person. Each needs sockets; 20 offers at once were all answered before.
- **Groups are confirmed after every login.** One we were removed from while offline is forgotten with the second list, about 1 s later.
  Its members get no answers, and so no addresses, any more.
- **A failed download tells the sender** with `file_relay_abort` or `image_abort`. Python knows these only from the sender and ignores them.

## 14. Security review of the Rust client (2026-12-22)

Read: handshake, frames, session, storage, signalling, transfers, limits, notifications, codec, installer. `cargo audit`: no known
problem in 374 crates. Found and fixed, each with a test unless it says otherwise:

- **Names from the server became file names.** A malicious or broken server could sign a user or name a group `../../x`, and the client
  would have written its (encrypted) history there. Such names are refused now, also with control characters or spaces.
- **Several lines in one message could look like somebody else's words** (`hi`, then `bob > yes` on the next line). Further lines are moved
  to the right. Names in ZIP lists and reactions stay on one line.
- **Characters that turn the direction of text** are removed from what others write, as they already were from file names.
- The limits of section 13.

Known and left as they are, because the protocol would have to change: PROTOCOL.md, section 11. Not reviewed: str0m, OpenH264 and FFmpeg
themselves, the Windows code. The third-party picture decoders were not fuzzed.

## 15. Two cores and no video engine, next to Python (2026-12-22)

Laptop in its quiet power profile, two cores for each side, made-up pictures, no windows, 5 ms delay, 20 to 25 s
(`bench-share/rust/weak.sh`, `startup.py`). The two do not send the same thing, so this shows what a user gets, not which encoder is faster.

| | Rust | Python |
|---|---|---|
| start until `/help` is answered (two threads of one core) | 2 ms | 710 ms |
| memory then | 7 MB | 129 MB |
| share, chosen by itself / asked for | 540p30 | 1080p60 |
| pictures per second at the viewer | 29.8, 29.8 | 55.4, 50.0 |
| longest gap | 57, 57 ms | 613, 838 ms |
| processor time of the sender | half a core | one and a half cores |
| memory of the sender | 59 MB | not measured |

- Rust stayed at 540p30 because one picture took 16 to 17 ms here: a laptop that saves power keeps its clock low while little is
  done. In a measurement of the encoder alone, always busy, the same work took 7 ms, and 720p 12 ms. Deciding by the time used is careful, and
  leaves quality unused on such a computer. Not changed: the clock of an old computer cannot be tried here.
- Old hardware itself was not tried, only qemu's `qemu64` and `core2duo` (section 12).

## 16. Sharing on GNOME, KDE and X11 (2026-12-22)

`desktop.rs` takes the first that works: the Wayland protocols of section 5, the ScreenCast portal, X11.

- **Portal** (`ashpd` for D-Bus, `linux/portal.rs`): the desktop asks the user what to share, when the other person has
  accepted. So the chat goes on meanwhile, `/share stop` takes the dialog away, and nobody learns about it before.
  Until then the size is unknown, and the offer says 1920x1080. The choice is kept for the whole share and never longer.
- **PipeWire** (`linux/pipewire.rs`): libpipewire is loaded when it is needed, like FFmpeg, with the few structures
  written down here and their sizes tested. The crate `pipewire` would need its headers and make it a condition for
  starting. Pictures stay inside the GPU where desktop and encoder know the same layout, else they go through memory.
- **X11** (`linux/x11.rs`, `x11rb`, no unsafe code): MIT-SHM into a memfd, DAMAGE to know when, COMPOSITE for windows, so
  whatever lies in front of a window is not shared.
- Tried without a screen, in a container that sees nothing of the real desktop (`scripts/desktop-test.sh`): KWin with
  its real dialog, X11 on Xvfb, 60 pictures per second each with GPU and CPU. GNOME: its pictures straight from Mutter
  59.7 with the GPU, 30.6 with the CPU at 1080p, and its dialog opens and can be cancelled, but no script could choose
  in it. **Nobody has tried a real GNOME, KDE or X11 session, and other graphics cards than AMD have not been tried.**
- **Watching still needs Wayland.** On an X11 desktop one can share but not see.

## 17. Freezes on a slow line (2026-12-22)

- **CPU encoder:** a picture that would keep the line busy for more than 250 ms is not sent but made again at half the size
  (`SoftEncoder` in `software.rs`). The full size is tried again every two seconds without sending the attempt, and may take
  longer while hardly anything moves. Line cut from 30 to 3 Mbit/s, made-up pictures in which everything moves, 40 s:

  | | first freeze | worst after it | pictures shown per second |
  |---|---|---|---|
  | before (3 runs) | 1361 to 1620 ms | 687 to 1694 ms | 19 to 21 |
  | now (4 runs) | 1099 to 1404 ms | 260 to 391 ms | 24 to 28 |

  The first freeze is hardly better: the line is full before anybody can know that it has become slower. The price is that
  moving pictures are half as sharp on a slow line. `/share stats` of the sender still names the wanted size.
- **GPU encoder: NOT solved, and dangerous.** The same test through VA-API hung the video engine (`vcn_unified_0` timeout)
  in 2 of 2 runs on an AMD 1002:7480, each time just after a new encoder at 960x540 with about 1.4 Mbit/s. The kernel reset it,
  and Mesa aborted wire, which no program can prevent. The first freeze before that was 1.2 and 1.4 s. The cause is unknown,
  and a real share on such a line may do the same. Next: find it on a computer that nobody is using.

## 18. When the network goes away or changes (2026-12-22)

**A room between two Rust clients survives it.** The WebRTC connection stays, with its keys and with the session of the two
people, so nobody is identified anew or less strictly; it only gets new addresses:

- The link looks every second at the computer's addresses. A new one gets a socket and is tried with every known address of the
  other person at once. The other side learns the new address from that packet, which only counts with the ICE password.
  The directory is not needed for it. That matters, because it goes on taking the old login for alive and refuses the new one.
- With a TURN server from the directory a new relay is opened, too.
- SCTP keeps what has not been confirmed and sends it again, each piece once and in order. Its pauses between attempts are 3 s at
  most (was 60 s).
- The hello says `moves`. With such a peer a room waits 120 s without a path, with others 15 s as before.

Measured in network namespaces, never on the real network, 6 s without any network and then another address
(`wire-cli/tests/moving.rs`): everything written meanwhile on both sides was there 3 to 4 s after the return, also after 60 s
away, behind routers with a relay, through a relay only, for a group without a room, in the middle of a file (300 MB, compared
byte by byte) and in a call. A screen share goes on after an interruption of up to about 10 s; then it ends, because a
camera must not stay on for nobody. A call ends after 20 s without a path (on top of the up to 20 s ICE needs to notice), for the same reason.

**When the other person really is gone,** the history marks the messages that nobody confirmed as "not delivered", and a line
says how many. SCTP's confirmations tell which edits, reactions and group messages were on their way; group messages go back to the
front of the queue and are sent again, and Rust shows a repeated one only once.

What does not work:

- **With a Python client** the room ends as before. It learns our new address and gets what we write, but `aioice` goes on sending
  to the old one, because that has the higher priority. So no confirmation comes back, and we say "not delivered, or not
  confirmed" about messages that may have been read. The same address coming back works.
- **Both directly connected, the one who stays behind a router that lets in only whom it knows, and no TURN server:** nobody can tell
  that router. The room ends. Signalling through the directory would not help while it refuses the new login.
- After a change the directory can refuse the login ("already online") until it notices that the old connection is dead. The open
  room is not affected, but new ones are. That needs a change in `wire-server.py`.
- Quitting wire in the middle of an interruption loses group messages that are waiting: they are only in memory, as before.

## 19. Watching shares in VP8 (2026-12-22)

The Android app sends H.264 only where the phone has an encoder its WebRTC library accepts (a Pixel 10 does, the emulator does not).
Otherwise it offers VP8, VP9 and AV1. wire used to answer that and then wait for pictures that could not come.

- **H.264 whenever it is offered, else VP8.** The answer names one format only, because WebRTC sends the first one in it: with both, a
  phone would encode VP8 with its processor although it can do H.264 in hardware. wire itself still sends H.264 only.
- **VP8 decoder: `vp8-decoder` 0.1.3**, Rust without dependencies, `(MIT OR Apache-2.0) AND BSD-3-Clause` (a port of the decoder in RFC 6386;
  its notice is part of the program, `/codec licence` shows it). No C compiler, the same on Windows, no download. Its only unsafe code
  are the SSE2 and NEON loop filters. Checked here: the same bytes as libvpx for 240 pictures each of 1280x720 and 854x1920; 2.1 and 3.3 ms
  per picture; damaged pictures (proptest) are errors or wrong pictures, never a crash. `vp8-encoder`, same source, is for tests only.
- Not taken: libvpx (BSD-3, but C with its own build system, hard on Windows), FFmpeg (only where version 9 is installed).
- **VP9 and AV1 are left out on purpose.** Every WebRTC program has to be able to send VP8 (RFC 7742), so they would reach nobody new. The Rust
  decoders (`rusty_vp9`, 37000 lines; `rav1d`, 50000 lines) have much unsafe code, and it would read what strangers send.
- **Nothing in common** (only VP9, say): refused at once, both sides are told, and ours says which formats were offered.
- The end of a share now says what happened: ended by the other person, connection lost, never connected, or connected without a picture.
- Proven with aiortc's libvpx as sender (1080p60, 60.0 pictures/s, longest gap 71 ms) and in tests that turn the picture during the share. **Not yet
  with the app itself**; that is on the phone's list.

## 20. How calls sound (2026-12-22)

Synthetic speech (Piper; voices LibriTTS-R, CC BY 4.0, and LJ Speech, public domain; no sound is in the repository) through real calls between two
clients on virtual devices, scored with ViSQOL (Apache-2.0; 1 to 5) and STOI (MIT; 0 to 1). Ten sentences, microphones with a hiss of -72 dBFS, 20 ms delay
each way with loss or jitter. "Both" = the two sides talk at the same time all the time, much more than people do.

| | Rust: ViSQOL, STOI | Python: ViSQOL, STOI |
|---|---|---|
| one talks, clean line | 3.97, 0.97 | 3.89, 0.95 |
| 2 % / 5 % loss | 3.92, 0.92 / 3.87, 0.96 | 3.67, 0.91 / 3.74, 0.97 |
| 20 ms jitter | 3.92, 0.92 | 3.82, 0.92 |
| both, clean line | 3.46 and 3.16, 0.93 and 0.90 | 2.47 and 1.48, 0.80 and 0.69 |
| both, 5 % loss | 3.32 and 2.89, 0.80 and 0.84 | 2.50 and 1.68, 0.78 and 0.70 |

- **Both at once: the echo canceller takes own words for echo.** It now uses WebRTC's other detector for headphones (`TransparentModeType::Hmm`).
  Mean of eight ways the voices can overlap, no echo: 2925 -> 2189 ms of speech lost out of about 31 s, STOI 0.75 -> 0.86. With a real echo
  nothing changes (1605 ms; Python 2871 ms), neither does the echo that is left (-28 to -51 dB), also when the echo starts in the middle of a call.
  What is still lost is mostly in the first sentence, about 1 s, while the canceller learns the room. Other settings of it gave nothing or let echo through.
- **Volume:** the automatic one began 15 dB up, so the first sentence was 9 dB too loud. It begins at 8 dB now: 4 dB too loud with a normal microphone, about 6 dB too
  quiet with a very quiet one. Python ends up 10 dB louder than Rust and clips up to 2 % of a sentence.
- **Beginnings of words:** the voice gate lost 20 to 40 ms of quiet voices without automatic volume; its floor is -62 dBFS now (was -55). Holding the sound back
  by 40 ms gave no more. Noise of a room opens it as rarely as before.
- **EasyEffects** takes over every recording; its gate turned 52 to 91 % of a quiet room into digital silence. A microphone **picked** with `/voice input` is now
  recorded directly (`node.dont-move`). The system's default still goes the way the desktop wants it.
- **Not judged by anybody's ears.**
- **Through the air** (laptop's own microphone and speakers, 78 s in all, peak -31 dBFS; the PC could not speak because its output was a headset): one
  recording, in memory only, through the old settings, the new ones and Python's processing: all within 1 dB, echo -52 -> about -57 dBFS between 200 and 7000 Hz, which is
  the room's own noise. So the headphone detector does no harm there, but how much echo is left below that noise is unknown. **Open:** in the live call before it, the second
  of two passes with the canceller sent back as much as without it (-59 dBFS, first pass -63). Not explained, maybe noise of the room. Not tried: louder, both sides talking.

## 21. A weak line the sender cannot see (2026-12-22)

On mobile data pictures leave here in time and then wait in a queue of the network. The sender said "22 pictures/s, longest gap 100 ms" while the viewer got 2.6 pictures/s
and gaps of 4 s. `feedback.rs` uses what comes back anyway: a viewer who keeps asking for a keyframe, and a round trip 600 ms above the best one. Then the bitrate goes down
at once, and `/share stats` says that their picture stood still or that the line holds it up.

Made-up pictures, CPU encoder, network namespaces with a queue of 2.5 s (`bench-share/rust/weakset.sh`); not a real mobile line and not the phone. Longest gap after the first
second, median (all runs), 5 runs before and 4 or 5 after:

| Line | before | after |
|---|---|---|
| automatic, 2.5 -> 0.6 -> 1.5 Mbit/s | 2.6 s (0.5 to 3.1) | 2.4 s (1.7 to 4.8): **not better** |
| 720p fixed, 0.6 Mbit/s | 2.6 s (1.8 to 6.6), 17 pictures/s | 2.5 s (0.8 to 7.3), 21 pictures/s: gaps **not better** |
| automatic, 1 Mbit/s, 2 % loss | 2.0 s (0.6 to 2.2) | 0.9 s (0.6 to 3.1): probably better, few runs |
| the same, packets out of order | not one picture shown, 5 of 5 | 0.5 s (0.3 to 0.5), 21 pictures/s: **solved** |

**Still open:** while the viewer waits for one lost packet to be repeated it asks for nothing, so the sender does not know: one gap of 7.3 s was told as 0.4 s. The Rust
viewer could ask for a keyframe when newer packets arrive and no picture does; a phone does what WebRTC does.

## 22. Memory over a long time (2026-12-22)

49 -> 63 MB in the 60 min soak: **no sign of a leak that grows with messages or time in a call**. Two soaks of 40 min with a call, 13 files of 20 MB and the heap's own numbers
beside RSS: one with 166 messages, one with 52874. Both end at the same RSS (60 to 64 MB), of which the program uses 9 to 11 MB and 34 to 36 MB are freed memory that glibc keeps.
RSS goes up in steps with files, less each time; what the program uses rose by 0.1 to 1.2 MB in the last 20 min and 6 files, not looked into further. In the 60 min soak
RSS was level from minute 43 on. History (500 messages) and the list against repeats (4096) have limits. Giving memory back (`malloc_trim`) would need
unsafe code for about 30 MB; not done.

## 23. Beginning on a line nobody knows (2026-12-22)

- **A share began as if the line carried 26 Mbit/s.** A mobile cell with 1 Mbit/s keeps that in a queue of seconds, the viewer sees one picture and then nothing for 4 to 6 s, and
  the sender hears of it after the same seconds. `Rate::careful` begins with 1 Mbit/s and at most doubles every 0.7 s until something was too much.
- **Lowest bitrate 150 kbit/s** (was 400): the pacer lets out no more than the estimate, so an encoder that makes more fills the queue again and again.
- **Another bitrate without another encoder** (`live_rate.rs`, the only unsafe code of the CPU encoder). OpenH264 refuses a target above its limit, and the crate `openh264`
  sets both to the same. The first version set the target first, so every step up was refused and quietly cost a new encoder and a keyframe. Now limit up, target, limit down, with a test for both ways.
  This was also why section 12 found that raising it "costs a keyframe too".
- **A picture in which everything changes begins without details** (`SoftEncoder`). OpenH264 cannot keep such a picture small. Making it coarser (least quantiser 38, then 44) did,
  but the limit had to stay for the pictures after it, and those then used a quarter of the bitrate: at 720p and 1.5 Mbit/s 340 to 540 kbit/s. Now the picture is softened (means of 8x8 pixels,
  a tenth of the bytes) and the next ones bring the details, as fast as 1.5 times the budget of a picture allows: sharp after 13 to 19 pictures, 86 to 114 % of the bitrate used, nothing left out.
  If that is too much within 2 s, half the size as before. Softening costs 2 ms per 720p picture, only during that time.
- **Little sent also meant little estimated.** At the first sign of a queue the estimate is cut to 85 % of what arrived; with an encoder that sent a tenth of the line it fell from 3.6 Mbit/s
  to 0.24. With the bitrate really used this no longer shows. The rule itself is unchanged, so after a still picture it can still happen.
- **Fewer pictures before smaller ones on a weak line:** 720p at 15 per second from 500 kbit/s, 540p15 from 250. Text stays readable. A slow CPU still gets 540p30, then 360p30.

Made-up lines, a real libwebrtc viewer, 35 s, 3 runs each with a page of text (720p) or, marked *, scenery that changes everywhere:

| line | used, Mbit/s | shown | longest gap |
|---|---|---|---|
| 1 Mbit/s | 0.74 to 0.80 | 720p, 15/s | 133 to 267 ms |
| 1 Mbit/s with 1 % loss * | 0.58 to 0.74 | mostly 540p to 720p, 14 to 15/s | 167 to 217 ms |
| 1.5 Mbit/s | 1.02 to 1.18 | 720p, 15/s | 133 to 150 ms |
| 1.5 Mbit/s in bursts, like a mobile cell | 1.04 to 1.07 | 720p, 15/s | 100 to 167 ms |
| 2.5 Mbit/s * | 1.89 to 1.94 | 720p, 27 to 28/s | 100 to 133 ms |
| 2.5, then 0.6, then 1.5 * | 0.90 to 0.95 | 360p to 720p, 16 to 17/s | 283 to 300 ms |
| jumping 0.5 to 2.6 with holes of 0.4 s, 0.3 % loss | 0.68 to 1.19 | mostly 540p to 720p, 15 to 19/s | 233 to 835 ms |
| Wi-Fi | 2.93 to 2.96 | 720p, 29 to 30/s | 57 to 107 ms |

The version before used 0.29 on the bursts line, at 360p to 720p, and text below 18 px could not be read; now 10 px can. In one of three Wi-Fi runs with scenery the CPU of the laptop (saving power) was too slow and the size went
to 540p. Not measured again on a real mobile line yet.

### Who encodes: the CPU, unless the user asks for the graphics card (2026-12-24, `session.rs`)

The video engine of an AMD card hung twice (section 17) and the kernel had to reset it, on the card that also draws the screen. A share is not worth that risk, so 2.0 encodes on the CPU everywhere, whatever the card is.

- **Opt-in:** "Share with graphics card" in /settings, kept per computer (`share_with_gpu` in the local file, not synced). The old `stream_hardware`, which is on for everybody coming from 1.x, now only means
  watching. Nothing changes over to the card by itself, also not when the CPU codec is missing: then the share says so.
- **Opted in** the card works from the beginning, never with less than 800,000 pixels or 4 Mbit/s. If it does not work, or the line carries less than 3 Mbit/s for 5 s, the CPU does the rest of that share.
- An automatic change on a good line was written and tested with made-up encoders on 2026-12-23 and taken out again.
- **What the CPU reaches** (Ryzen 7 7735HS, saving power, one thread, scenery that changes everywhere): 11.5 ms per 1080p picture, 4.7 ms at 720p. It begins at 720p30 and takes the next step after 2 s when
  that would use less than 40 % of the time: 1080p30 here. 1080p60 needs a CPU about twice as fast. One half as fast stays at 900p30 or 720p30.
- **One thread.** OpenH264 can only use more with slices of limited size; that made it 25 to 35 % faster and broke its bitrate control (up to 56 of 90 pictures left out at 720p).
- Tested with made-up encoders (`tests/engine.rs`); no real video engine was used.

### A call next to a share (2026-12-24, `vendor/str0m/src/pacer/flight.rs`)

A line that suddenly carries little fills its queue with what the share still sends, and the call waits behind it. On mobile data the call was 5.6 s late. In the lab a line falling from 5 to 0.4 Mbit/s
did the same: 5.1 s late, more than 400 ms for 12 s, because the estimate needs half a second to react and the share then went on just fast enough to keep the queue full.

- Not more is sent than came through lately within the shortest round trip and 60 ms. That holds before any estimate has changed.
- When the round trip is 300 ms longer than the shortest, only one packet per 200 ms goes out until the queue is gone, and what the line carried before is forgotten.
- Repeats go through the same limit. Pictures wait at the encoder, which then makes fewer, instead of being thrown away at the cost of a keyframe.

Voice next to a share in the lab (`page` of text at 720p, 5 s of queue, 3 runs each, 50 packets a second on the same line, the way there alone takes 45 ms):

| line | before: latest / late by more than 400 ms | now |
|---|---|---|
| 5, after 10 s 0.4, after 22 s 2 Mbit/s | 5.1 s / 11.8 s of the call | 1.7, 1.7, 2.5 s / 2.1, 2.2, 3.2 s |
| 3, then 0.25 for 3 s, 3, 0.5 for 6 s, 3 | 2.7 to 2.8 s / 2.7 to 4.1 s | 2.2 to 2.5 s / 2.6 to 2.7 s |
| jumping 0.5 to 2.6 with holes | not measured | 0.28 to 0.36 s / never |
| 1, 2 Mbit/s and Wi-Fi, steady | 0.4 s at most | 0.36 s at most / never |

What is left is what was on its way when the line broke down: 0.25 Mbit/s need 2 s for what 3 Mbit/s carry in 0.17 s. Not measured on a real mobile line yet.

## 24. The microphone in calls (2026-12-25)

- **Open by default**, decided by the owner: a call should work like one on a phone. It opens the device when the call connects, not while it rings, and closes it at the end. Only an own `/call` that is
  answered within 90 s or an own `/acceptcall` leads there; `tests/voice.rs` lets a hostile program send every other order of signals.
- **"ptt" in the settings is not a choice.** Wire 1.x writes it for everybody as soon as anything is saved. So `voice_ptt_chosen` marks a real one, and a key other than F12 counts too. 1.x drops the mark when it saves;
  when its settings come back over the server it is put in again if push-to-talk was chosen here, or if "open" became "ptt" there. Somebody who chose push-to-talk in 1.x with F12 cannot be told
  apart and gets an open microphone, with the line saying so. `voice_mode` itself is not rewritten, so a computer with 1.x keeps its behaviour.
- **Muting** ends with the call. While somebody asked during it may still answer it stays, or they would hear who has just muted themselves.

## 25. A share that stayed small on a good mobile line (2026-12-27, `vendor/str0m/src/bwe/probe/bursts.rs`, `rate.rs`)

On real mobile data one of two rounds sat at 640x360 and 0.25 Mbit/s for 25 s, on a line that carried 7 Mbit/s by plain download just before and after. The call beside it was fine.

- **Not the processor.** A starved sender leaves another trace in the lab: steps of 30 pictures/s, a bitrate that stays above 1.2 Mbit/s, never "packets wait too long". The real log had 15 pictures/s and a falling
  estimate, and the game that was suspected had ended before that round.
- **Probes too short for a cell.** It sends in bursts, 5 to 40 ms apart. Five packets in 15 ms arrive as one lump, which is refused as impossible, or on both sides of a pause, which reads as a tenth of the line and was
  believed at once. With much being sent the probes are larger and work, so this only shows after a dip. The estimate cannot grow far without probes, as it stays below 1.5 times what is sent.
- Now a probe lasts up to 100 ms, but has no more than 15 KB because of that. The first two and the one after a large drop stay small. A result below the estimate counts when a second probe says so too, and then the better one.
- The probe without need went to twice the wish, up to 100 KB. It fires more often now that the estimate is right, and held up a call for 2 s once. Now it goes to twice the estimate at most.
- `Rate` waited 4 to 6 s per step after a dip, as if going up had been a mistake. While the estimate allows three times the present bitrate it is 1 s.

Made-up lines with bursts, a call beside the share, before and after (each number one run, 35 s):

| line | before | now |
|---|---|---|
| 0.4 Mbit/s for 6 s, then 7: seconds until 2 Mbit/s are used again | 16, 18, 25, 16, once never | 5, 7, 11, 9, 9 |
| the same, Mbit/s used after that | 0.86 to 2.05 | 2.17 to 3.48 |
| the same, call later than 400 ms | 0.5 to 0.7 s of it | 0.4 to 0.7 s |
| 7 Mbit/s, two dips of half a second | 3.4 to 4.4 | 3.5 to 4.5: no difference |
| 7 Mbit/s steady; Wi-Fi | 4.1 to 4.4; 5.5 | 4.1 to 4.4; 5.5 |
| 5, then 0.4, then 2: call later than 400 ms | 3.0 to 3.1 s | 2.2 to 3.1 s |
| 3, 0.25 for 3 s, 3, 0.5 for 6 s, 3: the same | 2.7 s | 2.7 to 3.4 s |
| 1 Mbit/s with 1 % loss | 0.56 to 0.69 | 0.50 to 0.56, as many pictures |

Worse, and accepted: in the second dip of the last but one line the call is up to 0.7 s late, because the share uses the line again by then; before, it was still at 0.2 Mbit/s. On a very weak line with loss the longer probes cost
about 17 % of the bitrate. Probes of 10 KB did not, but then the call was late more often on a jumping line. Not measured on a real mobile line yet.
