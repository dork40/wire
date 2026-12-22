# Changed copy of str0m 0.26.0

From crates.io, without examples and tests. Four constants differ, everything else is the original:

| | original | here |
|---|---|---|
| `register_nack.rs` `MAX_MISORDER` | 100 packets | 2000 |
| `register_nack.rs` `MAX_NACKS` | 5 | 10 |
| `register_nack.rs` `DEFAULT_RTT` | 100 ms | 40 ms |
| `session.rs` `NACK_MIN_INTERVAL` | 33 ms | 5 ms |

A lost packet is asked for again only while it is among the last `MAX_MISORDER` packets. 1080p60 at 12 Mbit/s
sends about 1200 packets a second, so 100 packets are 80 ms: often less than one repeat request takes. After that
the picture is given up and the share stands still until a keyframe arrives. Measurements: DECISIONS.md, section 8.

To update: copy the new version, apply the four changes, run the share benchmark with loss. If str0m makes them
configurable, delete this folder and the `[patch]` in `rust/Cargo.toml`.
