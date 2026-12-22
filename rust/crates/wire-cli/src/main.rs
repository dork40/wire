//! Minimal Wire client: sign up, log in, friends, open a room, chat.
//! It uses Wire's normal data folder, so point XDG_DATA_HOME somewhere else for experiments.
mod share;

use std::io::{BufRead, IsTerminal};

use tokio::sync::mpsc;
use wire_core::directory::Directory;
use wire_core::identity::{Account, Unlocked};
use wire_core::room::RoomEvent;
use wire_core::store::{DataDir, Record};
use wire_core::{Error, Result, printable};
use wire_p2p::client::{Client, ClientEvent};

use share::{News, Shares};

const HELP: &str = "\
signup <name>                          create an account on this computer
login <name>                           sign in
/friends                               list friends and requests
/friend add|accept|decline|remove <n>  manage friends
/open <name>                           ask someone to open a room
/accept <name>                         accept a room request
/exit                                  close the room or group
/group list | create <group> <people>  your groups, start one
/group open|accept|leave <group>
/group invite|kick|admin|member <group> <person>
/share                                 share your screen with the person in the room
/share windows                         list the windows you can share
/share --window <number or title>      share one window
/share --monitor <number or name>      share another display
/share --res 1080p --fps 60            fixed size and speed instead of automatic
/share accept|decline <code>           answer someone else's share
/share stop                            end your share, not the one you watch
/share leave                           stop watching
/share pause | resume | stats | status
/share outline on|off                  the coloured line Windows draws around what you share
/camera list | pick <number>           choose a camera
/camera on                             offer your camera; it goes on when they accept
/camera off                            switch it off
/camera accept|decline <code>          answer someone else's camera
/camera leave                          stop watching it
/codec                                 the video codec for computers without a video engine
/quit                                  leave Wire
Inside a room, everything without / is sent as a message.";

const DEFAULT_SERVER: (&str, u16) = ("wirecmd.ddns.net", 47666);

/// Reads stdin on its own thread, one line per request. Without a request the thread does not
/// touch the terminal, so a password prompt never competes with it for the input.
struct Lines {
    ask: std::sync::mpsc::Sender<()>,
    lines: mpsc::Receiver<String>,
    asked: bool,
}

impl Lines {
    fn new() -> Lines {
        let (ask, asked) = std::sync::mpsc::channel();
        let (sender, lines) = mpsc::channel(1);
        std::thread::spawn(move || {
            while asked.recv().is_ok() {
                let mut line = String::new();
                match std::io::stdin().lock().read_line(&mut line) {
                    Ok(1..) if sender.blocking_send(line.trim_end_matches(['\r', '\n']).to_owned()).is_ok() => {}
                    _ => return,
                }
            }
        });
        Lines { ask, lines, asked: false }
    }

    /// `None` at the end of the input. Can be cancelled without losing a line.
    async fn next(&mut self) -> Option<String> {
        if !self.asked {
            self.ask.send(()).ok()?;
            self.asked = true;
        }
        let line = self.lines.recv().await;
        self.asked = false;
        line
    }
}

struct App {
    lines: Lines,
    client: Option<(Client, mpsc::Receiver<ClientEvent>)>,
    room: Option<Place>,
    show_groups: bool,
    shares: Shares,
    news: mpsc::UnboundedReceiver<News>,
}

/// Where a line without a command goes.
enum Place {
    Person(String),
    Group(String),
}

