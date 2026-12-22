# Wire in Rust (work in progress)

Not a replacement for the Python client yet. It can sign up, sign in, add friends, open a room and chat, with the
same accounts, files and server as Wire 1.8. Rooms open directly, through routers (STUN) or over a TURN relay, and
groups work.

- `PROTOCOL.md`: the protocol as the Python code implements it
- `DECISIONS.md`: library choices and deliberate differences
- `crates/wire-core`: identity, encryption, storage, directory client, room rules
- `crates/wire-p2p`: WebRTC connections and the client engine
- `crates/wire-media`: screen, window and webcam capture, encoder, viewer window (Linux)
- `crates/wire-cli`: the `wire-rs` terminal program

Tests, including the ones against the Python client (Linux, needs a Python with Wire's dependencies):

    WIRE_TEST_PYTHON=/path/to/python WIRE_TEST_TURNSERVER=/path/to/turnserver cargo test -- --include-ignored
    cargo clippy --all-targets -- -D warnings

`wire-rs` uses Wire's normal data folder. Set `XDG_DATA_HOME` to another folder to try it without your account.
