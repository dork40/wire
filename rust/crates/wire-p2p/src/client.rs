//! A signed-in user: the directory connection, rooms and the rules for opening them.
//! Knows nothing about terminals or windows; a front end sends commands and shows events.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use wire_core::crypto::{fingerprint, safety_number};
use wire_core::directory::{Directory, DirectoryWriter, PeerIdentity, Presence, ServerPacket};
use wire_core::frame::{Decoder, Frame, encode_json};
use wire_core::identity::{Account, Unlocked};
use wire_core::room::{Room, RoomEvent};
use wire_core::session::{Handshake, Hello, Session};
use wire_core::store::{DataDir, Record};
use wire_core::{Error, Result, new_id};

use crate::link::{self, Connecting, Link, PendingOffer};

const CONNECT_LIMIT: Duration = Duration::from_secs(45);
const HELLO_LIMIT: Duration = Duration::from_secs(20);
const FIRST_REPEAT: Duration = Duration::from_millis(1500);
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENCE_LIMIT: Duration = Duration::from_secs(75);
const RETRY_DELAYS: [u64; 6] = [1, 2, 4, 8, 15, 30];

#[derive(Debug)]
pub enum ClientEvent {
    Online {
        version: String,
    },
    Offline {
        reason: String,
    },
    RoomRequest {
        from: String,
    },
    Friends {
        users: Vec<Presence>,
        requests: Vec<String>,
    },
    FriendRequest {
        from: String,
    },
    FriendAdded {
        name: String,
    },
    RoomOpen {
        peer: String,
        fingerprint: String,
        safety_number: String,
        history: Vec<Record>,
    },
    RoomClosed {
        peer: String,
    },
    Room {
        peer: String,
        event: RoomEvent,
    },
    /// Something the user should read, already in plain words.
    Notice(String),
}

#[derive(Debug)]
enum Command {
    Directory(Value),
    Accept(String),
    Say { peer: String, text: String },
    Close(String),
}

/// Handle for a front end. Dropping it signs out.
#[derive(Clone)]
pub struct Client(mpsc::Sender<Command>);

impl Client {
    /// Logs in to the directory. Later drops are repaired in the background.
    pub async fn start(
        data: DataDir,
        host: &str,
        port: u16,
        account: &Account,
        me: Unlocked,
    ) -> Result<(Client, mpsc::Receiver<ClientEvent>)> {
        let backup = account.backup_packet(&me)?;
        let server = Arc::new(Server { data, host: host.to_owned(), port, me });
        let directory = Directory::login(&server.data, host, port, &server.me.identity).await?;
        let (commands, from_user) = mpsc::channel(32);
        let (events, to_user) = mpsc::channel(256);
        let (internal, from_tasks) = mpsc::channel(256);
        let state = State {
            server,
            backup,
            events,
            internal,
            online: None,
            logins: 0,
            requests: HashMap::new(),
            expected: HashMap::new(),
            offers: HashMap::new(),
            rooms: HashMap::new(),
            rooms_opened: 0,
        };
        tokio::spawn(state.run(directory, from_user, from_tasks));
        Ok((Client(commands), to_user))
    }

    async fn command(&self, command: Command) -> Result<()> {
        self.0.send(command).await.map_err(|_| Error::Closed)
    }

    pub async fn friends(&self) -> Result<()> {
        self.command(Command::Directory(json!({"type": "friends_list"}))).await
    }

    pub async fn add_friend(&self, name: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "friend_request", "to": name}))).await
    }

    pub async fn answer_friend(&self, name: &str, accept: bool) -> Result<()> {
        let kind = if accept { "friend_accept" } else { "friend_decline" };
        self.command(Command::Directory(json!({"type": kind, "from": name}))).await
    }

    pub async fn remove_friend(&self, name: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "friend_remove", "name": name}))).await
    }

    /// Asks someone to open a room.
    pub async fn open(&self, name: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "open", "to": name}))).await
    }

    pub async fn accept(&self, name: &str) -> Result<()> {
        self.command(Command::Accept(name.to_owned())).await
    }

    pub async fn say(&self, peer: &str, text: &str) -> Result<()> {
        self.command(Command::Say { peer: peer.to_owned(), text: text.to_owned() }).await
    }

    pub async fn close(&self, peer: &str) -> Result<()> {
        self.command(Command::Close(peer.to_owned())).await
    }
}

