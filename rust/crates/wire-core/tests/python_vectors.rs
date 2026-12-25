//! Everything here was produced by the Python client (`scripts/vectors.py make`).
use serde_json::Value;
use wire_core::crypto::{self, Kdf, Vault};
use wire_core::frame::{Decoder, Frame};
use wire_core::identity::{Account, Identity};
use wire_core::session::{Handshake, Hello, Kind, Session};

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../vectors/python.json")).unwrap()
}
fn text<'a>(value: &'a Value, path: &str) -> &'a str {
    value.pointer(path).and_then(Value::as_str).unwrap_or_else(|| panic!("no string at {path}"))
}
fn bytes(value: &Value, path: &str) -> Vec<u8> {
    hex::decode(text(value, path)).unwrap()
}
fn key(value: &Value, path: &str) -> [u8; 32] {
    bytes(value, path).try_into().unwrap()
}
fn user(v: &Value, who: &str) -> Identity {
    Identity::from_keys(
        text(v, &format!("/users/{who}/name")),
        key(v, &format!("/users/{who}/private")),
        key(v, &format!("/users/{who}/sign_private")),
    )
}

#[test]
fn password_derivation_matches() {
    for case in vectors()["kdf"].as_array().unwrap() {
        let kdf = Kdf::from_json(&case["params"]).unwrap();
        let secret = crypto::derive(text(case, "/password"), &bytes(case, "/salt"), kdf).unwrap();
        assert_eq!(hex::encode(*secret), text(case, "/secret"));
    }
}

#[test]
fn fernet_tokens_open() {
    for case in vectors()["fernet"].as_array().unwrap() {
        let vault = Vault::new(&key(case, "/secret"));
        assert_eq!(vault.open(text(case, "/token")).unwrap(), bytes(case, "/plain"));
    }
}

#[test]
fn public_keys_fingerprint_and_safety_number_match() {
    let v = vectors();
    let (alice, bob) = (user(&v, "alice"), user(&v, "bob"));
    assert_eq!(alice.public().to_vec(), bytes(&v, "/users/alice/public"));
    assert_eq!(alice.sign_public().to_vec(), bytes(&v, "/users/alice/sign_public"));
    assert_eq!(crypto::fingerprint(&alice.public()), text(&v, "/fingerprint"));
    for (a, b) in [(&alice, &bob), (&bob, &alice)] {
        let number = crypto::safety_number(&a.public(), &a.sign_public(), &b.public(), &b.sign_public());
        assert_eq!(number, text(&v, "/safety_number"));
    }
}

#[test]
fn directory_signatures_match() {
    let v = vectors();
    let alice = user(&v, "alice");
    let (nonce, server) = (bytes(&v, "/directory/nonce"), key(&v, "/directory/server_public"));
    // Ed25519 is deterministic, so our own signature must be the same bytes.
    assert_eq!(
        alice.sign(&crypto::login_proof_bytes("Alice", &nonce)).to_vec(),
        bytes(&v, "/directory/login_signature")
    );
    let proof = crypto::directory_proof_bytes("Alice", &alice.public(), &alice.sign_public(), &nonce);
    crypto::verify(&server, &proof, &bytes(&v, "/directory/server_signature")).unwrap();
    let identity = crypto::directory_identity_bytes("Alice", &alice.public(), &alice.sign_public());
    crypto::verify(&server, &identity, &bytes(&v, "/directory/identity_signature")).unwrap();
    assert!(crypto::verify(&server, &proof, &bytes(&v, "/directory/identity_signature")).is_err());
}

fn sessions(v: &Value) -> (Session, Session) {
    let now = v["handshake"]["now"].as_i64().unwrap();
    let hello =
        |who: &str| -> Hello { serde_json::from_value(v["handshake"][format!("{who}_hello")].clone()).unwrap() };
    let mine = |who: &str| Handshake::resume(hello(who), key(v, &format!("/handshake/{who}_ephemeral_private")));
    let alice = mine("alice").finish(&user(v, "alice"), &hello("bob"), "bob", now).unwrap();
    let bob = mine("bob").finish(&user(v, "bob"), &hello("alice"), "alice", now).unwrap();
    (alice, bob)
}

