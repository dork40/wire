//! What happens inside an open room, without any I/O except the history file.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};

use crate::frame::Frame;
use crate::session::{Kind, Opened, Session};
use crate::share::ShareSignal;
use crate::store::{History, Record, find_message};
use crate::transfer::{Outcome, Prepared, TransferEvent, Transfers, What};
use crate::voice::VoiceSignal;
use crate::{Error, MAX_MESSAGE_CHARS, Result, new_id, valid_id};

#[derive(Debug, PartialEq)]
pub enum RoomEvent {
    Message {
        id: String,
        text: String,
        reply_to: Option<String>,
    },
    Edited {
        id: String,
        text: String,
    },
    Deleted {
        id: String,
    },
    Reacted {
        id: String,
        reaction: String,
    },
    /// The peer has shown our message.
    Read {
        id: String,
    },
    Typing,
    /// Not checked here: whether we share this group, and whether the message is new.
    GroupMessage {
        group: String,
        id: String,
        text: String,
    },
    /// About a screen or camera share.
    Share(ShareSignal),
    /// About a voice call.
    Voice(VoiceSignal),
    /// The voice of a call, for `wire-voice`.
    Audio(Vec<u8>),
    /// About a file or an image.
    Transfer(TransferEvent),
    /// The peer tried something this client does not understand; it was declined.
    Declined(&'static str),
}

/// Result of one incoming frame.
#[derive(Default)]
pub struct Received {
    pub event: Option<RoomEvent>,
    /// Bytes to send back, already encrypted and framed.
    pub reply: Option<Vec<u8>>,
}

/// What the user wants with files.
pub enum TransferOrder {
    Offer(Prepared),
    Answer { code: String, what: What, accept: bool },
    Resume { code: String },
}

/// What the user wants with messages. A `code` is the beginning of an id.
#[derive(Clone, Debug)]
pub enum MessageOrder {
    Send { text: String, reply_to: Option<String> },
    Edit { code: String, text: String },
    Delete { code: String },
    React { code: String, reaction: String },
    Typing,
}

/// Shared with the next room with the same person, so that interrupted files can go on.
pub type SharedTransfers = Arc<Mutex<Transfers>>;

pub struct Room {
    transfers: SharedTransfers,
    me: String,
    session: Session,
    history: History,
}

impl Room {
    pub fn new(me: &str, session: Session, history: History, transfers: SharedTransfers) -> Room {
        Room { transfers, me: me.to_owned(), session, history }
    }

    fn transfers(&self) -> MutexGuard<'_, Transfers> {
        self.transfers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the bytes to send.
    pub fn transfer(&mut self, order: TransferOrder) -> Result<Vec<u8>> {
        let frame = match order {
            TransferOrder::Offer(prepared) => self.transfers().offer(prepared),
            TransferOrder::Answer { code, what, accept } => self.transfers().answer(&code, what, accept),
            TransferOrder::Resume { code } => self.transfers().resume(&code),
        }?;
        frame.seal(&mut self.session)
    }

    pub fn sending(&self) -> bool {
        self.transfers().sending()
    }

    /// The next piece of a file that is being sent.
    pub fn next_piece(&mut self) -> Result<Received> {
        let outcome = self.transfers().next_piece();
        self.outcome(outcome)
    }

    pub fn disconnected(&mut self) -> Vec<RoomEvent> {
        self.transfers().disconnected().into_iter().map(RoomEvent::Transfer).collect()
    }

    fn outcome(&mut self, (event, frame): Outcome) -> Result<Received> {
        let reply = frame.map(|frame| frame.seal(&mut self.session)).transpose()?;
        Ok(Received { event: event.map(RoomEvent::Transfer), reply })
    }

