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
no picture passes through the CPU, and there is no portal dialog. Tested on Hyprland 0.57 only. Other desktops
need the portal with PipeWire, which is not written.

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
- `turns:` (TLS) is written, with the Mozilla root certificates, but **not tested**.
- `WIRE_STUN=host:port` replaces Google's STUN server, empty turns it off.
- str0m starts its checks only after a first `Input::Timeout`. Without it the answering side stays silent, which
  works on one network and fails between two routers.
- The search for addresses may take 2 s (STUN) to 4 s (TURN) when a server does not answer. It runs in the
  background, so the client stays responsive.
- Group messages wait up to 45 s for a link, then are kept in memory and tried again every 20 s, like Python.

## 7. Older computers

Wire has to run well on old and weak machines, so nothing may depend on a GPU except fast video.

- Release builds target baseline x86-64. Libraries that use AVX2 or AES instructions must detect them while running.
- Encoder, decoder and viewer sit behind interfaces in `wire-media` (`video.rs`). VA-API is one implementation;
  a software implementation shall be chosen by itself when no hardware encoder or decoder works, or when the GPU
  cannot take the compositor's images. It shall start low (720p30 or 540p30) and step by measured encoding time.
  **Not written yet**; only the interfaces exist. Baseline release builds have not been set up or tested either.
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

Still open: more than 60 fps, a real Wi-Fi link, two shares at once, H.264 above 1080p with old viewers, and all of
section 7 for video.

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
