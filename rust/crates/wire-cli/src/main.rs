//! The terminal client. It uses Wire's normal data folder, so point XDG_DATA_HOME somewhere else for experiments.
#[macro_use]
mod screen;
mod diagnose;
mod files;
mod help;
mod menu;
mod notify;
mod share;
mod show;
mod voice;

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use wire_core::crypto::fingerprint;
use wire_core::directory::{Directory, Group};
use wire_core::identity::{Account, Unlocked};
use wire_core::room::MessageOrder;
use wire_core::store::{DEFAULT_SERVER, DataDir, find_message, parse_server};
use wire_core::{Error, Result, printable};
use wire_p2p::client::{Client, ClientEvent};

use files::Files;
use menu::{Menu, Step};
use screen::{Input, Lines};
use share::Shares;
use voice::Calls;

const SIGN_IN: Error = Error::Invalid("sign in first; /help shows the commands");
/// While a call or somebody typing keeps the line above the prompt changing.
const STATUS_EVERY: Duration = Duration::from_millis(400);
const TYPING_EVERY: Duration = Duration::from_secs(2);
const TYPING_LASTS: Duration = Duration::from_secs(5);

/// Where a line without a command goes.
#[derive(Clone, Debug, PartialEq)]
enum Place {
    Person(String),
    Group(String),
}

/// Someone we are connected with.
struct Connected {
    name: String,
    fingerprint: String,
    safety_number: String,
}

struct SignedIn {
    client: Client,
    events: mpsc::Receiver<ClientEvent>,
    account: Account,
}

struct App {
    lines: Lines,
    signed_in: Option<SignedIn>,
    place: Option<Place>,
    /// By lower-case name.
    rooms: BTreeMap<String, Connected>,
    groups: Vec<Group>,
    /// The user has asked for them. The list also comes after every change somebody else makes.
    show_groups: bool,
    typing: HashMap<String, Instant>,
    typed: Option<Instant>,
    menu: Option<Menu>,
    shares: Shares,
    news: mpsc::UnboundedReceiver<share::News>,
    calls: Calls,
    call_news: mpsc::UnboundedReceiver<voice::News>,
    files: Files,
}

enum Next {
    Typed(Input),
    Event(ClientEvent),
    Share(share::News),
    Call(voice::News),
    Status,
}

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["--version" | "-V"] => return println!("wire {}", env!("CARGO_PKG_VERSION")),
        ["--help" | "-h", ref topic @ ..] => {
            use std::io::IsTerminal;
            let terminal = std::io::stdout().is_terminal();
            let width =
                crossterm::terminal::size().ok().filter(|_| terminal).map_or(usize::MAX, |(width, _)| width.into());
            return println!("{}", help::show(&topic.join(" "), width, screen::Style(terminal)));
        }
        ["talk", word] => {
            if let Err(error) = voice::talk(word) {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
        _ => {
            eprintln!("use: wire | wire talk on|off|toggle | wire --help [command] | wire --version");
            std::process::exit(2);
        }
    }
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => {
            eprintln!("wire could not start: {error}");
            std::process::exit(1);
        }
    }
}

/// Resolves when the system wants the program to end, so that friends hear a goodbye.
async fn told_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let (Ok(mut stop), Ok(mut closed)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) {
            tokio::select! {
                _ = stop.recv() => {}
                _ = closed.recv() => {}
            }
            return;
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_close, ctrl_logoff, ctrl_shutdown};
        // After this Windows waits about five seconds at most.
        if let (Ok(mut closed), Ok(mut left), Ok(mut off)) = (ctrl_close(), ctrl_logoff(), ctrl_shutdown()) {
            tokio::select! {
                _ = closed.recv() => {}
                _ = left.recv() => {}
                _ = off.recv() => {}
            }
            return;
        }
    }
    std::future::pending().await
}

