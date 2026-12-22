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

**What it costs.** We gather addresses ourselves and need a TURN client. Plan: `rtc-turn` (the socket-free
TURN client of the webrtc-rs project) next to str0m, for STUN and TURN.

**Not tested yet:** media against aiortc, loss, TURN. If the media test in phase 2 fails for a reason in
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
