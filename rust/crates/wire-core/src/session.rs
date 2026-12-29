//! The signed v3 handshake and the encrypted frames that follow it.
use std::collections::{HashSet, VecDeque};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::crypto::{self, Key, KeyShare, b64, unb64, unb64_array};
use crate::frame::{self, Frame};
use crate::identity::{Identity, exchange};
use crate::{Error, MAX_MESSAGE_CHARS, Result, valid_id};

const MAX_CLOCK_SKEW: u64 = 120;
const REPLAY_WINDOW: usize = 4096;
/// Features this client really has.
const CAPS: &[&str] = if cfg!(any(target_os = "linux", windows)) {
    &[VOICE_CHANNEL, "file-bin", CAMERA, MOVES]
} else {
    &["file-bin", MOVES]
};
/// Sound on a channel of its own, where a lost packet does not hold up the next ones.
pub const VOICE_CHANNEL: &str = "voice-dc";
/// This client can show a camera : it shows such an offer as a camera, next to a screen share. Older ones would call it a
/// screen, so they are not asked.
pub const CAMERA: &str = "camera";
/// Keeps a connection when either side gets into another network, and waits longer for the other one.
pub const MOVES: &str = "moves";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    public: String,
    sign_public: String,
    #[serde(default)]
    ephemeral: String,
    nonce: String,
    timestamp: i64,
    signature: String,
    #[serde(default)]
    caps: Value,
}

/// Our half of a handshake. Dropping it destroys the ephemeral key.
pub struct Handshake {
    hello: Hello,
    ephemeral: StaticSecret,
}

impl Handshake {
    pub fn start(me: &Identity, now: i64) -> Result<Handshake> {
        let ephemeral = StaticSecret::from(crypto::random::<32>()?);
        let (ephemeral_public, nonce) = (PublicKey::from(&ephemeral).to_bytes(), crypto::random::<16>()?);
        let (public, sign_public) = (me.public(), me.sign_public());
        let signed = crypto::peer_hello_bytes(me.name(), &public, &sign_public, &ephemeral_public, &nonce, now);
        let hello = Hello {
            kind: "hello".into(),
            name: me.name().into(),
            public: b64(&public),
            sign_public: b64(&sign_public),
            ephemeral: b64(&ephemeral_public),
            nonce: b64(&nonce),
            timestamp: now,
            signature: b64(&me.sign(&signed)),
            caps: json!(CAPS),
        };
        Ok(Handshake { hello, ephemeral })
    }