/// What the background tasks need to know about us.
struct Server {
    data: DataDir,
    host: String,
    port: u16,
    me: Unlocked,
}

impl Server {
    fn my_name(&self) -> &str {
        self.me.identity.name()
    }
}

struct Online {
    writer: DirectoryWriter,
    key: [u8; 32],
    login: u64,
    heard: Instant,
}

/// Someone whose room was accepted and who may connect now.
struct Expected {
    identity: PeerIdentity,
    until: Instant,
}

/// An offer nobody has answered yet.
struct Offer {
    peer: PeerIdentity,
    pending: PendingOffer,
    signal: Value,
    repeat_at: Instant,
    pause: Duration,
}

struct OpenRoom {
    number: u64,
    say: mpsc::Sender<String>,
}

/// Results of background tasks.
enum Internal {
    Packet(u64, ServerPacket),
    DirectoryLost(u64, Error),
    LoggedIn(Box<Directory>),
    LoginStopped(Error),
    Connected(PeerIdentity, Result<Box<(Session, Link)>>),
    RoomEnded(String, u64),
}

struct State {
    server: Arc<Server>,
    backup: Value,
    events: mpsc::Sender<ClientEvent>,
    internal: mpsc::Sender<Internal>,
    online: Option<Online>,
    logins: u64,
    requests: HashMap<String, String>,
    expected: HashMap<String, Expected>,
    offers: HashMap<String, Offer>,
    rooms: HashMap<String, OpenRoom>,
    rooms_opened: u64,
}

