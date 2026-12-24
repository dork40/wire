# wire-rs

![Written in Rust, 1.91 or newer](https://img.shields.io/badge/Rust-1.91+-b7410e?logo=rust&logoColor=white)
![status: preview](https://img.shields.io/badge/status-preview-orange)

wire's client, written in Rust. It does chat, groups, files, voice calls, and screen and webcam sharing, with the same
accounts, files and server as the Python version. It isn't released yet; the [main README](../README.md) has the
measured numbers and says what isn't finished.

```sh
cargo build --release --locked -p wire-cli
XDG_DATA_HOME=~/wire-rs-test ./target/release/wire-rs    # with an empty data folder
```

This needs Rust 1.91, a C compiler, `cmake`, `clang` and FFmpeg 9 with its headers. `scripts/build-linux.sh` builds
in a container instead, for older distributions.

| Crate | |
|---|---|
| `crates/wire-core` | accounts, encryption, files on disk, the directory connection, room and transfer rules |
| `crates/wire-p2p` | the direct WebRTC connections, STUN and TURN, and the client engine |
| `crates/wire-media` | capture, encoding and viewing of screens, windows and webcams |
| `crates/wire-voice` | calls: Opus, jitter buffer, echo and noise handling, sound devices |
| `crates/wire-cli` | `wire-rs`, the terminal program |

- [PROTOCOL.md](PROTOCOL.md): the protocol, as the Python code implements it
- [DECISIONS.md](DECISIONS.md): library choices, measurements and deliberate differences
- [PARITY.md](PARITY.md): every command and how it was tested

`vendor/str0m` is a changed copy of str0m that repairs lost video packets for longer (see its `WIRE.md`).

## Tests

```sh
cargo test --locked -p wire-core
cargo clippy --all-targets -- -D warnings
```

The full run also starts the Python client and a TURN server. It needs Linux, a Python with wire's dependencies, and coturn:

```sh
WIRE_TEST_PYTHON=/path/to/python WIRE_TEST_TURNSERVER=/path/to/turnserver cargo test -- --include-ignored
```