    /// Rebuilds a handshake from its parts. Only useful with test vectors.
    #[doc(hidden)]
    pub fn resume(hello: Hello, ephemeral: Key) -> Handshake {
        Handshake { hello, ephemeral: StaticSecret::from(ephemeral) }
    }

    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Checks the peer's hello and derives the session. The caller still has to compare
    /// `peer_public` and `peer_sign_public` with the directory and the stored contact.
    pub fn finish(self, me: &Identity, peer: &Hello, expected: &str, now: i64) -> Result<Session> {
        if peer.kind != "hello" {
            return Err(Error::Invalid("bad handshake"));
        }
        if peer.name.to_lowercase() != expected.to_lowercase() {
            return Err(Error::Invalid("connected peer is someone else"));
        }
        if peer.ephemeral.is_empty() {
            return Err(Error::Invalid("the peer runs an older Wire; ask them to update to 1.6.0"));
        }
        if now.abs_diff(peer.timestamp) > MAX_CLOCK_SKEW {
            return Err(Error::Invalid("bad signed peer handshake (check the clock on both computers)"));
        }
        let (public, sign_public): (Key, Key) = (unb64_array(&peer.public)?, unb64_array(&peer.sign_public)?);
        let (ephemeral, nonce): (Key, [u8; 16]) = (unb64_array(&peer.ephemeral)?, unb64_array(&peer.nonce)?);
        let signed = crypto::peer_hello_bytes(&peer.name, &public, &sign_public, &ephemeral, &nonce, peer.timestamp);
        crypto::verify(&sign_public, &signed, &unb64(&peer.signature)?)?;

        let (my_ephemeral, my_nonce) = (PublicKey::from(&self.ephemeral).to_bytes(), unb64_array(&self.hello.nonce)?);
        let key = crypto::session_key(
            &*me.exchange(&public)?,
            &*exchange(&self.ephemeral, &ephemeral)?,
            KeyShare { nonce: &my_nonce, ephemeral: &my_ephemeral },
            KeyShare { nonce: &nonce, ephemeral: &ephemeral },
        );
        let caps = peer.caps.as_array().map_or(&[][..], Vec::as_slice).iter().take(32);
        Ok(Session {
            cipher: Aes256Gcm::new(&(*key).into()),
            check: Sha256::digest(*key).into(),
            peer_name: peer.name.clone(),
            peer_public: public,
            peer_sign_public: sign_public,
            caps: caps.filter_map(Value::as_str).filter(|cap| cap.len() <= 32).map(str::to_owned).collect(),
            nonces: NonceWindow::default(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Message,
    Control,
    Image,
    Voice,
    Audio,
    File,
    FileBinary,
}

impl Kind {
    /// The packet type and the associated data that ties the ciphertext to it.
    fn labels(self) -> (&'static str, &'static [u8]) {
        match self {
            Kind::Message => ("msg", b"wire-v1-message"),
            Kind::Control => ("control", b"wire-v1-control"),
            Kind::Image => ("image", b"wire-v1-image"),
            Kind::Voice => ("voice", b"wire-v1-voice"),
            Kind::Audio => ("audio", b"wire-v1-audio"),
            Kind::File => ("file_relay", b"wire-v1-file-relay"),
            Kind::FileBinary => ("file_bin", b"wire-v1-file-bin"),
        }
    }

    fn from_type(name: &str) -> Option<Kind> {
        use Kind::*;
        [Message, Control, Image, Voice, Audio, File].into_iter().find(|kind| kind.labels().0 == name)
    }
}

/// A decrypted frame.
#[derive(Debug)]
pub struct Opened {
    pub kind: Kind,
    pub plain: Vec<u8>,
    /// Outside the encryption in this protocol version: identifies, proves nothing.
    pub id: Option<String>,
    pub reply_to: Option<String>,
}

impl Opened {
    pub fn json(&self) -> Result<Value> {
        Ok(serde_json::from_slice(&self.plain)?)
    }

    /// Header and data of a binary file chunk.
    pub fn file_chunk(&self) -> Result<(Value, &[u8])> {
        let bad = || Error::Invalid("invalid file chunk");
        let (size, rest) = self.plain.split_first_chunk::<2>().ok_or_else(bad)?;
        let (header, chunk) = rest.split_at_checked(u16::from_be_bytes(*size).into()).ok_or_else(bad)?;
        Ok((serde_json::from_slice(header)?, chunk))
    }
}

/// Nonces of this session, received and sent. Refusing our own stops a frame from being
/// reflected back to us, because both directions share one key.
#[derive(Default)]
struct NonceWindow {
    known: HashSet<[u8; 12]>,
    received: VecDeque<[u8; 12]>,
    sent: VecDeque<[u8; 12]>,
}

impl NonceWindow {
    fn add(&mut self, nonce: [u8; 12], sent: bool) {
        let order = if sent { &mut self.sent } else { &mut self.received };
        order.push_back(nonce);
        let expired = (order.len() > REPLAY_WINDOW).then(|| order.pop_front()).flatten();
        if let Some(old) = expired {
            self.known.remove(&old);
        }
        self.known.insert(nonce);
    }
}

/// One authenticated, forward-secret connection to one person.
pub struct Session {
    cipher: Aes256Gcm,
    check: [u8; 32],
    peer_name: String,
    peer_public: Key,
    peer_sign_public: Key,
    caps: HashSet<String>,
    nonces: NonceWindow,
}

impl Session {
    pub fn peer_name(&self) -> &str {
        &self.peer_name
    }

    pub fn peer_public(&self) -> &Key {
        &self.peer_public
    }

    pub fn peer_sign_public(&self) -> &Key {
        &self.peer_sign_public
    }

    pub fn has_cap(&self, cap: &str) -> bool {
        self.caps.contains(cap)
    }

    /// Compares by hash, so tests never need the key itself.
    #[doc(hidden)]
    pub fn has_key(&self, key: &Key) -> bool {
        self.check[..] == Sha256::digest(key)[..]
    }

    fn encrypt(&mut self, kind: Kind, plain: &[u8]) -> Result<([u8; 12], Vec<u8>)> {
        let nonce = crypto::random::<12>()?;
        let payload = Payload { msg: plain, aad: kind.labels().1 };
        let data =
            self.cipher.encrypt(&Nonce::from(nonce), payload).map_err(|_| Error::Invalid("encryption failed"))?;
        self.nonces.add(nonce, true);
        Ok((nonce, data))
    }

    pub fn seal(&mut self, kind: Kind, plain: &[u8]) -> Result<Vec<u8>> {
        let (nonce, data) = self.encrypt(kind, plain)?;
        frame::encode_json(&json!({"type": kind.labels().0, "nonce": b64(&nonce), "data": b64(&data)}))
    }

    /// The same without the length in front, for a channel that keeps messages apart.
    pub fn seal_datagram(&mut self, kind: Kind, plain: &[u8]) -> Result<Vec<u8>> {
        let mut data = self.seal(kind, plain)?;
        data.drain(..4);
        Ok(data)
    }

    /// From the voice channel. Only sound may come that way.
    pub fn open_datagram(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        let packet: Value = serde_json::from_slice(data)?;
        if packet["type"] != Kind::Audio.labels().0 {
            return Err(Error::Invalid("unknown packet type"));
        }
        Ok(self.open(&Frame::Json(packet))?.plain)
    }

    pub fn seal_json(&mut self, kind: Kind, value: &Value) -> Result<Vec<u8>> {
        self.seal(kind, value.to_string().as_bytes())
    }

    pub fn seal_message(&mut self, text: &str, id: &str, reply_to: Option<&str>) -> Result<Vec<u8>> {
        if text.is_empty() {
            return Err(Error::Invalid("message cannot be empty"));
        }
        if text.chars().count() > MAX_MESSAGE_CHARS {
            return Err(Error::Invalid("message is too long (32000 character maximum)"));
        }
        let (nonce, data) = self.encrypt(Kind::Message, text.as_bytes())?;
        frame::encode_json(
            &json!({"type": "msg", "id": id, "reply_to": reply_to, "nonce": b64(&nonce), "data": b64(&data)}),
        )
    }

    pub fn seal_file_chunk(&mut self, id: &str, offset: u64, chunk: &[u8]) -> Result<Vec<u8>> {
        let mut header =
            json!({"kind": "chunk", "id": id, "offset": offset, "sha256": hex::encode(Sha256::digest(chunk))});
        if !self.has_cap("file-bin") {
            header["data"] = b64(chunk).into();
            return self.seal_json(Kind::File, &header);
        }
        let header = header.to_string();
        let plain = [&(header.len() as u16).to_be_bytes(), header.as_bytes(), chunk].concat();
        let (nonce, data) = self.encrypt(Kind::FileBinary, &plain)?;
        frame::encode_binary(&[&nonce[..], &data].concat())
    }

    /// Decrypts a frame, or fails without changing the session. A failure concerns only this
    /// frame: callers drop it and keep the connection, as the Python client does.
    pub fn open(&mut self, frame: &Frame) -> Result<Opened> {
        let (kind, nonce, data, id, reply_to) = match frame {
            Frame::Binary(body) => {
                let (nonce, data) = body.split_first_chunk::<12>().ok_or(Error::Invalid("invalid packet size"))?;
                (Kind::FileBinary, *nonce, data.to_vec(), None, None)
            }
            Frame::Json(packet) => {
                let kind =
                    packet["type"].as_str().and_then(Kind::from_type).ok_or(Error::Invalid("unknown packet type"))?;
                let field = |name: &str| packet[name].as_str().ok_or(Error::Invalid("incomplete packet"));
                let id = |name: &str| packet[name].as_str().filter(|id| valid_id(id)).map(str::to_owned);
                (kind, unb64_array(field("nonce")?)?, unb64(field("data")?)?, id("id"), id("reply_to"))
            }
        };
        if self.nonces.known.contains(&nonce) {
            return Err(Error::Invalid("repeated packet"));
        }
        let payload = Payload { msg: &data, aad: kind.labels().1 };
        let plain = self
            .cipher
            .decrypt(&Nonce::from(nonce), payload)
            .map_err(|_| Error::Invalid("packet failed authentication"))?;
        self.nonces.add(nonce, false);
        Ok(Opened { kind, plain, id, reply_to })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Decoder;

    const NOW: i64 = 1_900_000_000;

    fn user(name: &str, seed: u8) -> Identity {
        Identity::from_keys(name, [seed; 32], [seed + 100; 32])
    }

    fn pair() -> (Session, Session) {
        let (a, b) = (user("alice", 1), user("bob", 2));
        let (ha, hb) = (Handshake::start(&a, NOW).unwrap(), Handshake::start(&b, NOW + 5).unwrap());
        let (hello_a, hello_b) = (ha.hello().clone(), hb.hello().clone());
        (ha.finish(&a, &hello_b, "BOB", NOW).unwrap(), hb.finish(&b, &hello_a, "alice", NOW).unwrap())
    }

    fn frame(wire: &[u8]) -> Frame {
        let mut decoder = Decoder::default();
        decoder.push(wire);
        decoder.next().unwrap().unwrap()
    }

    #[test]
    fn a_message_crosses_and_cannot_be_replayed_or_reflected() {
        let (mut a, mut b) = pair();
        let sent = frame(&a.seal_message("hi", &"a".repeat(32), None).unwrap());
        assert_eq!(b.open(&sent).unwrap().plain, b"hi");
        assert!(b.open(&sent).is_err(), "replay");
        assert!(a.open(&sent).is_err(), "reflection");
    }

    #[test]
    fn a_frame_cannot_change_its_type() {
        let (mut a, mut b) = pair();
        let Frame::Json(mut packet) = frame(&a.seal(Kind::Control, b"{}").unwrap()) else { panic!() };
        packet["type"] = "voice".into();
        assert!(b.open(&Frame::Json(packet.clone())).is_err());
        packet["type"] = "control".into();
        assert!(b.open(&Frame::Json(packet)).is_ok(), "a failed frame must not use up the nonce");
    }

    #[test]
    fn only_sound_comes_through_the_voice_channel() {
        let (mut a, mut b) = pair();
        let sound = a.seal_datagram(Kind::Audio, b"sound").unwrap();
        assert_eq!(b.open_datagram(&sound).unwrap(), b"sound");
        assert!(b.open_datagram(&sound).is_err(), "replay");
        let control = a.seal_datagram(Kind::Control, b"{}").unwrap();
        assert!(b.open_datagram(&control).is_err());
        assert!(b.open_datagram(b"{").is_err());
    }

    #[test]
    fn odd_nonce_encodings_are_refused() {
        let (mut a, mut b) = pair();
        let Frame::Json(packet) = frame(&a.seal(Kind::Control, b"{}").unwrap()) else { panic!() };
        let nonce = packet["nonce"].as_str().unwrap().to_owned();
        for variant in [format!("{nonce}="), format!(" {nonce}"), format!("{nonce}\n"), nonce[..15].to_owned()] {
            let mut changed = packet.clone();
            changed["nonce"] = variant.into();
            assert!(b.open(&Frame::Json(changed)).is_err());
        }
    }

    #[test]
    fn bad_hellos_are_refused() {
        let (a, b) = (user("alice", 1), user("bob", 2));
        let good = Handshake::start(&b, NOW).unwrap().hello().clone();
        let finish = |hello: &Hello, expected: &str, now: i64| {
            Handshake::start(&a, NOW).unwrap().finish(&a, hello, expected, now)
        };
        assert!(finish(&good, "bob", NOW + 120).is_ok());
        assert!(finish(&good, "bob", NOW + 121).is_err(), "old");
        assert!(finish(&good, "bob", i64::MIN).is_err(), "no overflow");
        assert!(finish(&good, "carol", NOW).is_err(), "other name");
        let changed = |edit: fn(&mut Hello)| {
            let mut hello = good.clone();
            edit(&mut hello);
            finish(&hello, "bob", NOW).is_err()
        };
        assert!(changed(|h| h.ephemeral = b64(&[9; 32])), "swapped ephemeral");
        assert!(changed(|h| h.ephemeral.clear()), "downgrade");
        assert!(changed(|h| h.public = b64(&[9; 32])), "swapped identity");
        assert!(changed(|h| h.timestamp += 1), "changed time");
        assert!(!changed(|h| h.caps = json!("nonsense")), "caps are optional");
    }

    #[test]
    fn the_replay_window_is_bounded() {
        let mut window = NonceWindow::default();
        for i in 0..10_000u32 {
            let mut nonce = [0; 12];
            nonce[..4].copy_from_slice(&i.to_be_bytes());
            window.add(nonce, i % 2 == 0);
        }
        assert_eq!(window.known.len(), 2 * REPLAY_WINDOW);
    }

    #[test]
    fn file_chunks_fall_back_to_json_for_old_peers() {
        let (mut a, mut b) = pair();
        assert!(matches!(frame(&a.seal_file_chunk("x", 0, b"abc").unwrap()), Frame::Binary(_)));
        a.caps.clear();
        let opened = b.open(&frame(&a.seal_file_chunk("x", 5, b"abc").unwrap())).unwrap();
        assert_eq!(opened.json().unwrap()["data"], "YWJj");
    }
}