async fn run() {
    let copy = match data().and_then(|data| data.copy_from_before()) {
        Ok(copy) => copy,
        Err(error) => {
            eprintln!(
                "Your data from Wire 1.x could not be copied, so nothing was changed: {error}\nMake room for it, or copy the \
                 folder {} yourself to the same name with -before-2.0 at the end. Then start Wire again.",
                DataDir::default_path().map_or_else(|_| "wire".into(), |path| path.display().to_string())
            );
            std::process::exit(1);
        }
    };
    share::use_codec_setting();
    let (shares, news) = Shares::new();
    let (calls, call_news) = Calls::new();
    calls.listen_for_keys();
    let (lines, _restore) = Lines::new();
    say!("Wire {}\ntype /help", env!("CARGO_PKG_VERSION"));
    if let Some(copy) = copy {
        say!(
            "Your account, contacts, history and settings from Wire 1.x are used on. A copy of how they were: {}",
            copy.display()
        );
    }
    if data().and_then(|data| data.accounts()).is_ok_and(|accounts| accounts.is_empty()) {
        say!(
            "New here? Type /signup and a name to create an account on this computer. It asks for a password, and nobody can \
             reset that for you.\nThen /open and the name of somebody who is online asks them to chat. /quit ends Wire."
        );
    }
    diagnose::look_for_update();
    let mut app = App {
        lines,
        signed_in: None,
        place: None,
        rooms: BTreeMap::new(),
        groups: Vec::new(),
        show_groups: false,
        typing: HashMap::new(),
        typed: None,
        menu: None,
        shares,
        news,
        calls,
        call_news,
        files: Files::default(),
    };
    let mut stop = std::pin::pin!(told_to_stop());
    loop {
        let next = tokio::select! {
            next = app.next() => next,
            () = &mut stop => break,
        };
        match next {
            Next::Typed(Input::End) => break,
            Next::Typed(Input::Line(line)) => match app.line(line.trim()).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => say!("error: {error}"),
            },
            Next::Typed(Input::Typing) => app.tell_typing().await,
            Next::Typed(Input::Microphone) => {
                if let Err(error) = app.calls.switch_microphone().await {
                    say!("error: {error}");
                }
                app.status();
            }
            Next::Typed(Input::Key(key)) => {
                if let Err(error) = app.menu_key(key).await {
                    app.menu = None;
                    screen::close_menu();
                    say!("error: {error}");
                }
            }
            Next::Event(event) => app.show(event).await,
            Next::Share(news) => {
                if let Some(SignedIn { client, .. }) = &app.signed_in {
                    app.shares.news(client, news).await;
                }
            }
            Next::Call(news) => {
                if let Some(SignedIn { client, .. }) = &app.signed_in {
                    app.calls.news(client, news).await;
                }
            }
            Next::Status => app.status(),
        }
    }
    // Releases the screen, the camera and the microphone first. Then the rooms close; give the goodbye a moment to leave.
    if app.sign_out().await {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

impl App {
    async fn next(&mut self) -> Next {
        // Also once more after the last call, or its line would stay.
        let busy = !self.typing.is_empty() || self.calls.active() || screen::has_status();
        let busy = busy && screen::is_terminal();
        let Some(SignedIn { events, .. }) = &mut self.signed_in else {
            return Next::Typed(self.lines.next().await);
        };
        tokio::select! {
            input = self.lines.next() => Next::Typed(input),
            Some(event) = events.recv() => Next::Event(event),
            Some(news) = self.news.recv() => Next::Share(news),
            Some(news) = self.call_news.recv() => Next::Call(news),
            () = tokio::time::sleep(STATUS_EVERY), if busy => Next::Status,
        }
    }

    fn client(&self) -> Result<&Client> {
        self.signed_in.as_ref().map(|signed_in| &signed_in.client).ok_or(SIGN_IN)
    }

    /// Who is typing and who is speaking.
    fn status(&mut self) {
        self.typing.retain(|_, until| *until > Instant::now());
        let typing = self.typing.keys().min().map(|name| format!(" {name} is typing...")).unwrap_or_default();
        let voice = self.calls.label();
        screen::set_status(
            &[typing, voice].into_iter().filter(|text| !text.is_empty()).collect::<Vec<_>>().join("  |"),
        );
    }

    async fn tell_typing(&mut self) {
        if let (Some(Place::Person(peer)), Ok(client)) = (&self.place, self.client())
            && self.typed.is_none_or(|at| at.elapsed() >= TYPING_EVERY)
        {
            let _ = client.message(peer, MessageOrder::Typing).await;
            self.typed = Some(Instant::now());
        }
    }

    /// The person in the open room.
    fn person(&self) -> Option<&str> {
        match &self.place {
            Some(Place::Person(name)) => Some(name),
            _ => None,
        }
    }

    fn connected(&self, name: &str) -> Option<&Connected> {
        self.rooms.get(&name.to_lowercase())
    }

    fn group(&self, name: &str) -> Result<&Group> {
        let name = name.to_lowercase();
        let group = self.groups.iter().find(|group| group.name.to_lowercase() == name);
        group.ok_or(Error::Invalid("unknown group; use /group list first"))
    }

    /// False ends the program.
    async fn line(&mut self, line: &str) -> Result<bool> {
        if line.is_empty() || line == "/" {
            return Ok(true);
        }
        if let (Some(place), false) = (&self.place, line.starts_with('/')) {
            self.typed = None;
            match place {
                Place::Person(name) => self.client()?.say(name, line).await?,
                Place::Group(name) => self.client()?.say_group(name, line).await?,
            }
            return Ok(true);
        }
        let line = line.strip_prefix('/').unwrap_or(line);
        let (command, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        let words: Vec<&str> = rest.split_whitespace().collect();
        match command {
            "quit" => return Ok(false),
            "help" => say!("{}", help::show(rest, screen::size().0, screen::Style(screen::is_terminal()))),
            "signup" => self.sign_up(rest).await?,
            "login" => self.log_in(rest).await?,
            "logout" => {
                let name = self.client()?.name().to_owned();
                self.sign_out().await;
                say!("signed out of {name}");
            }
            "settings" | "setting" => return self.settings_command(&words).await,
            "private" | "public" => self.server_command(command, rest).await?,
            "diagnose" => {
                let network = match words[..] {
                    [] => false,
                    ["network"] => true,
                    _ => return Err(Error::Invalid("use: /diagnose or /diagnose network")),
                };
                diagnose::diagnose(self.client().ok(), network).await?;
            }
            "checkupdate" => {
                let _ = tokio::task::spawn_blocking(|| diagnose::check_for_update(false)).await;
            }
            "update" => {
                // A download takes a while; chats and calls go on meanwhile.
                std::thread::spawn(|| {
                    if let Err(error) = diagnose::install_update() {
                        say!("the update failed: {error}");
                    }
                });
            }
            "testnotify" => {
                notify::show("Wire notifications are working.")?;
                say!("sent a test notification");
            }
            "preview" => files::preview_video(rest)?,
            "codec" if words.len() < 2 => share::codec_command(words.first().copied())?,
            "share" | "camera" => {
                let (client, room) = (self.client()?.clone(), self.person().map(str::to_owned));
                match command {
                    "camera" => self.shares.camera(&client, room.as_deref(), rest).await?,
                    _ => self.shares.command(&client, room.as_deref(), rest).await?,
                }
            }
            "voice" => {
                let before = settings_time();
                self.calls.command(&words).await?;
                self.status();
                if let (true, Ok(client)) = (settings_time() != before, self.client()) {
                    client.settings_changed().await?;
                }
            }
            "mute" | "unmute" if rest.is_empty() => {
                self.calls.command(&[command]).await?;
                self.status();
            }
            "call" | "acceptcall" | "declinecall" | "hangup" => {
                let done = self.call_command(command, &words).await;
                self.status();
                done?;
            }
            "file" | "image" => {
                let client = self.client()?.clone();
                self.files.command(&client, command, &words).await?;
            }
            "send" | "sendfile" => {
                let client = self.client()?;
                let peer = self.person().ok_or(Error::Invalid("open a room before sending a file"))?;
                if rest.is_empty() {
                    return Err(Error::Invalid("use: /send <file, image, video, or folder path>"));
                }
                self.files.send(client, peer, rest).await?;
            }
            "group" => self.group_command(&words).await?,
            "reply" | "react" | "edit" | "delete" => self.message_command(command, rest).await?,
            "friend" | "friends" | "block" | "unblock" | "blocked" | "discover" | "identity" | "fingerprint"
            | "safety" | "server" | "ping" => self.people_command(command, &words).await?,
            _ => self.chat_command(command, rest, &words).await?,
        }
        Ok(true)
    }

    async fn chat_command(&mut self, command: &str, rest: &str, words: &[&str]) -> Result<()> {
        let blocked = |name: &str| self.client()?.contacts().map(|contacts| contacts.is_blocked(name));
        match (command, words) {
            ("open", [name]) => {
                if blocked(name)? {
                    return Err(Error::Invalid("unblock that user before opening a room"));
                }
                self.client()?.open(name).await
            }
            ("accept", [name]) => {
                if blocked(name)? {
                    return Err(Error::Invalid("unblock that user before accepting"));
                }
                self.client()?.accept(name).await
            }
            ("peers", []) => {
                if self.rooms.is_empty() {
                    say!("no peers");
                }
                for Connected { name, .. } in self.rooms.values() {
                    say!("  {name}{}", if self.person() == Some(name) { "  (current chat)" } else { "" });
                }
                Ok(())
            }
            ("room", [name]) => {
                let name = self.connected(name).ok_or(Error::Invalid("not connected to that user"))?.name.clone();
                say!("room open: {name}");
                self.place = Some(Place::Person(name));
                Ok(())
            }
            ("msg", [name, _, ..]) => {
                let peer = self.connected(name).ok_or(Error::Invalid("not connected to that user"))?;
                let text = rest.split_once(char::is_whitespace).map_or("", |(_, text)| text.trim());
                self.client()?.say(&peer.name, text).await
            }
            ("dnd", [word]) if matches!(word.to_lowercase().as_str(), "on" | "off") => {
                let quiet = word.eq_ignore_ascii_case("on");
                data()?.change_settings(|settings| drop(settings.insert("do_not_disturb".into(), quiet.into())))?;
                if let Some(SignedIn { client, .. }) = &self.signed_in {
                    client.settings_changed().await?;
                }
                say!("do not disturb: {}", if quiet { "on, no notifications and no sounds" } else { "off" });
                Ok(())
            }
            ("dnd", _) => Err(Error::Invalid("use: /dnd on | off")),
            ("leave", []) => {
                say!("{}", if matches!(self.place, Some(Place::Group(_))) { "group closed" } else { "room closed" });
                self.place = None;
                Ok(())
            }
            ("exit", []) => {
                match self.place.take() {
                    Some(Place::Person(name)) => {
                        self.rooms.remove(&name.to_lowercase());
                        self.client()?.close(&name).await?;
                        say!("chat closed");
                    }
                    Some(Place::Group(_)) => say!("group chat closed"),
                    None => say!("no chat is open"),
                }
                Ok(())
            }
            ("history", [name]) => self.show_history(name, false),
            ("history", [name, "ids"]) => self.show_history(name, true),
            ("search", [_, ..]) => self.search(rest),
            ("open", _) => Err(Error::Invalid("use: /open <username>")),
            ("accept", _) => Err(Error::Invalid("use: /accept <username>")),
            ("room", _) => Err(Error::Invalid("use: /room <username>")),
            ("msg", _) => Err(Error::Invalid("use: /msg <username> <text>")),
            ("history", _) => Err(Error::Invalid("use: /history <username> [ids]")),
            ("search", _) => Err(Error::Invalid("use: /search <words>")),
            _ => Err(Error::Invalid("unknown command; open a chat to send messages, or type /help")),
        }
    }

    async fn message_command(&mut self, command: &str, rest: &str) -> Result<()> {
        let peer = self.person().ok_or(Error::Invalid("open a room first"))?;
        let (code, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let (code, text) = (code.to_owned(), text.trim().to_owned());
        if code.is_empty() || (text.is_empty() && command != "delete") {
            return Err(Error::Invalid(match command {
                "reply" => "use: /reply <message-code> <text>",
                "react" => "use: /react <message-code> <emoji>",
                "edit" => "use: /edit <message-code> <text>",
                _ => "use: /delete <message-code>",
            }));
        }
        let order = match command {
            "reply" => MessageOrder::Send { text, reply_to: Some(code) },
            "react" => MessageOrder::React { code, reaction: text },
            "edit" => MessageOrder::Edit { code, text },
            _ => MessageOrder::Delete { code },
        };
        self.client()?.message(peer, order).await
    }

    async fn people_command(&mut self, command: &str, words: &[&str]) -> Result<()> {
        let client = self.client()?;
        match (command, words) {
            ("friends", []) => client.friends().await,
            ("friend", ["add", name]) => client.add_friend(name).await,
            ("friend", ["accept", name]) => client.answer_friend(name, true).await,
            ("friend", ["decline", name]) => client.answer_friend(name, false).await,
            ("friend", ["remove", name]) => client.remove_friend(name).await,
            ("block", [name]) => {
                client.set_blocked(name, true).await?;
                if self.person().is_some_and(|person| person.to_lowercase() == name.to_lowercase()) {
                    self.place = None;
                }
                self.rooms.remove(&name.to_lowercase());
                Ok(())
            }
            ("unblock", [name]) => client.set_blocked(name, false).await,
            ("blocked", []) => {
                let contacts = client.contacts()?;
                let names: Vec<String> = contacts.blocked().iter().map(|name| printable(name)).collect();
                say!("{}", if names.is_empty() { "no blocked users".into() } else { names.join("\n") });
                Ok(())
            }
            ("discover", _) => client.discover(&words.join(" ")).await,
            ("identity", []) => {
                say!("{}", fingerprint(&client.identity().identity.public()));
                Ok(())
            }
            ("fingerprint", [name]) => {
                say!("{}", self.connected(name).ok_or(Error::Invalid("not connected to that user"))?.fingerprint);
                Ok(())
            }
            ("safety", [name]) => {
                let peer = self.connected(name).ok_or(Error::Invalid("open a direct room with that user first"))?;
                say!("safety number with {}: {}", peer.name, peer.safety_number);
                say!("they should see the same number; if not, someone is in the middle");
                // Without it the handshake is refused.
                say!("forward secrecy: on");
                Ok(())
            }
            ("server", ["stats"]) => client.server_stats().await,
            ("ping", []) => client.ping().await,
            ("friend" | "friends", _) => Err(Error::Invalid("use: /friend add|accept|decline|remove <username>")),
            ("server", _) => {
                Err(Error::Invalid("use /private <server-ip-or-name> or /public; /server stats shows health"))
            }
            ("ping" | "identity" | "blocked", _) => Err(Error::Invalid("this command takes nothing after it")),
            _ => Err(Error::Invalid("this command needs one username")),
        }
    }

    async fn call_command(&mut self, command: &str, words: &[&str]) -> Result<()> {
        let client = self.client()?.clone();
        match (command, words) {
            ("call", ["stats"]) => self.calls.command(words).await,
            ("call", []) => {
                let names = match &self.place {
                    Some(Place::Person(name)) => vec![name.clone()],
                    Some(Place::Group(name)) => {
                        let members = online_members(self.group(name)?, client.name());
                        if members.is_empty() {
                            return Err(Error::Invalid("nobody else in this group is online"));
                        }
                        members
                    }
                    None => return Err(Error::Invalid("open a room before calling")),
                };
                self.calls.ask(&client, &names).await
            }
            ("call", names) => {
                self.calls.ask(&client, &names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()).await
            }
            ("acceptcall", [name]) => self.calls.accept(&client, name).await,
            ("declinecall", [name]) => self.calls.decline(&client, name).await,
            ("hangup", []) => self.calls.hang_up(&client, None).await,
            ("hangup", [name]) => self.calls.hang_up(&client, Some(name)).await,
            _ => {
                Err(Error::Invalid("use: /call [name ...] | /acceptcall <name> | /declinecall <name> | /hangup [name]"))
            }
        }
    }

    async fn group_command(&mut self, words: &[&str]) -> Result<()> {
        let client = self.client()?.clone();
        match words {
            [] | ["list"] => client.groups().await?,
            ["create", name, members @ ..] => client.create_group(name, members).await?,
            ["open", name] => return client.open_group(name).await,
            ["members", name] => {
                self.show_members(self.group(name)?);
                return Ok(());
            }
            ["accept", name] => client.accept_group(name).await?,
            ["leave", name] => return client.leave_group(name).await,
            ["invite" | "add", name, member] => client.invite_to_group(name, member).await?,
            ["kick", name, member] => client.kick_from_group(name, member).await?,
            [role @ ("admin" | "member"), name, member] => {
                client.set_group_admin(name, member, *role == "admin").await?
            }
            [what @ ("pin" | "unpin" | "jump"), name, code] => {
                let name = self.group(name)?.name.clone();
                let history = client.history(&format!("group-{name}"))?;
                let record = find_message(&history, code, None)?;
                if *what == "jump" {
                    say!("{}", show::render(record, true));
                    return Ok(());
                }
                client.pin(&name, &record.id, *what == "pin").await?;
            }
            ["pins", name] => {
                let Group { name, pins, .. } = self.group(name)?;
                let history = client.history(&format!("group-{name}"))?;
                if pins.is_empty() {
                    say!("no pinned messages");
                    return Ok(());
                }
                say!("PINS — {}", printable(name));
                for id in pins {
                    let missing = || format!("({}) message is not in local history", show::code(id));
                    say!(
                        "{}",
                        history.iter().find(|r| r.id == *id).map_or_else(missing, |record| show::render(record, true))
                    );
                }
                return Ok(());
            }
            _ => {
                return Err(Error::Invalid(
                    "use: /group create <name> <people...> | list | open|members <name> | invite <name> <user> | \
                     accept <name> | kick <name> <user> | admin|member <name> <user> | pin|unpin <name> <message-code> | \
                     pins <name> | jump <name> <message-code> | leave <name>",
                ));
            }
        }
        self.show_groups = true;
        Ok(())
    }

    // -- the account -------------------------------------------------------------------------

    async fn answer(&mut self, question: &str, secret: bool) -> Result<String> {
        screen::ask(question, secret);
        loop {
            match self.lines.next().await {
                Input::Line(line) => return Ok(line),
                Input::End => return Err(Error::Invalid("cancelled")),
                Input::Typing | Input::Key(_) | Input::Microphone => {}
            }
        }
    }

    async fn user_name(&mut self, given: &str) -> Result<String> {
        if given.is_empty() {
            Ok(self.answer("username: ", false).await?.trim().to_owned())
        } else {
            Ok(given.to_owned())
        }
    }

    async fn sign_up(&mut self, name: &str) -> Result<()> {
        let name = self.user_name(name).await?;
        let data = data()?;
        if data.accounts()?.contains_key(&name.to_lowercase()) {
            return Err(Error::Invalid("that username already exists on this computer"));
        }
        let password = self.answer("password: ", true).await?;
        if password != self.answer("again: ", true).await? {
            return Err(Error::Invalid("passwords do not match"));
        }
        let owned = name.clone();
        let (account, _) = blocking(move || Account::create(&owned, &password)).await?;
        data.save_account(&account)?;
        say!("made user {name}");
        Ok(())
    }

    async fn log_in(&mut self, name: &str) -> Result<()> {
        if let Some(SignedIn { client, .. }) = &self.signed_in {
            say!("already signed in as {}; /logout first", client.name());
            return Ok(());
        }
        let name = self.user_name(name).await?;
        let data = data()?;
        let (host, port) = data.server()?.unwrap_or((DEFAULT_SERVER.0.to_owned(), DEFAULT_SERVER.1));
        let password = self.answer("password: ", true).await?;
        let account = match data.accounts()?.remove(&name.to_lowercase()) {
            Some(account) => account,
            None => {
                let account = Directory::restore(&data, &host, port, &name, &password).await?;
                data.save_account(&account)?;
                say!("encrypted identity restored to this computer");
                account
            }
        };
        let locked = account.clone();
        let me = blocking(move || locked.unlock(&password)).await?;
        say!("signed in as {}", account.name);
        self.connect(&host, port, account, me).await
    }

    async fn connect(&mut self, host: &str, port: u16, account: Account, me: Unlocked) -> Result<()> {
        let (client, events) = Client::start(data()?, host, port, &account, me).await?;
        screen::set_prompt(&format!("{} > ", account.name));
        self.signed_in = Some(SignedIn { client, events, account });
        Ok(())
    }

    /// True when there was somebody to say goodbye to.
    async fn sign_out(&mut self) -> bool {
        if let Ok(client) = self.client() {
            let client = client.clone();
            if self.calls.active() {
                let _ = self.calls.hang_up(&client, None).await;
            }
            self.shares.stop_all().await;
        }
        (self.place, self.show_groups) = (None, false);
        self.rooms.clear();
        self.groups.clear();
        self.typing.clear();
        self.files = Files::default();
        screen::set_status("");
        screen::set_prompt("wire > ");
        self.signed_in.take().is_some()
    }

    async fn settings_command(&mut self, words: &[&str]) -> Result<bool> {
        match words {
            [] => {
                let menu = blocking(|| Ok(Menu::new())).await?;
                if screen::open_menu() {
                    screen::draw_menu(&menu.text(screen::size())?);
                    self.menu = Some(menu);
                } else {
                    say!("{}", menu.text(screen::size())?);
                }
                Ok(true)
            }
            ["delete"] => {
                let name = self.client()?.name().to_owned();
                let question = format!("Type DELETE {name} to permanently remove this local Wire account: ");
                if self.answer(&question, false).await?.trim() != format!("DELETE {name}") {
                    say!("account deletion cancelled");
                    return Ok(true);
                }
                // First nothing may write the files any more.
                self.sign_out().await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                data()?.delete_account(&name)?;
                say!("deleted local account {name}; the username remains reserved on Wire");
                Ok(false)
            }
            _ => Err(Error::Invalid(
                "use: /settings (use the arrow-key menu); /settings delete deletes your local account",
            )),
        }
    }

    async fn menu_key(&mut self, key: crossterm::event::KeyCode) -> Result<()> {
        let Some(menu) = &mut self.menu else { return Ok(()) };
        match menu.key(key)? {
            Step::Close => {
                self.menu = None;
                screen::close_menu();
                return Ok(());
            }
            Step::Changed => {
                self.calls.settings_changed();
                if let Some(SignedIn { client, .. }) = &self.signed_in {
                    client.settings_changed().await?;
                }
            }
            Step::Stay => {}
        }
        screen::draw_menu(&menu.text(screen::size())?);
        Ok(())
    }

    async fn server_command(&mut self, mode: &str, address: &str) -> Result<()> {
        let data = data()?;
        let before = data.server()?;
        let (host, port) = match (mode, address) {
            ("public", _) => (DEFAULT_SERVER.0.to_owned(), DEFAULT_SERVER.1),
            (_, "") => {
                let public = (DEFAULT_SERVER.0.to_owned(), DEFAULT_SERVER.1);
                let (host, port) = before
                    .filter(|server| *server != public)
                    .ok_or(Error::Invalid("use: /private <server-ip-or-name>[:port]"))?;
                say!("private server: {host}:{port}");
                return Ok(());
            }
            _ => parse_server(address)?,
        };
        if !self.rooms.is_empty() {
            return Err(Error::Invalid("close the active chat with /exit before switching servers"));
        }
        if let Some(SignedIn { client, account, .. }) = &self.signed_in {
            let (account, me) = (account.clone(), client.identity().clone());
            // Nothing is saved, and the old connection stays, unless the new server really answers.
            let new = Client::start_online(DataDir::new(DataDir::default_path()?), &host, port, &account, me).await?;
            self.sign_out().await;
            screen::set_prompt(&format!("{} > ", account.name));
            self.signed_in = Some(SignedIn { client: new.0, events: new.1, account });
            say!("using {mode} server: {host}:{port}");
        } else {
            say!("{mode} server saved: {host}:{port}; log in to connect");
        }
        data.save_server(mode, &host, port)
    }
}

fn data() -> Result<DataDir> {
    Ok(DataDir::new(DataDir::default_path()?))
}

/// Tells whether a command has changed them.
fn settings_time() -> u64 {
    data().and_then(|data| data.checked_settings()).map_or(0, |settings| settings.updated())
}

/// Everyone of the group we could call now.
fn online_members(group: &Group, me: &str) -> Vec<String> {
    let others = group.members.iter().filter(|member| member.online).map(|member| member.identity.name());
    others.filter(|name| name.to_lowercase() != me.to_lowercase()).map(str::to_owned).collect()
}

/// Password hashing and the like would block the network tasks.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|_| Error::Invalid("internal error"))?
}