#[test]
fn handshake_reaches_the_python_session_key() {
    let v = vectors();
    let (alice, bob) = sessions(&v);
    assert!(alice.has_key(&key(&v, "/handshake/session_key")));
    assert!(bob.has_key(&key(&v, "/handshake/session_key")));
    assert_eq!(alice.peer_name(), "bob");
    assert!(alice.has_cap("voice-dc") && alice.has_cap("file-bin"));
}

#[test]
fn every_python_frame_type_opens() {
    let v = vectors();
    let (_, mut bob) = sessions(&v);
    let mut kinds = Vec::new();
    for case in v["frames"].as_array().unwrap() {
        let mut decoder = Decoder::default();
        // One byte at a time: the data channel does not keep frame borders.
        for byte in bytes(case, "/wire") {
            decoder.push(&[byte]);
        }
        let frame = decoder.next().unwrap().expect("a whole frame");
        assert!(decoder.is_empty());
        let opened = bob.open(&frame).unwrap();
        let plain = bytes(case, "/plain");
        match opened.kind {
            Kind::Message => {
                assert_eq!(opened.plain, plain);
                assert_eq!(opened.id.as_deref().map(str::len), Some(32));
            }
            Kind::Audio => assert_eq!(opened.plain, plain),
            Kind::FileBinary => {
                let (header, chunk) = opened.file_chunk().unwrap();
                assert_eq!((header["offset"].as_u64(), chunk), (Some(131072), &plain[..]));
            }
            _ => {
                let expected: Value = serde_json::from_slice(&plain).unwrap();
                assert_eq!(opened.json().unwrap(), expected);
            }
        }
        assert!(bob.open(&frame).is_err(), "a replayed frame must be refused");
        kinds.push(text(case, "/type").to_owned());
    }
    kinds.sort();
    kinds.dedup();
    assert_eq!(kinds, ["audio", "control", "file_bin", "file_relay", "image", "msg", "voice"]);
}

#[test]
fn a_changed_frame_is_refused() {
    let v = vectors();
    let (_, mut bob) = sessions(&v);
    let mut raw = bytes(&v["frames"][7], "/wire");
    *raw.last_mut().unwrap() ^= 1;
    let mut decoder = Decoder::default();
    decoder.push(&raw);
    let frame = decoder.next().unwrap().unwrap();
    assert!(matches!(frame, Frame::Binary(_)));
    assert!(bob.open(&frame).is_err());
}

#[test]
fn python_account_unlocks() {
    let v = vectors();
    let account: Account = serde_json::from_value(v["store"]["users"]["alice"].clone()).unwrap();
    let unlocked = account.unlock(text(&v, "/store/password")).unwrap();
    assert_eq!(unlocked.identity.name(), "Alice");
    assert!(account.unlock("wrong").is_err());
}

#[test]
fn python_history_and_contacts_open() {
    let v = vectors();
    let vault = Vault::new(&key(&v, "/store/secret"));
    let history: Value = serde_json::from_slice(&vault.open(text(&v, "/store/history")).unwrap()).unwrap();
    assert_eq!(history[0]["text"], "first ✓");
    assert_eq!(history[0]["read"], true);
    assert_eq!(history[1]["reply_to"], "1".repeat(32));
    let contacts: Value = serde_json::from_slice(&vault.open(text(&v, "/store/contacts")).unwrap()).unwrap();
    assert_eq!(contacts["identities"]["bob"]["public"], crypto::b64(&user(&v, "bob").public()));
    assert_eq!(wire_core::store::history_file_name("Alice", "bob"), text(&v, "/store/history_name"));
}

#[test]
fn recovery_proofs_match() {
    let v = vectors();
    let secret = key(&v, "/recovery/secret");
    let verifier = crypto::recovery_verifier(&secret);
    assert_eq!(hex::encode(verifier), text(&v, "/recovery/verifier"));
    assert_eq!(hex::encode(crypto::recovery_legacy_proof(&secret)), text(&v, "/recovery/legacy"));
    assert_eq!(
        hex::encode(crypto::recovery_answer(&verifier, &bytes(&v, "/recovery/challenge"))),
        text(&v, "/recovery/proof")
    );
}
