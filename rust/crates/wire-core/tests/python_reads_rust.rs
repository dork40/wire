//! The other direction: Rust writes, `wire.py` itself reads (`scripts/vectors.py check`).
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set to a Python that has wire's dependencies.
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use wire_core::crypto::{self, Kdf, Vault};
use wire_core::identity::{Account, Identity};
use wire_core::session::{Handshake, Hello, Kind};
use wire_core::store::{Contacts, Record, encode_records};

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../vectors/python.json")).unwrap()
}
fn key(value: &Value, path: &str) -> [u8; 32] {
    hex::decode(value.pointer(path).unwrap().as_str().unwrap()).unwrap().try_into().unwrap()
}

fn rust_vectors() -> Value {
    let v = vectors();
    let user = |who: &str, name: &str| {
        Identity::from_keys(
            name,
            key(&v, &format!("/users/{who}/private")),
            key(&v, &format!("/users/{who}/sign_private")),
        )
    };
    let (alice, bob) = (user("alice", "Alice"), user("bob", "bob"));
    let now = v["handshake"]["now"].as_i64().unwrap();
    let bob_hello: Hello = serde_json::from_value(v["handshake"]["bob_hello"].clone()).unwrap();

    // A fresh handshake made by Rust. The script proves the key by opening the frames.
    let handshake = Handshake::start(&alice, now).unwrap();
    let alice_hello = handshake.hello().clone();
    let mut session = handshake.finish(&alice, &bob_hello, "bob", now).unwrap();

    let mut frames = Vec::new();
    let mut add = |kind: &str, plain: &[u8], wire: Vec<u8>| {
        frames.push(json!({"type": kind, "plain": hex::encode(plain), "wire": hex::encode(wire)}));
    };
    let message = "from rust ✓ \u{1F600}\nline two";
    add("msg", message.as_bytes(), session.seal_message(message, &"1".repeat(32), None).unwrap());
    let control = json!({"kind": "typing"});
    add("control", control.to_string().as_bytes(), session.seal_json(Kind::Control, &control).unwrap());
    let voice = json!({"kind": "offer", "codecs": ["opus"]});
    add("voice", voice.to_string().as_bytes(), session.seal_json(Kind::Voice, &voice).unwrap());
    let image = json!({"kind": "end", "id": "d".repeat(32)});
    add("image", image.to_string().as_bytes(), session.seal_json(Kind::Image, &image).unwrap());
    let file = json!({"kind": "end", "id": "e".repeat(32), "size": 3, "name": "ü.txt"});
    add("file_relay", file.to_string().as_bytes(), session.seal_json(Kind::File, &file).unwrap());
    add("audio", b"\xa5W2audio", session.seal(Kind::Audio, b"\xa5W2audio").unwrap());
    let chunk = [7u8; 4096];
    add("file_bin", &chunk, session.seal_file_chunk(&"e".repeat(32), 131072, &chunk).unwrap());

    let nonce = [9u8; 32];
    let secret = [5u8; 32];
    let vault = Vault::new(&secret);
    let records = [
        Record::new("1".repeat(32), "Alice", "from rust ✓", None),
        Record::new("2".repeat(32), "bob", "reply", Some("1".repeat(32))),
    ];
    let mut contacts = Contacts::default();
    contacts.trust("bob", &bob.public(), &bob.sign_public()).unwrap();
    let (account, _) = Account::create("rusty", "a rust password").unwrap();

    json!({
        "kdf": [{"password": "pässwörd", "salt": hex::encode([3u8; 16]), "params": Kdf::CURRENT.to_json(),
                 "secret": hex::encode(*crypto::derive("pässwörd", &[3u8; 16], Kdf::CURRENT).unwrap())}],
        "fernet": [{"secret": hex::encode(secret), "plain": hex::encode("rust ✓"), "token": vault.seal("rust ✓".as_bytes())}],
        "login": {"nonce": hex::encode(nonce), "signature": hex::encode(alice.sign(&crypto::login_proof_bytes("Alice", &nonce)))},
        "handshake": {"alice_hello": alice_hello, "bob_hello": bob_hello},
        "frames": frames,
        "store": {"secret": hex::encode(secret), "history": vault.seal(&encode_records(&records)),
                  "contacts": vault.seal(&contacts.to_bytes()), "users": {"rusty": account},
                  "account": "rusty", "password": "a rust password"},
    })
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn python_accepts_rust_output() {
    let python = std::env::var("WIRE_TEST_PYTHON").expect("set WIRE_TEST_PYTHON");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/vectors.py");
    let mut child = Command::new(python)
        .args([script, "check", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(rust_vectors().to_string().as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stdout).contains("python accepted the rust vectors"));
}