impl State {
    async fn run(
        mut self,
        first: Directory,
        mut from_user: mpsc::Receiver<Command>,
        mut tasks: mpsc::Receiver<Internal>,
    ) {
        self.logged_in(first).await;
        let mut ping = interval(PING_EVERY);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut tick = interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                command = from_user.recv() => match command {
                    Some(command) => self.command(command).await,
                    None => return,
                },
                Some(result) = tasks.recv() => self.task_result(result).await,
                _ = ping.tick() => self.ping().await,
                _ = tick.tick() => self.expire().await,
            }
        }
    }

    async fn emit(&self, event: ClientEvent) {
        let _ = self.events.send(event).await;
    }

    async fn notice(&self, text: impl Into<String>) {
        self.emit(ClientEvent::Notice(text.into())).await;
    }

    async fn command(&mut self, command: Command) {
        match command {
            Command::Directory(packet) => self.send(packet).await,
            Command::Accept(name) => match self.requests.remove(&name.to_lowercase()) {
                Some(from) => self.send(json!({"type": "accept", "from": from})).await,
                None => self.notice(format!("no pending request from {name}")).await,
            },
            Command::Say { peer, text } => {
                let sent = match self.rooms.get(&peer.to_lowercase()) {
                    Some(room) => room.say.send(text).await.is_ok(),
                    None => false,
                };
                if !sent {
                    self.notice(format!("not sent: no open room with {peer}")).await;
                }
            }
            Command::Close(peer) => {
                self.rooms.remove(&peer.to_lowercase());
            }
        }
    }

    // -- directory ---------------------------------------------------------------------------

    async fn send(&mut self, packet: Value) {
        let Some(online) = &mut self.online else {
            return self.notice("the username directory is offline").await;
        };
        // A stuck connection must not freeze the client; the reader notices the loss.
        let login = online.login;
        if let Err(error) = timeout(HELLO_LIMIT, online.writer.send(&packet)).await.unwrap_or(Err(Error::Timeout)) {
            self.directory_lost(login, error).await;
        }
    }

    async fn logged_in(&mut self, directory: Directory) {
        self.logins += 1;
        let (login, internal, mut reader) = (self.logins, self.internal.clone(), directory.reader);
        tokio::spawn(async move {
            loop {
                let message = match reader.next().await {
                    Ok(packet) => Internal::Packet(login, packet),
                    Err(error) => Internal::DirectoryLost(login, error),
                };
                let ended = matches!(message, Internal::DirectoryLost(..));
                if internal.send(message).await.is_err() || ended {
                    return;
                }
            }
        });
        self.online = Some(Online { writer: directory.writer, key: directory.key, login, heard: Instant::now() });
        self.emit(ClientEvent::Online { version: directory.version }).await;
        self.send(self.backup.clone()).await;
    }

    async fn directory_lost(&mut self, login: u64, error: Error) {
        if self.online.as_ref().is_none_or(|online| online.login != login) {
            return; // An older connection; already replaced.
        }
        self.online = None;
        self.emit(ClientEvent::Offline { reason: error.to_string() }).await;
        let (server, internal) = (self.server.clone(), self.internal.clone());
        tokio::spawn(async move {
            let result = reconnect(&server).await;
            let _ = internal.send(result).await;
        });
    }

    async fn ping(&mut self) {
        let Some(online) = &self.online else { return };
        if online.heard.elapsed() > SILENCE_LIMIT {
            return self.directory_lost(online.login, Error::Timeout).await;
        }
        self.send(json!({"type": "ping", "id": "keepalive"})).await;
    }

    async fn packet(&mut self, packet: ServerPacket) {
        match packet {
            ServerPacket::Request(identity) => {
                if let Some(peer) = self.trusted(&identity).await {
                    self.requests.insert(peer.name.to_lowercase(), peer.name.clone());
                    self.emit(ClientEvent::RoomRequest { from: peer.name }).await;
                }
            }
            ServerPacket::Accepted(identity) => {
                if let Some(peer) = self.trusted(&identity).await {
                    self.connect(peer).await;
                }
            }
            ServerPacket::P2pSignal { from, id, kind, sdp } => self.signal(from, id, &kind, &sdp).await,
            ServerPacket::Waiting { to } => self.notice(format!("waiting for {to} to accept")).await,
            ServerPacket::Friends { users, requests } => self.emit(ClientEvent::Friends { users, requests }).await,
            ServerPacket::FriendRequest { from } => self.emit(ClientEvent::FriendRequest { from }).await,
            ServerPacket::FriendAdded { name } => self.emit(ClientEvent::FriendAdded { name }).await,
            ServerPacket::FriendRequestSent { to } => self.notice(format!("friend request sent to {to}")).await,
            ServerPacket::FriendDeclined { name } => self.notice(format!("friend request declined by {name}")).await,
            ServerPacket::FriendRemoved { name } => self.notice(format!("removed friend: {name}")).await,
            ServerPacket::Error { message } => self.notice(format!("directory: {message}")).await,
            ServerPacket::Discover { .. } | ServerPacket::IdentityBackupSaved | ServerPacket::Pong { .. } => {}
            ServerPacket::Other => {}
        }
    }

    /// The identity, if the directory signed it, it matches what we know, and it is not blocked.
    async fn trusted(&mut self, identity: &wire_core::directory::SignedIdentity) -> Option<PeerIdentity> {
        let key = self.online.as_ref()?.key;
        let result = identity.verify(&key).and_then(|peer| {
            let (me, vault) = (self.server.my_name(), &self.server.me.vault);
            let mut contacts = self.server.data.contacts(me, vault)?;
            if contacts.is_blocked(&peer.name) {
                return Ok(None);
            }
            if contacts.trust(&peer.name, &peer.public, &peer.sign_public)? {
                self.server.data.save_contacts(me, vault, &contacts)?;
            }
            Ok(Some(peer))
        });
        match result {
            Ok(peer) => peer,
            Err(error) => {
                self.notice(error.to_string()).await;
                None
            }
        }
    }

    // -- opening rooms -----------------------------------------------------------------------

    async fn connect(&mut self, peer: PeerIdentity) {
        let key = peer.name.to_lowercase();
        self.expected.insert(key.clone(), Expected { identity: peer.clone(), until: Instant::now() + CONNECT_LIMIT });
        // The lower name offers, so two offers never cross. The other side waits.
        if self.server.my_name().to_lowercase() >= key {
            return;
        }
        let offer = async { Ok::<_, Error>((new_id()?, link::offer().await?)) };
        match offer.await {
            Ok((id, (pending, sdp))) => {
                let signal = json!({"type": "p2p_signal", "to": peer.name, "id": id, "kind": "offer", "sdp": sdp});
                let offer = Offer {
                    peer,
                    pending,
                    signal: signal.clone(),
                    repeat_at: Instant::now() + FIRST_REPEAT,
                    pause: FIRST_REPEAT,
                };
                self.offers.insert(id, offer);
                self.send(signal).await;
            }
            Err(error) => self.notice(format!("could not connect to {}: {error}", peer.name)).await,
        }
    }

    async fn signal(&mut self, from: String, id: String, kind: &str, sdp: &str) {
        let key = from.to_lowercase();
        match kind {
            "answer" if self.offers.get(&id).is_some_and(|offer| offer.peer.name.to_lowercase() == key) => {
                let Some(Offer { peer, pending, .. }) = self.offers.remove(&id) else { return };
                match pending.accept(sdp) {
                    Ok(connecting) => self.shake_hands(peer, connecting),
                    Err(error) => self.notice(format!("could not connect to {from}: {error}")).await,
                }
            }
            // Only people whose room was accepted a moment ago get an answer, which contains our addresses.
            "offer" if self.expected.contains_key(&key) => {
                let peer = self.expected[&key].identity.clone();
                match link::answer(sdp).await {
                    Ok((connecting, answer)) => {
                        self.send(json!({"type": "p2p_signal", "to": from, "id": id, "kind": "answer", "sdp": answer}))
                            .await;
                        self.shake_hands(peer, connecting);
                    }
                    Err(error) => self.notice(format!("could not connect to {from}: {error}")).await,
                }
            }
            _ => {}
        }
    }

    fn shake_hands(&self, peer: PeerIdentity, connecting: Connecting) {
        let (server, internal) = (self.server.clone(), self.internal.clone());
        tokio::spawn(async move {
            let result = shake_hands(&server, &peer, connecting).await.map(Box::new);
            let _ = internal.send(Internal::Connected(peer, result)).await;
        });
    }

    /// Repeats unanswered offers and gives up on people who cannot be reached.
    async fn expire(&mut self) {
        let now = Instant::now();
        // The Python client prepares for our offer on another thread than the one that receives it,
        // and silently drops an offer that is faster. Ours usually is, so send it again.
        let mut repeats = Vec::new();
        for offer in self.offers.values_mut().filter(|offer| offer.repeat_at <= now) {
            offer.pause *= 2;
            offer.repeat_at = now + offer.pause;
            repeats.push(offer.signal.clone());
        }
        for signal in repeats {
            self.send(signal).await;
        }
        let late: Vec<String> =
            self.expected.iter().filter(|(_, e)| e.until <= now).map(|(key, _)| key.clone()).collect();
        for key in late {
            if let Some(expected) = self.expected.remove(&key) {
                self.offers.retain(|_, offer| offer.peer.name.to_lowercase() != key);
                self.notice(format!("could not reach {} peer-to-peer", expected.identity.name)).await;
            }
        }
    }

    async fn task_result(&mut self, result: Internal) {
        match result {
            Internal::Packet(login, packet) => {
                if let Some(online) = self.online.as_mut().filter(|online| online.login == login) {
                    online.heard = Instant::now();
                    self.packet(packet).await;
                }
            }
            Internal::DirectoryLost(login, error) => self.directory_lost(login, error).await,
            Internal::LoggedIn(directory) => self.logged_in(*directory).await,
            Internal::LoginStopped(error) => self.notice(format!("reconnecting stopped: {error}")).await,
            Internal::Connected(peer, Ok(connection)) => {
                let (session, link) = *connection;
                self.open_room(peer, session, link).await;
            }
            Internal::Connected(peer, Err(error)) => {
                if self.expected.remove(&peer.name.to_lowercase()).is_some() {
                    self.notice(format!("could not connect to {}: {error}", peer.name)).await;
                }
            }
            Internal::RoomEnded(peer, number) => {
                let key = peer.to_lowercase();
                // Only the room that ended: a newer one with the same person stays.
                if self.rooms.get(&key).is_some_and(|room| room.number == number) {
                    self.rooms.remove(&key);
                }
                if !self.rooms.contains_key(&key) {
                    self.emit(ClientEvent::RoomClosed { peer }).await;
                }
            }
        }
    }

    async fn open_room(&mut self, peer: PeerIdentity, session: Session, link: Link) {
        let key = peer.name.to_lowercase();
        self.expected.remove(&key);
        let me = &self.server.me;
        let history = match self.server.data.history(me.identity.name(), &peer.name, &me.vault) {
            Ok(history) => history,
            Err(error) => return self.notice(error.to_string()).await,
        };
        let room = Room::new(me.identity.name(), session, history);
        let (public, sign_public) = (me.identity.public(), me.identity.sign_public());
        self.emit(ClientEvent::RoomOpen {
            peer: peer.name.clone(),
            fingerprint: fingerprint(&peer.public),
            safety_number: safety_number(&public, &sign_public, &peer.public, &peer.sign_public),
            history: room.history().to_vec(),
        })
        .await;
        self.rooms_opened += 1;
        let (say, lines) = mpsc::channel(32);
        let number = self.rooms_opened;
        self.rooms.insert(key, OpenRoom { number, say });
        let (events, internal) = (self.events.clone(), self.internal.clone());
        tokio::spawn(async move {
            run_room(room, link, lines, &events).await;
            let _ = internal.send(Internal::RoomEnded(peer.name, number)).await;
        });
    }
}

