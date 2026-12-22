//! A signed-in user: the directory connection, rooms and the rules for opening them.
//! Knows nothing about terminals or windows; a front end sends commands and shows events.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use wire_core::crypto::{fingerprint, safety_number};
use wire_core::directory::{
    Directory, DirectoryWriter, Group, PeerIdentity, Presence, ServerPacket, SignedIdentity, Turn,
};
use wire_core::frame::{Decoder, Frame, encode_json};
use wire_core::identity::{Account, Unlocked};
use wire_core::room::{Received, Room, RoomEvent, SharedTransfers, TransferOrder};
use wire_core::session::{CAMERA, Handshake, Hello, Session, VOICE_CHANNEL};
use wire_core::share::ShareSignal;
use wire_core::store::{DataDir, History, Record};
use wire_core::transfer::Transfers;
use wire_core::voice::VoiceSignal;
use wire_core::{Error, MAX_MESSAGE_CHARS, Result, new_id};

use crate::link::{self, Connecting, Link, PendingOffer};
use crate::network::IceServers;

const CONNECT_LIMIT: Duration = Duration::from_secs(45);
const HELLO_LIMIT: Duration = Duration::from_secs(20);
const FIRST_REPEAT: Duration = Duration::from_millis(1500);
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENCE_LIMIT: Duration = Duration::from_secs(75);
/// Between attempts to reach a group member who has messages waiting.
const GROUP_RETRY: Duration = Duration::from_secs(20);
/// Group messages kept for one member who cannot be reached. Nobody else keeps a copy.
const GROUP_WAITING: usize = 500;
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
    Groups(Vec<Group>),
    GroupInvite {
        group: String,
        from: String,
    },
    GroupLeft {
        group: String,
        kicked: bool,
    },
    GroupOpen {
        group: Group,
        history: Vec<Record>,
    },
    GroupMessage {
        group: String,
        from: String,
        text: String,
    },
    /// Something the user should read, already in plain words.
    Notice(String),
}

enum Command {
    Directory(Value),
    Accept(String),
    Say {
        peer: String,
        text: String,
    },
    Share {
        peer: String,
        signal: Value,
    },
    Transfer {
        peer: String,
        order: TransferOrder,
    },
    Voice {
        peer: String,
        signal: VoiceSignal,
    },
    /// Where the voices of a call go, and how to send ours.
    VoiceRoute {
        peer: String,
        heard: Heard,
        answer: oneshot::Sender<Result<mpsc::Sender<Vec<u8>>>>,
    },
    ShareRoute {
        peer: String,
        answer: oneshot::Sender<Result<ShareRoute>>,
    },
    Close(String),
    OpenGroup(String),
    SayGroup {
        group: String,
        text: String,
    },
}

/// Gets every packet of sound from one person. Must not wait.
pub type Heard = Box<dyn FnMut(Vec<u8>) + Send>;

/// What a share with someone needs to know.
pub struct ShareRoute {
    pub servers: IceServers,
    /// Their client can show a camera.
    pub camera: bool,
}