    pub fn peer_name(&self) -> &str {
        self.session.peer_name()
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// See `History::undelivered`.
    pub fn undelivered(&mut self, ids: &[String]) -> Result<usize> {
        self.history.undelivered(ids)
    }

    pub fn history(&self) -> &[Record] {
        self.history.records()
    }

    /// Encrypts and records a message. Returns its id and the bytes to send.
    pub fn send(&mut self, text: &str, reply_to: Option<&str>) -> Result<(String, Vec<u8>)> {
        let id = new_id()?;
        let wire = self.session.seal_message(text, &id, reply_to)?;
        self.history.add(Record::new(id.clone(), &self.me, text, reply_to.map(str::to_owned)))?;
        Ok((id, wire))
    }

    /// Returns the bytes to send, and what to tell the user about it.
    pub fn order(&mut self, order: MessageOrder) -> Result<(Vec<u8>, Option<String>)> {
        let find = |room: &Room, code: &str, own: bool| {
            let from = own.then_some(room.me.as_str());
            find_message(room.history.records(), code, from).map(|record| (record.id.clone(), record.deleted))
        };
        let (control, done) = match order {
            MessageOrder::Typing => (json!({"kind": "typing"}), None),
            MessageOrder::Send { text, reply_to } => {
                let reply_to = reply_to.map(|code| find(self, &code, false)).transpose()?.map(|(id, _)| id);
                return Ok((self.send(&text, reply_to.as_deref())?.1, None));
            }
            MessageOrder::Edit { code, text } => {
                check_text(&text)?;
                let (id, deleted) = find(self, &code, true)?;
                if deleted {
                    return Err(Error::Invalid("cannot edit a deleted message"));
                }
                self.history.update(&id, |record| {
                    (record.text, record.edited) = (text.clone(), true);
                    true
                })?;
                let done = format!("edited message {}", start(&id));
                (json!({"kind": "message_edit", "id": id, "text": text}), Some(done))
            }
            MessageOrder::Delete { code } => {
                let (id, _) = find(self, &code, true)?;
                self.history.update(&id, |record| {
                    record.text.clear();
                    record.deleted = true;
                    true
                })?;
                let done = format!("deleted message {}", start(&id));
                (json!({"kind": "message_delete", "id": id}), Some(done))
            }
            MessageOrder::React { code, reaction } => {
                if !valid_reaction(&reaction) {
                    return Err(Error::Invalid("reaction must be 1-24 characters"));
                }
                let (id, _) = find(self, &code, false)?;
                self.history.update(&id, |record| {
                    react(record, &self.me, &reaction);
                    true
                })?;
                (json!({"kind": "message_react", "id": id, "reaction": reaction}), None)
            }
        };
        Ok((self.control_frame(&control)?, done))
    }

    /// Encrypts something that is not part of this conversation's history.
    pub fn control_frame(&mut self, control: &Value) -> Result<Vec<u8>> {
        self.session.seal_json(Kind::Control, control)
    }

    pub fn voice_frame(&mut self, signal: &VoiceSignal) -> Result<Vec<u8>> {
        self.session.seal_json(Kind::Voice, &signal.to_frame())
    }

    /// `datagram` when it goes through the voice channel.
    pub fn audio_frame(&mut self, sound: &[u8], datagram: bool) -> Result<Vec<u8>> {
        if datagram { self.session.seal_datagram(Kind::Audio, sound) } else { self.session.seal(Kind::Audio, sound) }
    }

    pub fn receive_datagram(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.session.open_datagram(data)
    }

    /// An error means the frame was dropped (or the history could not be saved); the room stays usable.
    pub fn receive(&mut self, frame: &Frame) -> Result<Received> {
        let opened = self.session.open(frame)?;
        match opened.kind {
            Kind::Message => self.message(opened),
            Kind::Control => self.control(&opened.json()?),
            Kind::Image | Kind::File => {
                let frame = opened.json()?;
                let outcome = self.transfers().received(opened.kind, &frame, None);
                self.outcome(outcome)
            }
            Kind::FileBinary => {
                let (frame, data) = opened.file_chunk()?;
                let outcome = if frame["kind"] == "chunk" {
                    self.transfers().received(Kind::File, &frame, Some(data))
                } else {
                    (None, None)
                };
                self.outcome(outcome)
            }
            Kind::Voice => {
                Ok(Received { event: VoiceSignal::read(&opened.json()?).map(RoomEvent::Voice), reply: None })
            }
            Kind::Audio => Ok(Received { event: Some(RoomEvent::Audio(opened.plain)), reply: None }),
        }
    }

    fn message(&mut self, opened: Opened) -> Result<Received> {
        let Ok(text) = String::from_utf8(opened.plain) else { return Ok(Received::default()) };
        if text.chars().count() > MAX_MESSAGE_CHARS {
            return Ok(Received::default());
        }
        let id = opened.id.map_or_else(new_id, Ok)?;
        let peer = self.session.peer_name().to_owned();
        let known = self.history.records().iter().find(|record| record.id == id).map(|record| record.from == peer);
        if known == Some(false) {
            return Ok(Received::default());
        }
        let event = if known.is_none() {
            self.history.add(Record::new(id.clone(), &peer, &text, opened.reply_to.clone()))?;
            Some(RoomEvent::Message { id: id.clone(), text, reply_to: opened.reply_to })
        } else {
            None // Sent again because our receipt was lost: confirm, but do not show it twice.
        };
        let reply = self.session.seal_json(Kind::Control, &json!({"kind": "message_read", "id": id}))?;
        Ok(Received { event, reply: Some(reply) })
    }

    fn control(&mut self, control: &Value) -> Result<Received> {
        let peer = self.session.peer_name().to_owned();
        let text = |name: &str| control[name].as_str().unwrap_or_default().to_owned();
        let id = text("id");
        // Very old records have no id. Nobody may change them all by naming none.
        let id_is_good = valid_id(&id);
        let event = match control["kind"].as_str().unwrap_or_default() {
            "typing" => Some(RoomEvent::Typing),
            "group_message" if id_is_good && text("text").chars().count() <= MAX_MESSAGE_CHARS => {
                Some(RoomEvent::GroupMessage { group: text("group"), id, text: text("text") })
            }
            kind @ ("message_read" | "message_delivered") if id_is_good => {
                let read = kind == "message_read";
                let changed = self.history.update(&id, |record| {
                    let news = record.from == self.me && (!record.delivered || (read && !record.read));
                    if news {
                        record.delivered = true;
                        record.read |= read;
                        record.undelivered = false;
                    }
                    news
                })?;
                (changed && read).then_some(RoomEvent::Read { id })
            }
            "message_edit" if id_is_good && control["text"].is_string() => {
                let text = text("text");
                let allowed = text.chars().count() <= MAX_MESSAGE_CHARS;
                let changed = self.history.update(&id, |record| {
                    let own = allowed && record.from == peer;
                    if own {
                        record.text = text.clone();
                        record.edited = true;
                    }
                    own
                })?;
                changed.then_some(RoomEvent::Edited { id, text })
            }
            "message_delete" if id_is_good => {
                let changed = self.history.update(&id, |record| {
                    let own = record.from == peer;
                    if own {
                        record.text.clear();
                        record.deleted = true;
                    }
                    own
                })?;
                changed.then_some(RoomEvent::Deleted { id })
            }
            "message_react" if id_is_good => {
                let reaction = text("reaction");
                let changed = valid_reaction(&reaction)
                    && self.history.update(&id, |record| {
                        react(record, &peer, &reaction);
                        true
                    })?;
                changed.then_some(RoomEvent::Reacted { id, reaction })
            }
            "file_offer"
            | "file_relay_accept"
            | "file_relay_decline"
            | "file_relay_complete"
            | "file_relay_abort"
            | "image_abort" => {
                let outcome = self.transfers().control(control);
                return self.outcome(outcome);
            }
            "webrtc_offer" | "webrtc_answer" | "webrtc_stop" | "webrtc_decline"
                if let Some(signal) = ShareSignal::read(control) =>
            {
                Some(RoomEvent::Share(signal))
            }
            // One that makes no sense.
            "webrtc_offer" => return self.decline(Kind::Control, "webrtc_decline", &control["id"], "screen share"),
            _ => None,
        };
        Ok(Received { event, reply: None })
    }

    fn decline(&mut self, channel: Kind, kind: &str, id: &Value, what: &'static str) -> Result<Received> {
        let answer = match id.as_str() {
            Some(id) if valid_id(id) => json!({"kind": kind, "id": id}),
            _ => return Ok(Received::default()),
        };
        let reply = self.session.seal_json(channel, &answer)?;
        Ok(Received { event: Some(RoomEvent::Declined(what)), reply: Some(reply) })
    }
}

fn check_text(text: &str) -> Result<()> {
    if text.is_empty() {
        return Err(Error::Invalid("message cannot be empty"));
    }
    if text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(Error::Invalid("message is too long (32000 character maximum)"));
    }
    Ok(())
}

/// Enough of an id for people. One from a damaged file may be shorter.
fn start(id: &str) -> &str {
    id.get(..6).unwrap_or(id)
}

fn valid_reaction(reaction: &str) -> bool {
    (1..=24).contains(&reaction.chars().count())
}

/// One reaction per person.
fn react(record: &mut Record, from: &str, reaction: &str) {
    let mine = format!("{from}:");
    record.reactions.retain(|old| !old.as_str().is_some_and(|old| old.starts_with(&mine)));
    record.reactions.push(format!("{mine}{reaction}").into());
}

#[cfg(test)]
mod tests {
    use std::fs;

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::crypto::Vault;
    use crate::frame::Decoder;
    use crate::identity::Identity;
    use crate::session::Handshake;
    use crate::store::DataDir;