async fn reconnect(server: &Server) -> Internal {
    for attempt in 0.. {
        sleep(Duration::from_secs(RETRY_DELAYS[attempt.min(RETRY_DELAYS.len() - 1)])).await;
        match Directory::login(&server.data, &server.host, server.port, &server.me.identity).await {
            Ok(directory) => return Internal::LoggedIn(Box::new(directory)),
            // After a drop the server can hold our old session for a while and refuse us with
            // "already online" (PROTOCOL.md, "Dead sessions"), so a refusal is worth repeating.
            Err(Error::Io(_) | Error::Closed | Error::Timeout | Error::Refused(_)) => {}
            Err(error) => return Internal::LoginStopped(error),
        }
    }
    unreachable!("the loop above has no end")
}

fn unix_time() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

/// Both sides send their signed hello at once and then read the other one.
async fn shake_hands(server: &Server, peer: &PeerIdentity, connecting: Connecting) -> Result<(Session, Link)> {
    let mut link = connecting.open(CONNECT_LIMIT).await?;
    let me = &server.me.identity;
    let handshake = Handshake::start(me, unix_time())?;
    let hello = encode_json(&serde_json::to_value(handshake.hello())?)?;
    link.sender.send(hello).await.map_err(|_| Error::Closed)?;
    // Nothing may follow the peer's hello before it has ours, but it can: keep what is left.
    let mut decoder = Decoder::default();
    let theirs = timeout(HELLO_LIMIT, next_frame(&mut link, &mut decoder)).await.map_err(|_| Error::Timeout)??;
    let Frame::Json(theirs) = theirs else { return Err(Error::Invalid("bad handshake")) };
    let theirs: Hello = serde_json::from_value(theirs)?;
    let session = handshake.finish(me, &theirs, &peer.name, unix_time())?;
    if *session.peer_public() != peer.public || *session.peer_sign_public() != peer.sign_public {
        return Err(Error::IdentityChanged(peer.name.clone()));
    }
    link.unread = decoder;
    Ok((session, link))
}