/// Handle for a front end. Dropping it signs out.
#[derive(Clone)]
pub struct Client {
    commands: mpsc::Sender<Command>,
    name: Arc<str>,
}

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
        let name = me.identity.name().into();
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
            turn: None,
            groups: HashMap::new(),
            outboxes: HashMap::new(),
            transfers: HashMap::new(),
        };
        tokio::spawn(state.run(directory, from_user, from_tasks));
        Ok((Client { commands, name }, to_user))
    }

    /// Our own name.
    pub fn name(&self) -> &str {
        &self.name
    }

    async fn command(&self, command: Command) -> Result<()> {
        self.commands.send(command).await.map_err(|_| Error::Closed)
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

    /// Tells the person in an open room something about a share.
    pub async fn share_signal(&self, peer: &str, signal: &ShareSignal) -> Result<()> {
        self.command(Command::Share { peer: peer.to_owned(), signal: signal.to_control() }).await
    }

    /// Offers a file, or answers an offer.
    pub async fn transfer(&self, peer: &str, order: TransferOrder) -> Result<()> {
        self.command(Command::Transfer { peer: peer.to_owned(), order }).await
    }

    /// Tells the person in an open room something about a call.
    pub async fn voice_signal(&self, peer: &str, signal: VoiceSignal) -> Result<()> {
        self.command(Command::Voice { peer: peer.to_owned(), signal }).await
    }

    /// Connects sound with an open room, until the returned sender is dropped or the room closes. Sound goes straight to the
    /// room, not through the queue of all other commands. Use `try_send`: what cannot go now is too late anyway.
    pub async fn voice_route(&self, peer: &str, heard: Heard) -> Result<mpsc::Sender<Vec<u8>>> {
        let (answer, route) = oneshot::channel();
        self.command(Command::VoiceRoute { peer: peer.to_owned(), heard, answer }).await?;
        route.await.map_err(|_| Error::Closed)?
    }

    /// An error when there is no open room with this person.
    pub async fn share_route(&self, peer: &str) -> Result<ShareRoute> {
        let (answer, route) = oneshot::channel();
        self.command(Command::ShareRoute { peer: peer.to_owned(), answer }).await?;
        route.await.map_err(|_| Error::Closed)?
    }

    pub async fn groups(&self) -> Result<()> {
        self.command(Command::Directory(json!({"type": "group_list"}))).await
    }

    pub async fn create_group(&self, name: &str, members: &[&str]) -> Result<()> {
        self.command(Command::Directory(json!({"type": "group_create", "name": name, "members": members}))).await
    }

    pub async fn accept_group(&self, group: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "group_accept_invite", "group": group}))).await
    }

    pub async fn leave_group(&self, group: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "group_leave", "group": group}))).await
    }

    pub async fn invite_to_group(&self, group: &str, member: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "group_invite", "group": group, "member": member}))).await
    }

    pub async fn kick_from_group(&self, group: &str, member: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "group_kick", "group": group, "member": member}))).await
    }

    pub async fn set_group_admin(&self, group: &str, member: &str, admin: bool) -> Result<()> {
        let packet = json!({"type": "group_admin", "group": group, "member": member, "enabled": admin});
        self.command(Command::Directory(packet)).await
    }

    /// Asks for a `GroupOpen` event with the members and the earlier messages.
    pub async fn open_group(&self, group: &str) -> Result<()> {
        self.command(Command::OpenGroup(group.to_owned())).await
    }

    /// Sends one copy to every member who is online, each over the direct link with that member.
    pub async fn say_group(&self, group: &str, text: &str) -> Result<()> {
        self.command(Command::SayGroup { group: group.to_owned(), text: text.to_owned() }).await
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

/// Someone who may connect now: their room was accepted, or we share a group.
struct Expected {
    identity: PeerIdentity,
    until: Instant,
    /// Show it as a room. A link for group messages stays in the background.
    room: bool,
    /// The offer that is being answered. The same offer can arrive several times.
    answering: Option<String>,
}

/// Group messages for a member we have no link with yet.
#[derive(Default)]
struct Outbox {
    frames: VecDeque<Value>,
    call: Option<VoiceSignal>,
    retry_at: Option<Instant>,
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
    say: mpsc::Sender<ToPeer>,
    /// The peer's client can show a camera.
    camera: bool,
    /// False for a link that only carries group messages.
    shown: bool,
    peer: PeerIdentity,
}

enum ToPeer {
    Message(String),
    Control(Value),
    Transfer(TransferOrder),
    Voice(VoiceSignal),
    Call { heard: Heard, sounds: mpsc::Receiver<Vec<u8>> },
}

/// Results of background tasks.
enum Internal {
    Packet(u64, ServerPacket),
    DirectoryLost(u64, Error),
    LoggedIn(Box<Directory>),
    LoginStopped(Error),
    Offered(PeerIdentity, Result<(String, Box<PendingOffer>, String)>),
    Answered(PeerIdentity, String, Result<(Connecting, String)>),
    GroupMessage { peer: String, group: String, id: String, text: String },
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
    turn: Option<Turn>,
    groups: HashMap<String, Group>,
    outboxes: HashMap<String, Outbox>,
    transfers: HashMap<String, SharedTransfers>,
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
                    Some(room) if room.shown => room.say.send(ToPeer::Message(text)).await.is_ok(),
                    _ => false,
                };
                if !sent {
                    self.notice(format!("not sent: no open room with {peer}")).await;
                }
            }
            Command::Share { peer, signal } => {
                // Nothing to report when the room is gone: the share ends with it.
                if let Some(room) = self.rooms.get(&peer.to_lowercase()) {
                    let _ = room.say.send(ToPeer::Control(signal)).await;
                }
            }
            Command::Transfer { peer, order } => {
                let sent = match self.rooms.get(&peer.to_lowercase()) {
                    Some(room) if room.shown => room.say.send(ToPeer::Transfer(order)).await.is_ok(),
                    _ => false,
                };
                if !sent {
                    self.notice(format!("open a room with {peer} first")).await;
                }
            }
            Command::Voice { peer, signal } => {
                let key = peer.to_lowercase();
                if let Some(room) = self.rooms.get(&key) {
                    let _ = room.say.send(ToPeer::Voice(signal)).await;
                } else if matches!(signal, VoiceSignal::Offer { .. }) {
                    if self.group_member(&key).is_none() {
                        let text = format!("not called: open a room with {peer} first (/open {peer})");
                        return self.notice(text).await;
                    }
                    // Someone from a group: connect in the background, as for a group message.
                    self.outboxes.entry(key.clone()).or_default().call = Some(signal);
                    self.deliver_group_messages(&key).await;
                }
            }
            Command::VoiceRoute { peer, heard, answer } => {
                let route = match self.rooms.get(&peer.to_lowercase()) {
                    Some(room) => {
                        let (sender, sounds) = mpsc::channel(8);
                        let sent = room.say.send(ToPeer::Call { heard, sounds }).await;
                        sent.map(|()| sender).map_err(|_| Error::Closed)
                    }
                    None => Err(Error::Invalid("open a room with that person first")),
                };
                let _ = answer.send(route);
            }
            Command::ShareRoute { peer, answer } => {
                let room = self.rooms.get(&peer.to_lowercase()).filter(|room| room.shown);
                let route = room.map(|room| ShareRoute { servers: self.ice_servers(), camera: room.camera });
                let _ = answer.send(route.ok_or(Error::Invalid("open a room with that person first")));
            }
            Command::Close(peer) => {
                self.rooms.remove(&peer.to_lowercase());
            }
            Command::OpenGroup(name) => match self.group_history(&name) {
                Ok((group, history)) => {
                    let event = ClientEvent::GroupOpen { group: group.clone(), history: history.records().to_vec() };
                    self.emit(event).await;
                }
                Err(error) => self.notice(error.to_string()).await,
            },
            Command::SayGroup { group, text } => {
                if let Err(error) = self.say_group(&group, &text).await {
                    self.notice(format!("not sent: {error}")).await;
                }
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
        self.turn = directory.turn;
        self.online = Some(Online { writer: directory.writer, key: directory.key, login, heard: Instant::now() });
        self.emit(ClientEvent::Online { version: directory.version }).await;
        self.send(self.backup.clone()).await;
        // Without the list, links from members of our groups would be refused.
        self.send(json!({"type": "group_list"})).await;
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
                    let key = peer.name.to_lowercase();
                    match self.rooms.get_mut(&key) {
                        // The group link becomes the room. The other side does the same.
                        Some(room) if !room.shown && !room.say.is_closed() => {
                            room.shown = true;
                            self.show_room(&key).await;
                        }
                        _ => self.connect(peer, true).await,
                    }
                }
            }
            ServerPacket::P2pSignal { from, id, kind, sdp } => self.signal(from, id, &kind, &sdp).await,
            ServerPacket::GroupList { groups } => {
                for group in groups {
                    self.groups.insert(group.name.to_lowercase(), group);
                }
                let mut groups: Vec<Group> = self.groups.values().cloned().collect();
                groups.sort_by_key(|group| group.name.to_lowercase());
                self.emit(ClientEvent::Groups(groups)).await;
            }
            ServerPacket::GroupInvite { group, from } => self.emit(ClientEvent::GroupInvite { group, from }).await,
            ServerPacket::GroupLeft { group } => self.group_left(group, false).await,
            ServerPacket::GroupKicked { group } => self.group_left(group, true).await,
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
    async fn trusted(&mut self, identity: &SignedIdentity) -> Option<PeerIdentity> {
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

    async fn connect(&mut self, peer: PeerIdentity, room: bool) {
        let key = peer.name.to_lowercase();
        let until = Instant::now() + CONNECT_LIMIT;
        if let Some(expected) = self.expected.get_mut(&key).filter(|expected| expected.identity == peer) {
            // Already being connected, perhaps for a group.
            expected.until = until;
            expected.room |= room;
            return;
        }
        self.expected.insert(key.clone(), Expected { identity: peer.clone(), until, room, answering: None });
        // The lower name offers, so two offers never cross. The other side waits, but for a group link
        // nobody else has told the lower one that it should offer.
        if self.server.my_name().to_lowercase() < key {
            self.offer(peer);
        } else if !room && let Ok(id) = new_id() {
            self.send(json!({"type": "p2p_signal", "to": peer.name, "id": id, "kind": "ring", "sdp": ""})).await;
        }
    }

    fn ice_servers(&self) -> IceServers {
        IceServers::from_environment(self.turn.clone())
    }

    /// Finding our addresses takes up to a few seconds, so it happens in the background.
    fn offer(&self, peer: PeerIdentity) {
        let (servers, internal) = (self.ice_servers(), self.internal.clone());
        tokio::spawn(async move {
            let offer = async {
                let (pending, sdp) = link::offer(&servers).await?;
                Ok((new_id()?, Box::new(pending), sdp))
            };
            let _ = internal.send(Internal::Offered(peer, offer.await)).await;
        });
    }

    async fn offered(&mut self, peer: PeerIdentity, id: String, pending: PendingOffer, sdp: String) {
        if !self.expected.contains_key(&peer.name.to_lowercase()) {
            return;
        }
        let signal = json!({"type": "p2p_signal", "to": peer.name, "id": id, "kind": "offer", "sdp": sdp});
        let repeat_at = Instant::now() + FIRST_REPEAT;
        self.offers.insert(id, Offer { peer, pending, signal: signal.clone(), repeat_at, pause: FIRST_REPEAT });
        self.send(signal).await;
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
            // An answer contains our addresses. Only people whose room was accepted a moment ago and
            // members of our groups get one.
            "offer" | "ring" => {
                if !self.expected.contains_key(&key) {
                    let Some(member) = self.group_member(&key).cloned() else { return };
                    let Some(peer) = self.trusted(&member).await else { return };
                    if kind == "ring" {
                        return self.connect(peer, false).await;
                    }
                    let until = Instant::now() + CONNECT_LIMIT;
                    self.expected.insert(key.clone(), Expected { identity: peer, until, room: false, answering: None });
                }
                let servers = self.ice_servers();
                let Some(expected) = self.expected.get_mut(&key) else { return };
                if kind == "ring" || expected.answering.as_ref() == Some(&id) {
                    return;
                }
                expected.answering = Some(id.clone());
                let (peer, internal, sdp) = (expected.identity.clone(), self.internal.clone(), sdp.to_owned());
                tokio::spawn(async move {
                    let answer = link::answer(&sdp, &servers).await;
                    let _ = internal.send(Internal::Answered(peer, id, answer)).await;
                });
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
                self.outbox_failed(&key);
                self.notice(format!("could not reach {} peer-to-peer", expected.identity.name)).await;
            }
        }
        let due = |outbox: &Outbox| outbox.retry_at.is_some_and(|at| at <= now);
        let due: Vec<String> = self.outboxes.iter().filter(|(_, o)| due(o)).map(|(key, _)| key.clone()).collect();
        for key in due {
            self.deliver_group_messages(&key).await;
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
            Internal::Offered(peer, Ok((id, pending, sdp))) => self.offered(peer, id, *pending, sdp).await,
            Internal::Answered(peer, id, Ok((connecting, sdp))) => {
                self.send(json!({"type": "p2p_signal", "to": peer.name, "id": id, "kind": "answer", "sdp": sdp})).await;
                self.shake_hands(peer, connecting);
            }
            Internal::GroupMessage { peer, group, id, text } => self.group_message(peer, &group, id, text).await,
            Internal::Connected(peer, Ok(connection)) => {
                let (session, link) = *connection;
                self.open_room(peer, session, link).await;
            }
            Internal::Offered(peer, Err(error))
            | Internal::Answered(peer, _, Err(error))
            | Internal::Connected(peer, Err(error)) => {
                self.outbox_failed(&peer.name.to_lowercase());
                if self.expected.remove(&peer.name.to_lowercase()).is_some() {
                    self.notice(format!("could not connect to {}: {error}", peer.name)).await;
                }
            }
            Internal::RoomEnded(peer, number) => {
                let key = peer.to_lowercase();
                // Only the room that ended: a newer one with the same person stays.
                if self.rooms.get(&key).is_some_and(|room| room.number != number) {
                    return;
                }
                // Not in the list: the user has closed it.
                if self.rooms.remove(&key).is_none_or(|room| room.shown) {
                    self.emit(ClientEvent::RoomClosed { peer }).await;
                }
            }
        }
    }

    async fn open_room(&mut self, peer: PeerIdentity, session: Session, link: Link) {
        let key = peer.name.to_lowercase();
        let shown = self.expected.remove(&key).is_some_and(|expected| expected.room);
        let me = &self.server.me;
        let history = match self.server.data.history(me.identity.name(), &peer.name, &me.vault) {
            Ok(history) => history,
            Err(error) => return self.notice(error.to_string()).await,
        };
        let camera = session.has_cap(CAMERA);
        let transfers = match self.transfers.get(&key) {
            Some(transfers) => transfers.clone(),
            None => match DataDir::downloads() {
                Ok(folder) => {
                    self.transfers.entry(key.clone()).or_insert(Arc::new(Mutex::new(Transfers::new(folder)))).clone()
                }
                Err(error) => return self.notice(error.to_string()).await,
            },
        };
        let room = Room::new(me.identity.name(), session, history, transfers);
        if link.relayed {
            let text = "no direct path to {}; using the encrypted TURN relay (it cannot read your messages)";
            self.notice(text.replace("{}", &peer.name)).await;
        }
        self.rooms_opened += 1;
        let (say, lines) = mpsc::channel(32);
        let number = self.rooms_opened;
        self.rooms.insert(key.clone(), OpenRoom { number, say, camera, shown, peer: peer.clone() });
        if shown {
            self.show_room(&key).await;
        }
        let (events, internal) = (self.events.clone(), self.internal.clone());
        tokio::spawn(async move {
            let mut room = room;
            run_room(&mut room, link, lines, &events, &internal).await;
            for event in room.disconnected() {
                let _ = events.send(ClientEvent::Room { peer: peer.name.clone(), event }).await;
            }
            let _ = internal.send(Internal::RoomEnded(peer.name, number)).await;
        });
        self.deliver_group_messages(&key).await;
    }

    async fn show_room(&self, key: &str) {
        let Some(OpenRoom { peer, .. }) = self.rooms.get(key) else { return };
        let me = &self.server.me;
        let history = self.server.data.history(me.identity.name(), &peer.name, &me.vault);
        let (public, sign_public) = (me.identity.public(), me.identity.sign_public());
        self.emit(ClientEvent::RoomOpen {
            peer: peer.name.clone(),
            fingerprint: fingerprint(&peer.public),
            safety_number: safety_number(&public, &sign_public, &peer.public, &peer.sign_public),
            history: history.map(|history| history.records().to_vec()).unwrap_or_default(),
        })
        .await;
    }

    // -- groups ------------------------------------------------------------------------------

    fn group_member(&self, key: &str) -> Option<&SignedIdentity> {
        let mut members = self.groups.values().flat_map(|group| &group.members);
        members.find(|member| member.identity.name().to_lowercase() == key).map(|member| &member.identity)
    }

    fn group_history(&self, name: &str) -> Result<(&Group, History)> {
        let group = self.groups.get(&name.to_lowercase()).ok_or(Error::Invalid("unknown group"))?;
        let me = &self.server.me;
        let history = self.server.data.history(me.identity.name(), &format!("group-{}", group.name), &me.vault)?;
        Ok((group, history))
    }

    async fn group_left(&mut self, group: String, kicked: bool) {
        self.groups.remove(&group.to_lowercase());
        self.emit(ClientEvent::GroupLeft { group, kicked }).await;
    }

    async fn say_group(&mut self, name: &str, text: &str) -> Result<()> {
        if text.chars().count() > MAX_MESSAGE_CHARS {
            return Err(Error::Invalid("the message is too long"));
        }
        let me = self.server.my_name().to_owned();
        let (group, mut history) = self.group_history(name)?;
        let id = new_id()?;
        let frame = json!({"kind": "group_message", "group": group.name, "id": id, "text": text});
        let others = group.members.iter().filter(|member| member.online);
        let mut keys: Vec<String> = others.map(|member| member.identity.name().to_lowercase()).collect();
        keys.retain(|key| *key != me.to_lowercase());
        history.add(Record::new(id, &me, text, None))?;
        for key in keys {
            let frames = &mut self.outboxes.entry(key.clone()).or_default().frames;
            frames.push_back(frame.clone());
            if frames.len() > GROUP_WAITING {
                frames.pop_front();
            }
            self.deliver_group_messages(&key).await;
        }
        Ok(())
    }

    /// Hands waiting messages to the link with this member, or starts one.
    async fn deliver_group_messages(&mut self, key: &str) {
        let Some(outbox) = self.outboxes.get_mut(key) else { return };
        outbox.retry_at = None;
        if let Some(room) = self.rooms.get(key) {
            while let Some(frame) = outbox.frames.pop_front() {
                if let Err(mpsc::error::SendError(ToPeer::Control(frame))) = room.say.send(ToPeer::Control(frame)).await
                {
                    outbox.frames.push_front(frame);
                    // The link has just ended.
                    return self.outbox_failed(key);
                }
            }
            if let Some(call) = outbox.call.take() {
                let _ = room.say.send(ToPeer::Voice(call)).await;
            }
            self.outboxes.remove(key);
        } else if !self.expected.contains_key(key) {
            let Some(member) = self.group_member(key).cloned() else {
                self.outboxes.remove(key); // No longer in any of our groups.
                return;
            };
            match self.trusted(&member).await {
                Some(peer) => self.connect(peer, false).await,
                None if self.online.is_none() => self.outbox_failed(key),
                None => drop(self.outboxes.remove(key)), // Blocked, or their identity is not to be trusted.
            }
        }
    }

    fn outbox_failed(&mut self, key: &str) {
        if let Some(outbox) = self.outboxes.get_mut(key) {
            // A call is for now. Nobody wants to be called again and again.
            outbox.call = None;
            outbox.retry_at = Some(Instant::now() + GROUP_RETRY);
        }
    }

    async fn group_message(&mut self, peer: String, group: &str, id: String, text: String) {
        let key = peer.to_lowercase();
        let Ok((group, mut history)) = self.group_history(group) else { return };
        let is_member = group.members.iter().any(|member| member.identity.name().to_lowercase() == key);
        // A message we already have was sent again after a lost link.
        if !is_member || history.records().iter().any(|record| record.id == id) {
            return;
        }
        let name = group.name.clone();
        if let Err(error) = history.add(Record::new(id, &peer, &text, None)) {
            self.notice(format!("history was not saved: {error}")).await;
        }
        self.emit(ClientEvent::GroupMessage { group: name, from: peer, text }).await;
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
    let theirs =
        timeout(HELLO_LIMIT, next_frame(&mut link.receiver, &mut decoder)).await.map_err(|_| Error::Timeout)??;
    let Frame::Json(theirs) = theirs else { return Err(Error::Invalid("bad handshake")) };
    let theirs: Hello = serde_json::from_value(theirs)?;
    let session = handshake.finish(me, &theirs, &peer.name, unix_time())?;
    if *session.peer_public() != peer.public || *session.peer_sign_public() != peer.sign_public {
        return Err(Error::IdentityChanged(peer.name.clone()));
    }
    link.unread = decoder;
    Ok((session, link))
}