#[tokio::main]
async fn main() {
    println!("wire-rs {}\ntype /help", env!("CARGO_PKG_VERSION"));
    share::use_codec_setting();
    let (shares, news) = Shares::new();
    let mut app = App { lines: Lines::new(), client: None, room: None, show_groups: false, shares, news };
    while let Some(input) = app.next().await {
        match input {
            Input::Event(event) => app.show(event).await,
            Input::News(news) => {
                if let Some((client, _)) = &app.client {
                    app.shares.news(client, news).await;
                }
            }
            Input::Line(line) if line == "/quit" || line == "quit" => break,
            Input::Line(line) => {
                if let Err(error) = app.line(&line).await {
                    println!("error: {error}");
                }
            }
        }
    }
    // Releases the screen and the camera first.
    drop(app.shares);
    // Dropping the client closes the rooms; give the goodbye a moment to leave.
    if app.client.take().is_some() {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

enum Input {
    Line(String),
    Event(ClientEvent),
    News(News),
}

impl App {
    async fn next(&mut self) -> Option<Input> {
        let Some((_, events)) = &mut self.client else {
            return self.lines.next().await.map(|line| Input::Line(line.trim().to_owned()));
        };
        tokio::select! {
            line = self.lines.next() => line.map(|line| Input::Line(line.trim().to_owned())),
            event = events.recv() => event.map(Input::Event),
            Some(news) = self.news.recv() => Some(Input::News(news)),
        }
    }

    async fn line(&mut self, line: &str) -> Result<()> {
        if line.is_empty() {
            return Ok(());
        }
        if let (Some(room), Some((client, _)), false) = (&self.room, &self.client, line.starts_with('/')) {
            return match room {
                Place::Person(name) => client.say(name, line).await,
                Place::Group(name) => client.say_group(name, line).await,
            };
        }
        let mut words = line.trim_start_matches('/').split_whitespace();
        if line.starts_with("/group") {
            return self.group_command(&words.skip(1).collect::<Vec<_>>()).await;
        }
        if let Some(command @ ("share" | "camera")) = words.clone().next() {
            let (client, _) = self.client.as_ref().ok_or(Error::Invalid("sign in first; /help shows the commands"))?;
            let room = match &self.room {
                Some(Place::Person(name)) => Some(name.as_str()),
                _ => None,
            };
            let rest = line.trim_start_matches('/').strip_prefix(command).unwrap_or_default();
            return match command {
                "camera" => self.shares.camera(client, room, rest).await,
                _ => self.shares.command(client, room, rest).await,
            };
        }
        let words = (words.next().unwrap_or_default(), words.next(), words.next());
        match words {
            ("help", ..) => println!("{HELP}"),
            ("codec", word, None) => share::codec_command(word)?,
            ("signup", Some(name), None) => self.signup(name).await?,
            ("login", Some(name), None) => self.login(name).await?,
            _ => self.online_command(words).await?,
        }
        Ok(())
    }

    async fn online_command(&mut self, words: (&str, Option<&str>, Option<&str>)) -> Result<()> {
        let (client, _) = self.client.as_ref().ok_or(Error::Invalid("sign in first; /help shows the commands"))?;
        match words {
            ("friends", None, None) => client.friends().await,
            ("friend", Some("add"), Some(name)) => client.add_friend(name).await,
            ("friend", Some("accept"), Some(name)) => client.answer_friend(name, true).await,
            ("friend", Some("decline"), Some(name)) => client.answer_friend(name, false).await,
            ("friend", Some("remove"), Some(name)) => client.remove_friend(name).await,
            ("open", Some(name), None) => client.open(name).await,
            ("accept", Some(name), None) => client.accept(name).await,
            ("exit", None, None) => match self.room.take() {
                Some(Place::Person(name)) => client.close(&name).await,
                Some(Place::Group(_)) => {
                    println!("group closed");
                    Ok(())
                }
                None => Err(Error::Invalid("no chat is open")),
            },
            _ => Err(Error::Invalid("unknown command; type /help")),
        }
    }

    async fn group_command(&mut self, words: &[&str]) -> Result<()> {
        let (client, _) = self.client.as_ref().ok_or(Error::Invalid("sign in first; /help shows the commands"))?;
        match words {
            ["list"] => {
                self.show_groups = true;
                client.groups().await
            }
            ["create", name, members @ ..] => client.create_group(name, members).await,
            ["open", name] => client.open_group(name).await,
            ["accept", name] => client.accept_group(name).await,
            ["leave", name] => client.leave_group(name).await,
            ["invite", name, member] => client.invite_to_group(name, member).await,
            ["kick", name, member] => client.kick_from_group(name, member).await,
            [role @ ("admin" | "member"), name, member] => client.set_group_admin(name, member, *role == "admin").await,
            _ => Err(Error::Invalid("unknown group command; type /help")),
        }
    }

    async fn password(&mut self, prompt: &str) -> Result<String> {
        if std::io::stdin().is_terminal() {
            let prompt = prompt.to_owned();
            return blocking(move || Ok(rpassword::prompt_password(prompt)?)).await;
        }
        println!("{prompt}");
        self.lines.next().await.ok_or(Error::Closed)
    }

    async fn signup(&mut self, name: &str) -> Result<()> {
        let data = DataDir::new(DataDir::default_path()?);
        if data.accounts()?.contains_key(&name.to_lowercase()) {
            return Err(Error::Invalid("that username already exists on this computer"));
        }
        let password = self.password("password: ").await?;
        if password != self.password("again: ").await? {
            return Err(Error::Invalid("passwords do not match"));
        }
        let owned = name.to_owned();
        let (account, _) = blocking(move || Account::create(&owned, &password)).await?;
        data.save_account(&account)?;
        println!("made user {name}");
        Ok(())
    }

    async fn login(&mut self, name: &str) -> Result<()> {
        if self.client.is_some() {
            return Err(Error::Invalid("already signed in"));
        }
        let data = DataDir::new(DataDir::default_path()?);
        let (host, port) = data.server()?.unwrap_or((DEFAULT_SERVER.0.to_owned(), DEFAULT_SERVER.1));
        let password = self.password("password: ").await?;
        let account = match data.accounts()?.remove(&name.to_lowercase()) {
            Some(account) => account,
            None => {
                let account = Directory::restore(&data, &host, port, name, &password).await?;
                data.save_account(&account)?;
                println!("encrypted identity restored to this computer");
                account
            }
        };
        let locked = account.clone();
        let me: Unlocked = blocking(move || locked.unlock(&password)).await?;
        println!("signed in as {}", account.name);
        self.client = Some(Client::start(data, &host, port, &account, me).await?);
        Ok(())
    }

    async fn show(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Online { version } => println!("username directory online (server {})", printable(&version)),
            ClientEvent::Offline { reason } => {
                println!("directory disconnected ({reason}); reconnecting in the background")
            }
            ClientEvent::RoomRequest { from } => println!("{from} wants to open a room. Type: /accept {from}"),
            ClientEvent::FriendRequest { from } => println!("friend request from {from}: /friend accept {from}"),
            ClientEvent::FriendAdded { name } => println!("friends with {name}"),
            ClientEvent::Friends { users, requests } => {
                println!("FRIENDS");
                for user in users {
                    println!("  {}  [{}]", user.name, if user.online { "online" } else { "offline" });
                }
                for name in requests {
                    println!("friend request from {name}: /friend accept {name}");
                }
            }
            ClientEvent::RoomOpen { peer, fingerprint, safety_number, history } => {
                println!("connected: {peer}  fingerprint: {fingerprint}");
                println!("safety number: {safety_number}");
                for record in &history[history.len().saturating_sub(30)..] {
                    println!("{}", render(record));
                }
                println!("room open: {peer} (type normally; /help for commands)");
                self.room = Some(Place::Person(peer));
            }
            ClientEvent::RoomClosed { peer } => {
                println!("{peer} disconnected");
                self.shares.peer_left(&peer).await;
                self.room
                    .take_if(|room| matches!(room, Place::Person(name) if name.to_lowercase() == peer.to_lowercase()));
            }
            ClientEvent::Room { peer, event } => match event {
                RoomEvent::Message { text, .. } => println!("{peer} > {}", printable(&text)),
                RoomEvent::Read { id } => println!("read by {peer} ({})", &id[..6]),
                RoomEvent::Edited { text, .. } => println!("{peer} edited a message: {}", printable(&text)),
                RoomEvent::Deleted { .. } => println!("{peer} deleted a message"),
                RoomEvent::Reacted { reaction, .. } => println!("{peer} reacted {}", printable(&reaction)),
                RoomEvent::Declined(what) => {
                    println!("{peer} offered a {what}; this version cannot do that yet, declined")
                }
                RoomEvent::Share(signal) => {
                    if let Some((client, _)) = &self.client {
                        self.shares.signal(client, &peer, signal).await;
                    }
                }
                RoomEvent::Typing | RoomEvent::GroupMessage { .. } => {}
            },
            ClientEvent::Groups(groups) => {
                // The list also comes after every change somebody makes.
                if std::mem::take(&mut self.show_groups) {
                    println!("GROUPS");
                    for group in groups {
                        let online = group.members.iter().filter(|member| member.online).count();
                        println!("  {}  [{online}/{} online]", printable(&group.name), group.members.len());
                    }
                }
            }
            ClientEvent::GroupInvite { group, from } => {
                println!("{from} invited you to group {}: /group accept {}", printable(&group), printable(&group));
            }
            ClientEvent::GroupLeft { group, kicked } => {
                println!("{} {}", if kicked { "you were removed from group" } else { "left group" }, printable(&group));
                self.room
                    .take_if(|room| matches!(room, Place::Group(name) if name.to_lowercase() == group.to_lowercase()));
            }
            ClientEvent::GroupOpen { group, history } => {
                for member in &group.members {
                    let state = if member.online { "online" } else { "offline" };
                    println!("  {} [{state} {}]", printable(member.identity.name()), printable(&member.role));
                }
                for record in &history[history.len().saturating_sub(30)..] {
                    println!("{}", render(record));
                }
                println!("group open: {} (type normally; /exit closes it)", printable(&group.name));
                self.room = Some(Place::Group(group.name));
            }
            ClientEvent::GroupMessage { group, from, text } => {
                println!("[{}] {from} > {}", printable(&group), printable(&text));
            }
            ClientEvent::Notice(text) => println!("{}", printable(&text)),
        }
    }
}

fn render(record: &Record) -> String {
    let text = if record.deleted { "[deleted]".to_owned() } else { printable(&record.text) };
    format!("{} > {text}", printable(&record.from))
}

/// Password hashing and terminal input would block the network tasks.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|_| Error::Invalid("internal error"))?
}