    fn rooms(folder: &std::path::Path) -> (Room, Room) {
        let (a, b) = (Identity::from_keys("alice", [1; 32], [2; 32]), Identity::from_keys("bob", [3; 32], [4; 32]));
        let (ha, hb) = (Handshake::start(&a, 1000).unwrap(), Handshake::start(&b, 1000).unwrap());
        let (hello_a, hello_b) = (ha.hello().clone(), hb.hello().clone());
        let (data, vault) = (DataDir::new(folder), Vault::new(&[9; 32]));
        let transfers = |name: &str| Arc::new(Mutex::new(Transfers::new(folder.join("downloads").join(name))));
        (
            Room::new(
                "alice",
                ha.finish(&a, &hello_b, "bob", 1000).unwrap(),
                data.history("alice", "bob", &vault).unwrap(),
                transfers("alice"),
            ),
            Room::new(
                "bob",
                hb.finish(&b, &hello_a, "alice", 1000).unwrap(),
                data.history("bob", "alice", &vault).unwrap(),
                transfers("bob"),
            ),
        )
    }

    fn deliver(to: &mut Room, wire: &[u8]) -> Received {
        let mut decoder = Decoder::default();
        decoder.push(wire);
        to.receive(&decoder.next().unwrap().unwrap()).unwrap()
    }