async fn next_frame(receiver: &mut mpsc::Receiver<Vec<u8>>, decoder: &mut Decoder) -> Result<Frame> {
    loop {
        if let Some(frame) = decoder.next()? {
            return Ok(frame);
        }
        decoder.push(&receiver.recv().await.ok_or(Error::Closed)?);
    }
}

async fn run_room(
    room: &mut Room,
    mut link: Link,
    mut lines: mpsc::Receiver<ToPeer>,
    events: &mpsc::Sender<ClientEvent>,
    internal: &mpsc::Sender<Internal>,
) {
    let peer = room.peer_name().to_owned();
    let mut decoder = std::mem::take(&mut link.unread);
    let mut call: Option<(Heard, mpsc::Receiver<Vec<u8>>)> = None;
    if room.session().has_cap(VOICE_CHANNEL) {
        link.voice.open();
    }
    loop {
        let (event, bytes) = tokio::select! {
            // Sound first: it is little, and late sound is lost.
            biased;
            sound = next_sound(&mut call) => {
                let Some(sound) = sound else {
                    call = None;
                    continue;
                };
                let datagram = link.voice.ready();
                if let Ok(data) = room.audio_frame(&sound, datagram) {
                    // The room must not wait for a slow path because of sound.
                    let _ = if datagram { link.voice.sender.try_send(data) } else { link.sender.try_send(data) };
                }
                continue;
            }
            Some(data) = link.voice.receiver.recv() => {
                if let (Some((heard, _)), Ok(sound)) = (&mut call, room.receive_datagram(&data)) {
                    heard(sound);
                }
                continue;
            }
            frame = next_frame(&mut link.receiver, &mut decoder) => match frame {
                Err(_) => return, // Disconnected, or a stream that can no longer be followed.
                Ok(frame) => match room.receive(&frame) {
                    Ok(Received { event: Some(RoomEvent::GroupMessage { group, id, text }), .. }) => {
                        // Who is in which group is known to the client, not to the room.
                        let _ = internal.send(Internal::GroupMessage { peer: peer.clone(), group, id, text }).await;
                        (None, None)
                    }
                    Ok(Received { event: Some(RoomEvent::Audio(sound)), .. }) => {
                        if let Some((heard, _)) = &mut call {
                            heard(sound);
                        }
                        (None, None)
                    }
                    Ok(received) => (received.event.map(|event| ClientEvent::Room { peer: peer.clone(), event }), received.reply),
                    Err(error @ (Error::Io(_) | Error::Damaged(_))) => {
                        (Some(ClientEvent::Notice(format!("history was not saved: {error}"))), None)
                    }
                    Err(_) => (None, None), // One bad frame is dropped, the room stays open.
                },
            },
            line = lines.recv() => match line {
                None => return,
                Some(ToPeer::Control(control)) => (None, room.control_frame(&control).ok()),
                Some(ToPeer::Transfer(order)) => match room.transfer(order) {
                    Ok(bytes) => (None, Some(bytes)),
                    Err(error) => (Some(ClientEvent::Notice(error.to_string())), None),
                },
                Some(ToPeer::Voice(signal)) => (None, room.voice_frame(&signal).ok()),
                Some(ToPeer::Call { heard, sounds }) => {
                    call = Some((heard, sounds));
                    (None, None)
                }
                Some(ToPeer::Message(text)) => match room.send(&text, None) {
                    Ok((_, bytes)) => (None, Some(bytes)),
                    Err(error) => (Some(ClientEvent::Notice(format!("not sent: {error}"))), None),
                },
            },
            // Files last, one piece at a time, so that everything else gets through in between.
            permit = link.sender.reserve(), if room.sending() => {
                let Ok(permit) = permit else { return };
                let Ok(Received { event, reply }) = room.next_piece() else { return };
                if let Some(bytes) = reply {
                    permit.send(bytes);
                }
                (event.map(|event| ClientEvent::Room { peer: peer.clone(), event }), None)
            }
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

/// What we say in a call. Waits forever while there is none.
async fn next_sound(call: &mut Option<(Heard, mpsc::Receiver<Vec<u8>>)>) -> Option<Vec<u8>> {
    match call {
        Some((_, sounds)) => sounds.recv().await,
        None => std::future::pending().await,
    }
}
