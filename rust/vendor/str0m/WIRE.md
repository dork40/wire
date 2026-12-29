# Changed copy of str0m 0.26.0

From crates.io, without examples and tests. Four constants differ:

| | original | here |
|---|---|---|
| `register_nack.rs` `MAX_MISORDER` | 100 packets | 2000 |
| `register_nack.rs` `MAX_NACKS` | 5 | 10 |
| `register_nack.rs` `DEFAULT_RTT` | 100 ms | 40 ms |
| `session.rs` `NACK_MIN_INTERVAL` | 33 ms | 5 ms |

A lost packet is asked for again only while it is among the last `MAX_MISORDER` packets. 1080p60 at 12 Mbit/s
sends about 1200 packets a second, so 100 packets are 80 ms: often less than one repeat request takes. After that
the picture is given up and the share stands still until a keyframe arrives. Measurements: DECISIONS.md, section 8.

Added, marked `Wire:` in the source (`register_nack.rs`, `register.rs`, `receive.rs`), tested by `scripts/test_str0m.sh`:

- `StreamRx::set_repeat_history`: the sender keeps only so many packets for repeating. A lost packet is given up once
  that many newer ones have arrived. aiortc keeps 128; without this, a gap was noticed 0.57 s late.
- `StreamRx::round_trip`: the round trip time measured from answered repeat requests when the other side sends no
  reports for it (aiortc does not). Retries then come after 15 ms instead of 45 ms on a 10 ms path.

- `StreamTx::round_trip`: from the last report of the viewer. A long one shows a queue in the network (`wire-media/src/feedback.rs`).

- `pacer/flight.rs`, `PacerImpl::hold`, `TwccSendRegister::in_flight`: a limit for what is on its way, so that a call next to a share does not wait behind it.
- `TwccSendRegister` keeps 5000 packets instead of 1000.
- `bwe/probe/bursts.rs`, `bwe/probe/control.rs`, `bwe/mod.rs`: longer probes, because a mobile cell sends in bursts; one low probe is not believed; the periodic probe
  stays near the estimate (DECISIONS.md, section 25).

For changing networks (`lib.rs`, `sctp/snap.rs`), tested by `wire-cli/tests/moving.rs`:

- `Rtc::take_new_address`: the peer speaks from an address it had not used before.
- `Rtc::check_paths_again`: ICE forgets pairs of addresses after about 20 s without an answer; this brings them back.
- The longest pause between SCTP's attempts is 3 s instead of 60 s.

To update: copy the new version, apply the changes, run the share benchmark with loss. If str0m makes them
configurable, delete this folder and the `[patch]` in `rust/Cargo.toml`.