async fn next_frame(link: &mut Link, decoder: &mut Decoder) -> Result<Frame> {
    loop {
        if let Some(frame) = decoder.next()? {
            return Ok(frame);
        }
        decoder.push(&link.receiver.recv().await.ok_or(Error::Closed)?);
    }
}

async fn run_room(
    mut room: Room,
    mut link: Link,
    mut lines: mpsc::Receiver<String>,
    events: &mpsc::Sender<ClientEvent>,
) {
    let peer = room.peer_name().to_owned();
    let mut decoder = std::mem::take(&mut link.unread);
    loop {
        let (event, bytes) = tokio::select! {
            frame = next_frame(&mut link, &mut decoder) => match frame {
                Err(_) => return, // Disconnected, or a stream that can no longer be followed.
                Ok(frame) => match room.receive(&frame) {
                    Ok(received) => (received.event.map(|event| ClientEvent::Room { peer: peer.clone(), event }), received.reply),
                    Err(error @ (Error::Io(_) | Error::Damaged(_))) => {
                        (Some(ClientEvent::Notice(format!("history was not saved: {error}"))), None)
                    }
                    Err(_) => (None, None), // One bad frame is dropped, the room stays open.
                },
            },
            line = lines.recv() => match line {
                None => return,
                Some(text) => match room.send(&text, None) {
                    Ok((_, bytes)) => (None, Some(bytes)),
                    Err(error) => (Some(ClientEvent::Notice(format!("not sent: {error}"))), None),
                },
            },
        };
        if let Some(event) = event {
            let _ = events.send(event).await;
        }
        if let Some(bytes) = bytes
            && link.sender.send(bytes).await.is_err()
        {
            return;
        }
    }
}
