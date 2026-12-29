//! A signed-in user: the directory connection, rooms and the rules for opening them.
//! Knows nothing about terminals or windows; a front end sends commands and shows events.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use wire_core::crypto::{fingerprint, safety_number};
use wire_core::directory::{
    Directory, DirectoryWriter, Group, PeerIdentity, Presence, ServerPacket, ServerStats, SignedIdentity, Turn,
};
use wire_core::frame::{Decoder, Frame, encode_json};
use wire_core::identity::{Account, Unlocked};
use wire_core::room::{MessageOrder, Received, Room, RoomEvent, SharedTransfers, TransferOrder};
use wire_core::session::{CAMERA, Handshake, Hello, MOVES, Session, VOICE_CHANNEL};
use wire_core::share::ShareSignal;
use wire_core::store::{Contacts, DataDir, History, Record};
use wire_core::transfer::Transfers;
use wire_core::voice::VoiceSignal;
use wire_core::{Error, MAX_MESSAGE_CHARS, Result, harmless_name, new_id, valid_user_name};

use crate::asks::Asks;
use crate::link::{self, Connecting, Link, PendingOffer};
use crate::network::IceServers;

const CONNECT_LIMIT: Duration = Duration::from_secs(45);
const HELLO_LIMIT: Duration = Duration::from_secs(20);
const FIRST_REPEAT: Duration = Duration::from_millis(1500);
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENCE_LIMIT: Duration = Duration::from_secs(75);
/// The server can send the lists of two changes in the wrong order, the older one last. So after a change we ask once more.
const CHECK_GROUPS: Duration = Duration::from_secs(1);
/// Between attempts to reach a group member who has messages waiting.
const GROUP_RETRY: Duration = Duration::from_secs(20);
/// Group messages kept for one member who cannot be reached. Nobody else keeps a copy.
const GROUP_WAITING: usize = 500;
/// Connections one person can begin with us at the same time. Each needs sockets.
const MOST_ATTEMPTS: usize = 4;
/// Answers waiting for a peer who takes nothing. Then we read nothing more from them either.
const MOST_WAITING: usize = 1000;
/// For what is still waiting when a room closes.
const FLUSH_LIMIT: Duration = Duration::from_secs(2);
/// A call ends when there has been no path for so long: a microphone must not stay open for nobody.
const LONG_LOST: Duration = Duration::from_secs(20);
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
    /// There is no path to them at the moment, or there is one again. What is written meanwhile waits.
    Path {
        peer: String,
        path: PathNews,
    },
    /// The room has ended before these arrived. The messages are marked in the history.
    NotDelivered {
        peer: String,
        messages: usize,
        /// Edits, reactions and deleted messages.
        changes: usize,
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
    Found(Vec<Presence>),
    ServerStats(ServerStats),
    /// Another of our computers has changed them, and they are saved here now.
    SettingsReceived,
    /// Something the user should read, already in plain words.
    Notice(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathNews {
    Lost,
    /// Too long for a call.
    StillLost,
    Back,
}

enum Command {
    Directory(Value),
    Open(String),
    Accept(String),
    Message {
        peer: String,
        order: MessageOrder,
    },
    Block {
        name: String,
        blocked: bool,
    },
    Ping,
    SettingsChanged,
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
    IceServers(oneshot::Sender<Option<IceServers>>),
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
    server: Arc<Server>,
}

impl Client {
    /// Logs in to the directory. When it cannot be reached, now or later, this goes on in the background.
    pub async fn start(
        data: DataDir,
        host: &str,
        port: u16,
        account: &Account,
        me: Unlocked,
    ) -> Result<(Client, mpsc::Receiver<ClientEvent>)> {
        let directory = match Directory::login(&data, host, port, &me.identity).await {
            Err(error) if !worth_repeating(&error) => return Err(error),
            directory => directory,
        };
        Client::new(data, host, port, account, me, directory)
    }

    /// The same, but fails when the directory cannot be reached.
    pub async fn start_online(
        data: DataDir,
        host: &str,
        port: u16,
        account: &Account,
        me: Unlocked,
    ) -> Result<(Client, mpsc::Receiver<ClientEvent>)> {
        let directory = Directory::login(&data, host, port, &me.identity).await?;
        Client::new(data, host, port, account, me, Ok(directory))
    }

    fn new(
        data: DataDir,
        host: &str,
        port: u16,
        account: &Account,
        me: Unlocked,
        directory: Result<Directory>,
    ) -> Result<(Client, mpsc::Receiver<ClientEvent>)> {
        let backup = account.backup_packet(&me)?;
        let server = Arc::new(Server { data, host: host.to_owned(), port, me });
        let (commands, from_user) = mpsc::channel(32);
        let (events, to_user) = mpsc::channel(256);
        let (internal, from_tasks) = mpsc::channel(256);
        let state = State {
            server: server.clone(),
            backup,
            events,
            internal,
            online: None,
            logins: 0,
            requests: HashMap::new(),
            asks: Asks::default(),
            expected: HashMap::new(),
            offers: HashMap::new(),
            rooms: HashMap::new(),
            rooms_opened: 0,
            turn: None,
            groups: HashMap::new(),
            old_groups: HashSet::new(),
            attempts: HashMap::new(),
            outboxes: HashMap::new(),
            transfers: HashMap::new(),
            pinged: None,
            check_groups: None,
            checking_groups: false,
        };
        tokio::spawn(state.run(directory, from_user, from_tasks));
        Ok((Client { commands, server }, to_user))
    }

    /// Our own name.
    pub fn name(&self) -> &str {
        self.server.my_name()
    }

    pub fn identity(&self) -> &Unlocked {
        &self.server.me
    }

    /// What is saved about a person, or a group called `group-<name>`.
    pub fn history(&self, name: &str) -> Result<Vec<Record>> {
        let history = self.server.data.history(self.name(), name, &self.server.me.vault)?;
        Ok(history.records().to_vec())
    }

    /// Everything that is saved here for this account. Files that cannot be read are errors of their own.
    pub fn histories(&self) -> Result<Vec<(String, Result<History>)>> {
        self.server.data.histories(self.name(), &self.server.me.vault)
    }

    pub fn contacts(&self) -> Result<Contacts> {
        self.server.data.contacts(self.name(), &self.server.me.vault)
    }

    /// Ends an open room with them, too.
    pub async fn set_blocked(&self, name: &str, blocked: bool) -> Result<()> {
        if !valid_user_name(name) {
            return Err(Error::Invalid("username must be 3-24 letters/numbers"));
        }
        if name.to_lowercase() == self.name().to_lowercase() {
            return Err(Error::Invalid("you cannot add yourself"));
        }
        self.command(Command::Block { name: name.to_owned(), blocked }).await
    }

    pub async fn discover(&self, query: &str) -> Result<()> {
        self.command(Command::Directory(json!({"type": "discover", "query": query}))).await
    }

    pub async fn server_stats(&self) -> Result<()> {
        self.command(Command::Directory(json!({"type": "server_stats"}))).await
    }

    /// The time to the directory server and back, as a notice.
    pub async fn ping(&self) -> Result<()> {
        self.command(Command::Ping).await
    }

    /// Tells the server what it has to know, and our other computers the rest.
    pub async fn settings_changed(&self) -> Result<()> {
        self.command(Command::SettingsChanged).await
    }

    pub async fn pin(&self, group: &str, id: &str, pinned: bool) -> Result<()> {
        let kind = if pinned { "group_pin" } else { "group_unpin" };
        self.command(Command::Directory(json!({"type": kind, "group": group, "id": id}))).await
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
        self.command(Command::Open(name.to_owned())).await
    }

    pub async fn accept(&self, name: &str) -> Result<()> {
        self.command(Command::Accept(name.to_owned())).await
    }

    pub async fn say(&self, peer: &str, text: &str) -> Result<()> {
        self.message(peer, MessageOrder::Send { text: text.to_owned(), reply_to: None }).await
    }

    pub async fn message(&self, peer: &str, order: MessageOrder) -> Result<()> {
        self.command(Command::Message { peer: peer.to_owned(), order }).await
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

    /// `None` while the directory is offline.
    pub async fn ice_servers(&self) -> Result<Option<IceServers>> {
        let (answer, servers) = oneshot::channel();
        self.command(Command::IceServers(answer)).await?;
        servers.await.map_err(|_| Error::Closed)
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

/// A task that ends with its owner.
struct Background(tokio::task::JoinHandle<()>);

impl Drop for Background {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Online {
    writer: DirectoryWriter,
    /// Would hold the connection, and the server would think that we are still there.
    _reader: Background,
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
    /// Without a limit, so that a slow peer cannot hold up the client. The room takes everything at once.
    say: mpsc::UnboundedSender<ToPeer>,
    /// The peer's client can show a camera.
    camera: bool,
    /// False for a link that only carries group messages.
    shown: bool,
    peer: PeerIdentity,
}

enum ToPeer {
    Message(MessageOrder),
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
    Answered(PeerIdentity, String, Result<(Connecting, String)>, OwnedSemaphorePermit),
    GroupMessage {
        peer: String,
        group: String,
        id: String,
        text: String,
    },
    Connected(PeerIdentity, Result<Box<(Session, Link)>>),
    /// With the group messages that did not arrive.
    RoomEnded(String, u64, Vec<Value>),
}

struct State {
    server: Arc<Server>,
    backup: Value,
    events: mpsc::Sender<ClientEvent>,
    internal: mpsc::Sender<Internal>,
    online: Option<Online>,
    logins: u64,
    requests: HashMap<String, String>,
    asks: Asks,
    expected: HashMap<String, Expected>,
    offers: HashMap<String, Offer>,
    /// By lower-case name: how many more connections they may begin now.
    attempts: HashMap<String, Arc<Semaphore>>,
    rooms: HashMap<String, OpenRoom>,
    rooms_opened: u64,
    turn: Option<Turn>,
    groups: HashMap<String, Group>,
    /// Known from before the last login and not confirmed since. We may have been removed meanwhile.
    old_groups: HashSet<String>,
    outboxes: HashMap<String, Outbox>,
    transfers: HashMap<String, SharedTransfers>,
    pinged: Option<Instant>,
    check_groups: Option<Instant>,
    /// The next list is the answer to that.
    checking_groups: bool,
}

impl State {
    async fn run(
        mut self,
        first: Result<Directory>,
        mut from_user: mpsc::Receiver<Command>,
        mut tasks: mpsc::Receiver<Internal>,
    ) {
        match first {
            Ok(directory) => self.logged_in(directory).await,
            Err(error) => self.offline(error).await,
        }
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
            Command::Open(name) => {
                if self.online.is_some() {
                    self.asks.open(&name);
                }
                self.send(json!({"type": "open", "to": name})).await;
            }
            Command::Accept(name) => match self.requests.remove(&name.to_lowercase()) {
                Some(from) => {
                    if self.online.is_some() {
                        self.asks.accept(&from);
                    }
                    self.send(json!({"type": "accept", "from": from})).await;
                }
                None => self.notice(format!("no pending request from {name}")).await,
            },
            Command::Block { name, blocked } => {
                if let Err(error) = self.block(&name, blocked) {
                    return self.notice(error.to_string()).await;
                }
                self.notice(format!("{}: {name}", if blocked { "blocked" } else { "unblocked" })).await;
            }
            Command::Ping => {
                self.pinged = Some(Instant::now());
                self.send(json!({"type": "ping", "id": "asked"})).await;
            }
            Command::SettingsChanged => self.send_settings().await,
            Command::Message { peer, order } => {
                let typing = matches!(order, MessageOrder::Typing);
                let sent = match self.rooms.get(&peer.to_lowercase()) {
                    Some(room) if room.shown => room.say.send(ToPeer::Message(order)).is_ok(),
                    _ => false,
                };
                if !sent && !typing {
                    self.notice(format!("not sent: no open room with {peer}")).await;
                }
            }
            Command::Share { peer, signal } => {
                // Nothing to report when the room is gone: the share ends with it.
                if let Some(room) = self.rooms.get(&peer.to_lowercase()) {
                    let _ = room.say.send(ToPeer::Control(signal));
                }
            }
            Command::Transfer { peer, order } => {
                let sent = match self.rooms.get(&peer.to_lowercase()) {
                    Some(room) if room.shown => room.say.send(ToPeer::Transfer(order)).is_ok(),
                    _ => false,
                };
                if !sent {
                    self.notice(format!("open a room with {peer} first")).await;
                }
            }
            Command::Voice { peer, signal } => {
                let key = peer.to_lowercase();
                if let Some(room) = self.rooms.get(&key) {
                    let _ = room.say.send(ToPeer::Voice(signal));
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
                        let sent = room.say.send(ToPeer::Call { heard, sounds });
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
            Command::IceServers(answer) => {
                let _ = answer.send(self.online.is_some().then(|| self.ice_servers()));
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
        let reading = tokio::spawn(async move {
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
        self.old_groups = self.groups.keys().cloned().collect();
        self.online = Some(Online {
            writer: directory.writer,
            _reader: Background(reading),
            key: directory.key,
            login,
            heard: Instant::now(),
        });
        self.emit(ClientEvent::Online { version: directory.version }).await;
        self.send(self.backup.clone()).await;
        self.send_preferences().await;
        self.send(json!({"type": "sync_fetch"})).await;
        // Without the list, links from members of our groups would be refused.
        self.send(json!({"type": "group_list"})).await;
    }

    async fn directory_lost(&mut self, login: u64, error: Error) {
        if self.online.as_ref().is_none_or(|online| online.login != login) {
            return; // An older connection; already replaced.
        }
        self.offline(error).await;
    }

    async fn offline(&mut self, error: Error) {
        self.online = None;
        self.asks.directory_lost();
        self.checking_groups = false;
        self.emit(ClientEvent::Offline { reason: error.to_string() }).await;
        let (server, internal) = (self.server.clone(), self.internal.clone());
        tokio::spawn(async move {
            // Signed out meanwhile: nobody may come back online then.
            tokio::select! {
                result = reconnect(&server) => drop(internal.send(result).await),
                () = internal.closed() => {}
            }
        });
    }

    fn is_blocked(&self, name: &str) -> bool {
        let contacts = self.server.data.contacts(self.server.my_name(), &self.server.me.vault);
        contacts.is_ok_and(|contacts| contacts.is_blocked(name))
    }

    fn block(&mut self, name: &str, blocked: bool) -> Result<()> {
        let (me, vault) = (self.server.my_name(), &self.server.me.vault);
        let mut contacts = self.server.data.contacts(me, vault)?;
        contacts.set_blocked(name, blocked);
        self.server.data.save_contacts(me, vault, &contacts)?;
        if blocked {
            let key = name.to_lowercase();
            self.rooms.remove(&key);
            self.requests.remove(&key);
            self.asks.forget(&key);
            self.expected.remove(&key);
            self.outboxes.remove(&key);
            self.offers.retain(|_, offer| offer.peer.name.to_lowercase() != key);
        }
        Ok(())
    }

    async fn send_preferences(&mut self) {
        // An unreadable file is reported where it is changed.
        let Ok(settings) = self.server.data.checked_settings() else { return };
        let (dnd, invites) = (settings.on("do_not_disturb"), settings.on("allow_group_invites"));
        self.send(json!({"type": "preferences", "dnd": dnd, "allow_group_invites": invites})).await;
    }

    async fn send_settings(&mut self) {
        // They are saved and go out after the next login.
        if self.online.is_none() {
            return;
        }
        self.send_preferences().await;
        let Ok(settings) = self.server.data.checked_settings() else { return };
        let blob = self.server.me.vault.seal(settings.snapshot().to_string().as_bytes());
        self.send(json!({"type": "sync_put_settings", "blob": blob})).await;
    }

    async fn received_settings(&mut self, blob: Option<String>) {
        let Ok(settings) = self.server.data.checked_settings() else { return };
        let Some(blob) = blob else {
            // The first computer of this account. Before anything was changed there is nothing to say.
            if settings.updated() > 0 {
                self.send_settings().await;
            }
            return;
        };
        let snapshot = self.server.me.vault.open(&blob).ok().and_then(|plain| serde_json::from_slice(&plain).ok());
        let snapshot: Value = snapshot.unwrap_or_default();
        if let Some(newer) = settings.newer(&snapshot) {
            match self.server.data.replace_settings(&newer) {
                Ok(()) => {
                    self.send_preferences().await;
                    self.emit(ClientEvent::SettingsReceived).await;
                }
                Err(error) => self.notice(format!("settings were not saved: {error}")).await,
            }
        } else if snapshot["updated"].as_u64().is_none_or(|theirs| theirs < settings.updated()) {
            // Changed here while we were offline.
            self.send_settings().await;
        }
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
                if self.is_blocked(identity.name()) {
                    return self.notice(format!("ignored room request from blocked user {}", identity.name())).await;
                }
                if let Some(peer) = self.trusted(&identity).await {
                    self.requests.insert(peer.name.to_lowercase(), peer.name.clone());
                    self.emit(ClientEvent::RoomRequest { from: peer.name }).await;
                }
            }
            ServerPacket::Accepted(identity) => {
                if let Some(peer) = self.trusted(&identity).await {
                    let key = peer.name.to_lowercase();
                    if !self.asks.agreed(&key) {
                        let text = format!("ignored room from {0}: you did not ask for it (/open {0})", peer.name);
                        return self.notice(text).await;
                    }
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
                for group in groups.into_iter().filter(|group| harmless_name(&group.name)) {
                    let key = group.name.to_lowercase();
                    self.old_groups.remove(&key);
                    self.groups.insert(key, group);
                }
                if std::mem::take(&mut self.checking_groups) {
                    // The second list since the login. Whoever is only in the groups that are missing gets no answer any more.
                    for key in std::mem::take(&mut self.old_groups) {
                        if let Some(group) = self.groups.remove(&key) {
                            self.emit(ClientEvent::GroupLeft { group: group.name, kicked: true }).await;
                        }
                    }
                } else {
                    self.check_groups = Some(Instant::now() + CHECK_GROUPS);
                }
                let mut groups: Vec<Group> = self.groups.values().cloned().collect();
                groups.sort_by_key(|group| group.name.to_lowercase());
                self.emit(ClientEvent::Groups(groups)).await;
            }
            ServerPacket::GroupInvite { group, from } => self.emit(ClientEvent::GroupInvite { group, from }).await,
            ServerPacket::GroupLeft { group } => self.group_left(group, false).await,
            ServerPacket::GroupKicked { group } => self.group_left(group, true).await,
            ServerPacket::Waiting { to } => {
                self.asks.waiting(&to);
                self.notice(format!("waiting for {to} to accept")).await;
            }
            ServerPacket::Friends { users, requests } => self.emit(ClientEvent::Friends { users, requests }).await,
            ServerPacket::FriendRequest { from } => self.emit(ClientEvent::FriendRequest { from }).await,
            ServerPacket::FriendAdded { name } => self.emit(ClientEvent::FriendAdded { name }).await,
            ServerPacket::FriendRequestSent { to } => self.notice(format!("friend request sent to {to}")).await,
            ServerPacket::FriendDeclined { name } => self.notice(format!("friend request declined by {name}")).await,
            ServerPacket::FriendRemoved { name } => self.notice(format!("removed friend: {name}")).await,
            ServerPacket::Error { message } => {
                self.asks.error(&message);
                self.notice(format!("directory: {message}")).await;
            }
            ServerPacket::Discover { users } => self.emit(ClientEvent::Found(users)).await,
            ServerPacket::ServerStats(stats) => self.emit(ClientEvent::ServerStats(stats)).await,
            ServerPacket::SyncState { settings } => self.received_settings(settings).await,
            ServerPacket::Pong { id } => {
                if let Some(at) = self.pinged.take_if(|_| id == "asked") {
                    self.notice(format!("ping: {} ms", at.elapsed().as_millis())).await;
                }
            }
            ServerPacket::IdentityBackupSaved | ServerPacket::Other => {}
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
        self.trace(&format!("connect to {key}"), &key);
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

    /// For finding out why two people do not get connected: WIRE_DEBUG=1.
    fn trace(&self, what: &str, key: &str) {
        if std::env::var_os("WIRE_DEBUG").is_some() {
            let expected = self.expected.get(key).map(|expected| expected.answering.is_some());
            let (room, now) = (self.rooms.contains_key(key), unix_time() % 1000);
            eprintln!(
                "wire: {now} {what}; expected (answering): {expected:?}, room: {room}, offers: {}",
                self.offers.len()
            );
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
        self.trace(&format!("{kind} {} from {key}", id.get(..6).unwrap_or("")), &key);
        match kind {
            "answer" if self.offers.get(&id).is_some_and(|offer| offer.peer.name.to_lowercase() == key) => {
                let Some(Offer { peer, pending, .. }) = self.offers.remove(&id) else { return };
                match pending.accept(sdp) {
                    Ok(connecting) => self.shake_hands(peer, connecting, None),
                    Err(error) => self.notice(format!("could not connect to {from}: {error}")).await,
                }
            }
            // An answer contains our addresses. Only people whose room was accepted a moment ago and
            // members of our groups get one.
            "offer" | "ring" => {
                if !self.expected.contains_key(&key) {
                    let Some(member) = self.group_member(&key).cloned() else {
                        // Perhaps they have just joined. Offers are repeated.
                        self.check_groups.get_or_insert(Instant::now() + CHECK_GROUPS);
                        return;
                    };
                    let Some(peer) = self.trusted(&member).await else { return };
                    if kind == "ring" {
                        return self.connect(peer, false).await;
                    }
                    let until = Instant::now() + CONNECT_LIMIT;
                    self.expected.insert(key.clone(), Expected { identity: peer, until, room: false, answering: None });
                }
                let servers = self.ice_servers();
                self.attempts.retain(|_, free| free.available_permits() < MOST_ATTEMPTS);
                let free = self.attempts.entry(key.clone()).or_insert_with(|| Arc::new(Semaphore::new(MOST_ATTEMPTS)));
                let free = free.clone();
                let Some(expected) = self.expected.get_mut(&key) else { return };
                if kind == "ring" || expected.answering.as_ref() == Some(&id) {
                    return;
                }
                // Offers are repeated, so this one gets another chance.
                let Ok(attempt) = free.try_acquire_owned() else { return };
                expected.answering = Some(id.clone());
                let (peer, internal, sdp) = (expected.identity.clone(), self.internal.clone(), sdp.to_owned());
                tokio::spawn(async move {
                    let answer = link::answer(&sdp, &servers).await;
                    let _ = internal.send(Internal::Answered(peer, id, answer, attempt)).await;
                });
            }
            _ => {}
        }
    }

    /// `attempt` is given back when the connection stands or has failed.
    fn shake_hands(&self, peer: PeerIdentity, connecting: Connecting, attempt: Option<OwnedSemaphorePermit>) {
        let (server, internal) = (self.server.clone(), self.internal.clone());
        tokio::spawn(async move {
            let result = shake_hands(&server, &peer, connecting).await.map(Box::new);
            drop(attempt);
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
        if self.check_groups.is_some_and(|at| at <= now) {
            self.check_groups = None;
            if self.online.is_some() {
                self.checking_groups = true;
                self.send(json!({"type": "group_list"})).await;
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
            Internal::Answered(peer, id, Ok((connecting, sdp)), attempt) => {
                // Blocked while we looked for our addresses: they are not to learn them.
                if self.is_blocked(&peer.name) {
                    return;
                }
                self.send(json!({"type": "p2p_signal", "to": peer.name, "id": id, "kind": "answer", "sdp": sdp})).await;
                self.shake_hands(peer, connecting, Some(attempt));
            }
            Internal::GroupMessage { peer, group, id, text } => self.group_message(peer, &group, id, text).await,
            Internal::Connected(peer, Ok(connection)) => {
                self.trace(&format!("connected with {}", peer.name), &peer.name.to_lowercase());
                let (session, link) = *connection;
                self.open_room(peer, session, link).await;
            }
            Internal::Offered(peer, Err(error))
            | Internal::Answered(peer, _, Err(error), _)
            | Internal::Connected(peer, Err(error)) => {
                self.outbox_failed(&peer.name.to_lowercase());
                if self.expected.remove(&peer.name.to_lowercase()).is_some() {
                    self.notice(format!("could not connect to {}: {error}", peer.name)).await;
                }
            }
            Internal::RoomEnded(peer, number, lost) => {
                let key = peer.to_lowercase();
                self.keep_group_messages(&peer, lost).await;
                self.trace(&format!("link {number} with {key} ended"), &key);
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
        if self.is_blocked(&peer.name) {
            return; // Since the connection was begun.
        }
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
        let (say, lines) = mpsc::unbounded_channel();
        let number = self.rooms_opened;
        self.rooms.insert(key.clone(), OpenRoom { number, say, camera, shown, peer: peer.clone() });
        if shown {
            self.show_room(&key).await;
        }
        let (events, internal) = (self.events.clone(), self.internal.clone());
        tokio::spawn(async move {
            let (mut room, mut link) = (room, link);
            let ended = run_room(&mut room, &mut link, lines, &events, &internal).await;
            let (unsent, lost) = settle(&mut room, &link, ended, &events).await;
            for event in room.disconnected() {
                let _ = events.send(ClientEvent::Room { peer: peer.name.clone(), event }).await;
            }
            let _ = internal.send(Internal::RoomEnded(peer.name, number, lost)).await;
            let flush = async {
                for bytes in unsent {
                    if link.sender.send(bytes).await.is_err() {
                        return;
                    }
                }
            };
            let _ = timeout(FLUSH_LIMIT, flush).await;
        });
        self.deliver_group_messages(&key).await;
    }

    async fn show_room(&mut self, key: &str) {
        self.asks.opened(key);
        self.requests.remove(key);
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
                if let Err(mpsc::error::SendError(ToPeer::Control(frame))) = room.say.send(ToPeer::Control(frame)) {
                    outbox.frames.push_front(frame);
                    // The link has just ended.
                    return self.outbox_failed(key);
                }
            }
            if let Some(call) = outbox.call.take() {
                let _ = room.say.send(ToPeer::Voice(call));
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

    /// They go first when there is a link again.
    async fn keep_group_messages(&mut self, peer: &str, lost: Vec<Value>) {
        if lost.is_empty() || self.is_blocked(peer) {
            return;
        }
        let key = peer.to_lowercase();
        self.notice(format!(
            "{} not reach {peer} yet; trying again",
            counted(lost.len(), "group message did", "group messages did")
        ))
        .await;
        let outbox = self.outboxes.entry(key.clone()).or_default();
        lost.into_iter().rev().for_each(|frame| outbox.frames.push_front(frame));
        self.outbox_failed(&key);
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

/// After a drop the server can hold our old session for a while and refuse us with "already online" (PROTOCOL.md, "Dead
/// sessions"), so a refusal counts too. A changed key does not.
fn worth_repeating(error: &Error) -> bool {
    matches!(error, Error::Io(_) | Error::Closed | Error::Timeout | Error::Refused(_))
}

async fn reconnect(server: &Server) -> Internal {
    for attempt in 0.. {
        sleep(Duration::from_secs(RETRY_DELAYS[attempt.min(RETRY_DELAYS.len() - 1)])).await;
        match Directory::login(&server.data, &server.host, server.port, &server.me.identity).await {
            Ok(directory) => return Internal::LoggedIn(Box::new(directory)),
            Err(error) if worth_repeating(&error) => {}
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
    link.given += hello.len() as u64;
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

/// "1 message", "2 messages".
fn counted(count: usize, one: &str, more: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { more })
}

/// What the user wants to know about when it does not arrive.
enum Kept {
    Message(String),
    /// An edit, a reaction, a deleted message.
    Change,
    Group(Value),
}

/// How a room ended.
struct Ended {
    unsent: VecDeque<(Vec<u8>, Option<Kept>)>,
    /// Handed to the connection: after so many bytes in all.
    underway: VecDeque<(u64, Kept)>,
    /// The connection has ended, not the user.
    broken: bool,
}

/// Finds out what has not arrived and says so. Returns what can still be sent, and the group messages for another attempt.
async fn settle(
    room: &mut Room,
    link: &Link,
    ended: Ended,
    events: &mpsc::Sender<ClientEvent>,
) -> (Vec<Vec<u8>>, Vec<Value>) {
    let (unsent, waiting): (Vec<_>, Vec<_>) = ended.unsent.into_iter().unzip();
    if !ended.broken && !link.path.lost() {
        return (unsent, Vec::new()); // It is on its way.
    }
    let arrived = link.path.arrived();
    let underway = ended.underway.into_iter().filter(|(end, _)| *end > arrived).map(|(_, kept)| kept);
    let (mut messages, mut changes, mut group) = (Vec::new(), 0, Vec::new());
    for kept in underway.chain(waiting.into_iter().flatten()) {
        match kept {
            Kept::Message(id) => messages.push(id),
            Kept::Change => changes += 1,
            Kept::Group(frame) => group.push(frame),
        }
    }
    let peer = room.peer_name().to_owned();
    match room.undelivered(&messages) {
        Ok(messages) if messages + changes > 0 => {
            let _ = events.send(ClientEvent::NotDelivered { peer, messages, changes }).await;
        }
        Ok(_) => {}
        Err(error) => drop(events.send(ClientEvent::Notice(format!("history was not saved: {error}"))).await),
    }
    (unsent, group)
}

/// Ends with the connection or when the client drops its end of `lines`.
///
/// Nothing in here waits for the peer to take something: a room that does not read stops the connection from reading too, and
/// then the confirmations that would make room never arrive.
async fn run_room(
    room: &mut Room,
    link: &mut Link,
    mut lines: mpsc::UnboundedReceiver<ToPeer>,
    events: &mpsc::Sender<ClientEvent>,
    internal: &mpsc::Sender<Internal>,
) -> Ended {
    let peer = room.peer_name().to_owned();
    let mut decoder = std::mem::take(&mut link.unread);
    let mut call: Option<(Heard, mpsc::Receiver<Vec<u8>>)> = None;
    let mut unsent: VecDeque<(Vec<u8>, Option<Kept>)> = VecDeque::new();
    let mut underway: VecDeque<(u64, Kept)> = VecDeque::new();
    let path = link.path.clone();
    let mut long_lost: Option<Instant> = None;
    if room.session().has_cap(MOVES) {
        path.be_patient();
    }
    if room.session().has_cap(VOICE_CHANNEL) {
        link.voice.open();
    }
    let broken = loop {
        let arrived = path.arrived();
        while underway.front().is_some_and(|(end, _)| *end <= arrived) {
            underway.pop_front();
        }
        let (event, bytes, kept) = tokio::select! {
            // Our own user first, who may want to close the room. Then sound: it is little, and late sound is lost.
            biased;
            line = lines.recv() => match line {
                None => break false,
                Some(ToPeer::Control(control)) => {
                    let bytes = room.control_frame(&control).ok();
                    let kept = (control["kind"] == "group_message").then_some(Kept::Group(control));
                    (None, bytes, kept)
                }
                Some(ToPeer::Transfer(order)) => match room.transfer(order) {
                    Ok(bytes) => (None, Some(bytes), None),
                    Err(error) => (Some(ClientEvent::Notice(error.to_string())), None, None),
                },
                Some(ToPeer::Voice(signal)) => (None, room.voice_frame(&signal).ok(), None),
                Some(ToPeer::Call { heard, sounds }) => {
                    call = Some((heard, sounds));
                    (None, None, None)
                }
                Some(ToPeer::Message(order)) => {
                    let (new, typing) = (matches!(order, MessageOrder::Send { .. }), matches!(order, MessageOrder::Typing));
                    match room.order(order) {
                        // Nobody wants to hear later that somebody was typing.
                        Ok(_) if typing && path.lost() => (None, None, None),
                        Ok((bytes, done)) => {
                            let id = room.history().last().filter(|_| new).map(|record| Kept::Message(record.id.clone()));
                            (done.map(ClientEvent::Notice), Some(bytes), id.or((!typing).then_some(Kept::Change)))
                        }
                        Err(error) => (Some(ClientEvent::Notice(format!("error: {error}"))), None, None),
                    }
                }
            },
            () = path.changed() => {
                let news = if path.lost() { PathNews::Lost } else { PathNews::Back };
                long_lost = path.lost().then(|| Instant::now() + LONG_LOST);
                (Some(ClientEvent::Path { peer: peer.clone(), path: news }), None, None)
            }
            () = sleep_until(long_lost), if long_lost.is_some() => {
                long_lost = None;
                (Some(ClientEvent::Path { peer: peer.clone(), path: PathNews::StillLost }), None, None)
            }
            sound = next_sound(&mut call) => {
                let Some(sound) = sound else {
                    call = None;
                    continue;
                };
                let datagram = link.voice.ready();
                if let Ok(data) = room.audio_frame(&sound, datagram) {
                    if datagram {
                        let _ = link.voice.sender.try_send(data);
                    } else if let Ok(permit) = link.sender.try_reserve() {
                        link.given += data.len() as u64;
                        permit.send(data);
                    }
                }
                continue;
            }
            Some(data) = link.voice.receiver.recv() => {
                if let (Some((heard, _)), Ok(sound)) = (&mut call, room.receive_datagram(&data)) {
                    heard(sound);
                }
                continue;
            }
            permit = link.sender.reserve(), if !unsent.is_empty() => {
                let Ok(permit) = permit else { break true };
                if let Some((bytes, kept)) = unsent.pop_front() {
                    link.given += bytes.len() as u64;
                    underway.extend(kept.map(|kept| (link.given, kept)));
                    permit.send(bytes);
                }
                continue;
            }
            frame = next_frame(&mut link.receiver, &mut decoder), if unsent.len() < MOST_WAITING => match frame {
                Err(_) => break true, // Disconnected, or a stream that can no longer be followed.
                Ok(frame) => match room.receive(&frame) {
                    Ok(Received { event: Some(RoomEvent::GroupMessage { group, id, text }), .. }) => {
                        // Who is in which group is known to the client, not to the room.
                        let _ = internal.send(Internal::GroupMessage { peer: peer.clone(), group, id, text }).await;
                        (None, None, None)
                    }
                    Ok(Received { event: Some(RoomEvent::Audio(sound)), .. }) => {
                        if let Some((heard, _)) = &mut call {
                            heard(sound);
                        }
                        (None, None, None)
                    }
                    Ok(received) => (received.event.map(|event| ClientEvent::Room { peer: peer.clone(), event }), received.reply, None),
                    Err(error @ (Error::Io(_) | Error::Damaged(_))) => {
                        (Some(ClientEvent::Notice(format!("history was not saved: {error}"))), None, None)
                    }
                    Err(_) => (None, None, None), // One bad frame is dropped, the room stays open.
                },
            },
            // Files last, one piece at a time, so that everything else gets through in between.
            permit = link.sender.reserve(), if unsent.is_empty() && room.sending() => {
                let Ok(permit) = permit else { break true };
                let Ok(Received { event, reply }) = room.next_piece() else { break true };
                if let Some(bytes) = reply {
                    link.given += bytes.len() as u64;
                    permit.send(bytes);
                }
                (event.map(|event| ClientEvent::Room { peer: peer.clone(), event }), None, None)
            }
        };
        unsent.extend(bytes.map(|bytes| (bytes, kept)));
        if let Some(event) = event {
            let _ = events.send(event).await;
        }
    };
    Ended { unsent, underway, broken }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// What we say in a call. Waits forever while there is none.
async fn next_sound(call: &mut Option<(Heard, mpsc::Receiver<Vec<u8>>)>) -> Option<Vec<u8>> {
    match call {
        Some((_, sounds)) => sounds.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use wire_core::crypto::Vault;
    use wire_core::identity::Identity;
    use wire_core::session::Kind;

    use super::*;

    /// The slowest peer there can be: takes nothing at all, but goes on talking.
    #[tokio::test]
    async fn a_peer_who_takes_nothing_holds_up_neither_reading_nor_closing() {
        let folder = tempfile::tempdir().unwrap();
        let (a, b) = (Identity::from_keys("alice", [1; 32], [2; 32]), Identity::from_keys("bob", [3; 32], [4; 32]));
        let (ha, hb) = (Handshake::start(&a, 1000).unwrap(), Handshake::start(&b, 1000).unwrap());
        let (hello_a, hello_b) = (ha.hello().clone(), hb.hello().clone());
        let mut theirs = hb.finish(&b, &hello_a, "alice", 1000).unwrap();
        let history = DataDir::new(folder.path()).history("alice", "bob", &Vault::new(&[9; 32])).unwrap();
        let transfers = Arc::new(Mutex::new(Transfers::new(folder.path().join("got"))));
        let mut room = Room::new("alice", ha.finish(&a, &hello_b, "bob", 1000).unwrap(), history, transfers);
        let (mut link, _nothing_is_taken, to_us) = Link::for_test();
        let (say, lines) = mpsc::unbounded_channel();
        let ((events, mut shown), (internal, _tasks)) = (mpsc::channel(256), mpsc::channel(256));
        let running =
            tokio::spawn(async move { run_room(&mut room, &mut link, lines, &events, &internal).await.unsent.len() });
        let limit = Duration::from_secs(10);
        let talk = async {
            for n in 0..50 {
                // Every one of them wants an answer from us.
                let wire = theirs.seal_message(&n.to_string(), &new_id().unwrap(), None).unwrap();
                to_us.send(wire).await.unwrap();
                let Some(ClientEvent::Room { event: RoomEvent::Message { text, .. }, .. }) = shown.recv().await else {
                    panic!()
                };
                assert_eq!(text, n.to_string());
            }
            // Something that is no answer comes through as well.
            to_us.send(theirs.seal_json(Kind::Control, &json!({"kind": "typing"})).unwrap()).await.unwrap();
            assert!(matches!(shown.recv().await, Some(ClientEvent::Room { event: RoomEvent::Typing, .. })));
        };
        timeout(limit, talk).await.expect("the room no longer reads");
        drop(say);
        let unsent = timeout(limit, running).await.expect("the room does not close").unwrap();
        assert!(unsent > 40, "{unsent}");
    }
}