    fn frame_of(wire: &[u8]) -> Frame {
        let mut decoder = Decoder::default();
        decoder.push(wire);
        decoder.next().unwrap().unwrap()
    }

    #[test]
    fn a_message_is_recorded_on_both_sides_and_marked_read() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let (id, wire) = a.send("hello ✓", None).unwrap();
        let received = deliver(&mut b, &wire);
        assert_eq!(received.event, Some(RoomEvent::Message { id: id.clone(), text: "hello ✓".into(), reply_to: None }));
        assert_eq!(b.history()[0].from, "alice");
        assert!(!a.history()[0].read);
        let receipt = deliver(&mut a, &received.reply.unwrap());
        assert_eq!(receipt.event, Some(RoomEvent::Read { id }));
        assert!(a.history()[0].read && a.history()[0].delivered);
    }

    #[test]
    fn only_what_was_not_confirmed_is_marked_as_not_delivered() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let (read, wire) = a.send("read", None).unwrap();
        let receipt = deliver(&mut b, &wire).reply.unwrap();
        deliver(&mut a, &receipt);
        let (lost, late) = a.send("lost", None).unwrap();
        assert_eq!(a.undelivered(&[read, lost]).unwrap(), 1);
        assert_eq!(a.history().iter().map(|record| record.undelivered).collect::<Vec<_>>(), [false, true]);
        // It arrives after all.
        let receipt = deliver(&mut b, &late).reply.unwrap();
        deliver(&mut a, &receipt);
        assert!(!a.history()[1].undelivered && a.history()[1].read);
    }

    #[test]
    fn a_resent_message_is_confirmed_again_but_shown_once() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let id = "e".repeat(32);
        let first = a.session.seal_message("once", &id, None).unwrap();
        let again = a.session.seal_message("once", &id, None).unwrap();
        assert!(deliver(&mut b, &first).event.is_some());
        let second = deliver(&mut b, &again);
        assert_eq!((second.event, second.reply.is_some(), b.history().len()), (None, true, 1));
        // An id of our own message is not a resend; it must not be confirmed or stored.
        let (own, _) = b.send("mine", None).unwrap();
        let forged = deliver(&mut b, &a.session.seal_message("forged", &own, None).unwrap());
        assert_eq!((forged.event, forged.reply, b.history().len()), (None, None, 2));
    }

    #[test]
    fn only_the_author_can_edit_or_delete() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let (id, wire) = a.send("mine", None).unwrap();
        deliver(&mut b, &wire);
        let control = |room: &mut Room, value: Value| room.session.seal_json(Kind::Control, &value).unwrap();
        let forged = control(&mut b, json!({"kind": "message_edit", "id": id, "text": "forged"}));
        assert_eq!(deliver(&mut a, &forged).event, None);
        assert_eq!(a.history()[0].text, "mine");
        let edit = control(&mut a, json!({"kind": "message_edit", "id": id, "text": "better"}));
        assert!(matches!(deliver(&mut b, &edit).event, Some(RoomEvent::Edited { .. })));
        for reaction in ["+1", "ok"] {
            let react = control(&mut a, json!({"kind": "message_react", "id": id, "reaction": reaction}));
            deliver(&mut b, &react);
        }
        assert_eq!(b.history()[0].reactions, [json!("alice:ok")], "one reaction per person");
        let delete = control(&mut a, json!({"kind": "message_delete", "id": id}));
        deliver(&mut b, &delete);
        assert!(b.history()[0].deleted && b.history()[0].text.is_empty());
    }

    #[test]
    fn messages_are_answered_changed_and_taken_back_by_their_code() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let text = |text: &str| text.to_owned();
        let (id, wire) = a.send("first", None).unwrap();
        deliver(&mut b, &wire);
        let code = id[..6].to_uppercase();
        let (wire, _) = b.order(MessageOrder::Send { text: text("answer"), reply_to: Some(code.clone()) }).unwrap();
        let Some(RoomEvent::Message { reply_to, .. }) = deliver(&mut a, &wire).event else { panic!() };
        assert_eq!(reply_to, Some(id.clone()));
        let (wire, _) = b.order(MessageOrder::React { code: code.clone(), reaction: text("👍") }).unwrap();
        assert!(matches!(deliver(&mut a, &wire).event, Some(RoomEvent::Reacted { .. })));
        assert_eq!(
            (&a.history()[0].reactions, &b.history()[0].reactions),
            (&vec![json!("bob:👍")], &vec![json!("bob:👍")])
        );
        // Only the author can change it.
        assert!(b.order(MessageOrder::Edit { code: code.clone(), text: text("forged") }).is_err());
        assert!(b.order(MessageOrder::Delete { code: code.clone() }).is_err());
        let (wire, done) = a.order(MessageOrder::Edit { code: code.clone(), text: text("better") }).unwrap();
        assert_eq!(done, Some(format!("edited message {}", &id[..6])));
        deliver(&mut b, &wire);
        assert_eq!((a.history()[0].text.as_str(), b.history()[0].text.as_str()), ("better", "better"));
        let (wire, _) = a.order(MessageOrder::Delete { code: code.clone() }).unwrap();
        deliver(&mut b, &wire);
        assert!(a.history()[0].deleted && b.history()[0].deleted && b.history()[0].text.is_empty());
        assert!(a.order(MessageOrder::Edit { code, text: text("again") }).is_err(), "it is gone");
        let (wire, _) = a.order(MessageOrder::Typing).unwrap();
        assert_eq!(deliver(&mut b, &wire).event, Some(RoomEvent::Typing));
    }

    #[test]
    fn a_change_without_a_real_id_changes_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        b.history.add(Record::new(String::new(), "alice", "from a very old Wire", None)).unwrap();
        for id in [json!(""), json!("é"), json!(5), json!(null)] {
            for kind in ["message_react", "message_edit", "message_delete", "message_read"] {
                let change = json!({"kind": kind, "id": id, "reaction": "x", "text": "x"});
                let wire = a.session.seal_json(Kind::Control, &change).unwrap();
                assert_eq!(deliver(&mut b, &wire).event, None, "{change}");
            }
        }
        assert_eq!(b.history()[0].text, "from a very old Wire");
    }

    #[test]
    fn offers_we_cannot_handle_are_declined() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let id = "a".repeat(32);
        let offer = json!({"kind": "webrtc_offer", "id": id, "offer": {}});
        let received = deliver(&mut b, &a.session.seal_json(Kind::Control, &offer).unwrap());
        assert!(matches!(received.event, Some(RoomEvent::Declined(_))));
        let mut decoder = Decoder::default();
        decoder.push(&received.reply.unwrap());
        let answer = a.session.open(&decoder.next().unwrap().unwrap()).unwrap().json().unwrap();
        assert_eq!(answer, json!({"kind": "webrtc_decline", "id": id}));
    }

    /// Everything a client that was changed on purpose can say about a file.
    #[test]
    fn a_hostile_sender_writes_nowhere_else() {
        let folder = tempfile::tempdir().unwrap();
        let (mut a, mut b) = rooms(folder.path());
        let files = folder.path().join("downloads/bob/Files");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("mine.txt"), "mine").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.path().join("outside"), files.join("link.txt")).unwrap();
        let hash = hex::encode(Sha256::digest(b"evil"));
        let names = [
            "../../../up.txt",
            "/tmp/wire-rs-evil",
            "..",
            ".",
            "/",
            "mine.txt",
            "link.txt",
            "NUL",
            "a/../../b",
            "x\0y",
            "~/.ssh/id",
            "-rf",
        ];
        for (number, name) in names.iter().enumerate() {
            let id = format!("{number:032x}");
            let offer = json!({"kind": "file_offer", "offer": {"id": id, "name": name, "size": 4, "sha256": hash}});
            assert!(deliver(&mut b, &a.session.seal_json(Kind::Control, &offer).unwrap()).event.is_some(), "{name:?}");
            b.transfer(TransferOrder::Answer { code: id.clone(), what: What::File, accept: true }).unwrap();
            let start = json!({"kind": "start", "id": id, "name": name, "size": 4, "sha256": hash, "offset": 0});
            deliver(&mut b, &a.session.seal_json(Kind::File, &start).unwrap());
            deliver(&mut b, &a.session.seal_file_chunk(&id, 0, b"evil").unwrap());
            let end = a.session.seal_json(Kind::File, &json!({"kind": "end", "id": id, "size": 4})).unwrap();
            let Some(RoomEvent::Transfer(TransferEvent::Received { path, .. })) = deliver(&mut b, &end).event else {
                panic!("{name:?}")
            };
            assert_eq!(path.parent(), Some(&*files), "{name:?}");
            assert!(!path.file_name().unwrap().to_string_lossy().starts_with('.'), "{path:?}");
            assert_eq!(fs::read(&path).unwrap(), b"evil");
        }
        assert_eq!(fs::read(files.join("mine.txt")).unwrap(), b"mine");
        assert!(!folder.path().join("outside").exists());
        let already_there = if cfg!(unix) { 2 } else { 1 };
        assert_eq!(fs::read_dir(&files).unwrap().count(), names.len() + already_there);
        // Frames that make no sense are ignored, and the room goes on.
        for frame in
            [json!(null), json!([]), json!({"kind": 5}), json!({"kind": "chunk", "id": {}}), json!({"kind": "end"})]
        {
            let _ = b.receive(&frame_of(&a.session.seal_json(Kind::File, &frame).unwrap()));
            let _ = b.receive(&frame_of(&a.session.seal_json(Kind::Image, &frame).unwrap()));
        }
        let (_, hello) = a.send("still here", None).unwrap();
        assert!(deliver(&mut b, &hello).event.is_some());
    }

    use proptest::prelude::*;

    /// Values as somebody with bad intentions would choose them: often the right name, seldom the right thing.
    fn odd_value(ids: &'static [&'static str]) -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            (-2..70_000_i64).prop_map(Value::from),
            Just(json!(u64::MAX)),
            ".{0,40}".prop_map(Value::from),
            prop::sample::select(ids).prop_map(Value::from),
            Just(json!("AAAA")),
            Just(json!("ZXZpbA==")),
            Just(json!("../../x")),
            Just(json!("x".repeat(40_000))),
            Just(json!(hex::encode(Sha256::digest(b"evil")))),
        ];
        leaf.prop_recursive(2, 12, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
                prop::collection::vec((prop::sample::select(FIELDS), inner), 0..6)
                    .prop_map(|fields| fields.into_iter().map(|(name, value)| (name.to_owned(), value)).collect()),
            ]
        })
    }

    const FIELDS: &[&str] = &[
        "id",
        "kind",
        "name",
        "size",
        "sha256",
        "offset",
        "data",
        "offer",
        "answer",
        "contents",
        "text",
        "reaction",
        "sdp",
        "resolution",
        "fps",
        "bitrate",
        "source",
        "token",
        "group",
        "index",
        "caps",
        "loss",
        "jitter",
        "t",
    ];
    const KINDS: &[&str] = &[
        "typing",
        "group_message",
        "message_read",
        "message_delivered",
        "message_edit",
        "message_delete",
        "message_react",
        "file_offer",
        "file_relay_accept",
        "file_relay_decline",
        "file_relay_complete",
        "file_relay_abort",
        "image_abort",
        "webrtc_offer",
        "webrtc_answer",
        "webrtc_stop",
        "webrtc_decline",
        "offer",
        "accept",
        "decline",
        "start",
        "chunk",
        "end",
        "request",
        "ping",
        "pong",
        "stats",
        "peers",
        "",
    ];
    const IDS: &[&str] = &["11111111111111111111111111111111", "22222222222222222222222222222222", "", "é"];
    const CHANNELS: &[Kind] =
        &[Kind::Message, Kind::Control, Kind::Image, Kind::Voice, Kind::Audio, Kind::File, Kind::FileBinary];

    #[derive(Clone, Debug)]
    enum Step {
        Frame(Kind, &'static str, Vec<(&'static str, Value)>),
        Bytes(Kind, Vec<u8>),
        Chunk(&'static str, u64, Vec<u8>),
        Answer(&'static str, What, bool),
        Piece,
    }

    fn step() -> impl Strategy<Value = Step> {
        let channel = || prop::sample::select(CHANNELS);
        let fields = prop::collection::vec((prop::sample::select(FIELDS), odd_value(IDS)), 0..8);
        prop_oneof![
            6 => (channel(), prop::sample::select(KINDS), fields).prop_map(|(c, k, f)| Step::Frame(c, k, f)),
            1 => (channel(), prop::collection::vec(any::<u8>(), 0..200)).prop_map(|(c, b)| Step::Bytes(c, b)),
            2 => (prop::sample::select(IDS), prop_oneof![Just(0), 0..9_u64, any::<u64>()], prop::collection::vec(any::<u8>(), 0..9))
                .prop_map(|(id, at, data)| Step::Chunk(id, at, data)),
            2 => (prop::sample::select(IDS), prop_oneof![Just(What::File), Just(What::Image)], any::<bool>())
                .prop_map(|(id, what, yes)| Step::Answer(id, what, yes)),
            1 => Just(Step::Piece),
        ]
    }

    proptest! {
        // PROPTEST_CASES gives it more time.
        /// Whatever an authenticated peer sends: no panic, no file outside the folder, and the room still works.
        #[test]
        fn a_hostile_peer_cannot_break_the_room(steps in prop::collection::vec(step(), 1..40)) {
            let folder = tempfile::tempdir().unwrap();
            let (mut a, mut b) = rooms(folder.path());
            for step in steps {
                let wire = match step {
                    Step::Frame(channel, kind, fields) => {
                        let mut frame = json!({"kind": kind, "id": IDS[0], "name": "x", "size": 4, "offset": 0,
                                               "sha256": hex::encode(Sha256::digest(b"evil"))});
                        fields.into_iter().for_each(|(name, value)| frame[name] = value);
                        if kind == "file_offer" && frame["offer"].is_null() {
                            frame = json!({"kind": kind, "offer": frame});
                        }
                        a.session.seal_json(channel, &frame).unwrap()
                    }
                    Step::Bytes(channel, bytes) => a.session.seal(channel, &bytes).unwrap(),
                    Step::Chunk(id, at, data) => a.session.seal_file_chunk(id, at, &data).unwrap(),
                    Step::Answer(id, what, accept) => {
                        let _ = b.transfer(TransferOrder::Answer { code: id.into(), what, accept });
                        continue;
                    }
                    Step::Piece => {
                        let _ = b.next_piece();
                        continue;
                    }
                };
                let _ = b.receive(&frame_of(&wire));
            }
            for entry in fs::read_dir(folder.path()).unwrap() {
                let name = entry.unwrap().file_name();
                prop_assert!(["downloads", "history"].iter().any(|known| name == *known), "{name:?}");
            }
            let (_, hello) = a.send("still here", None).unwrap();
            let shown = matches!(deliver(&mut b, &hello).event, Some(RoomEvent::Message { .. }));
            prop_assert!(shown);
        }
    }
}
