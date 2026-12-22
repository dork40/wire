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
  a software implementation is chosen by itself when no hardware encoder or decoder works, or when the GPU
  cannot take the compositor's images. It starts low (720p30 or 540p30) and steps by measured encoding time.
- Chat, files and voice never load `wire-media`'s GPU code.
