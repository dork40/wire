//! What happened, in words.
use std::time::Instant;

use wire_core::directory::Group;
use wire_core::room::RoomEvent;
use wire_core::store::Record;
use wire_core::transfer::TransferEvent;
use wire_core::{Result, printable, printable_line, printable_message};
use wire_p2p::client::{ClientEvent, PathNews};

use crate::{App, Connected, Place, SignedIn, TYPING_LASTS, notify, screen};

/// Lines of history shown when a chat opens.
const EARLIER: usize = 30;
const MOST_FOUND: usize = 100;
const MOST_REACTIONS: usize = 12;

/// One message of the history. `ids` shows the codes for /reply and the like.
pub fn render(record: &Record, ids: bool) -> String {
    let text = if record.deleted { "[deleted]".to_owned() } else { printable_message(&record.text) };
    let mut line = format!("{} > {text}", printable(&record.from));
    if ids && !record.id.is_empty() {
        line += &format!("  ({})", code(&record.id));
    }
    if let Some(id) = &record.reply_to {
        line += &format!("  reply:{}", code(id));
    }
    line += if record.edited { "  edited" } else { "" };
    line += match (record.read, record.delivered) {
        _ if record.undelivered => "  not delivered",
        (true, _) => "  read",
        (_, true) => "  delivered",
        _ => "",
    };
    let reactions: Vec<String> = record.reactions.iter().filter_map(|r| Some(printable_line(r.as_str()?))).collect();
    if !reactions.is_empty() {
        line += &format!("  {}", reactions[..reactions.len().min(MOST_REACTIONS)].join(" "));
    }
    line
}

/// The beginning of an id, enough to name a message.
pub fn code(id: &str) -> String {
    printable(id).chars().take(6).collect()
}

fn earlier(history: &[Record], ids: bool) {
    if history.is_empty() {
        return;
    }
    say!("-- earlier messages --");
    for record in &history[history.len().saturating_sub(EARLIER)..] {
        say!("{}", render(record, ids));
    }
    say!("-- end earlier messages --");
}

fn presence(online: bool) -> &'static str {
    if online { "online" } else { "offline" }
}

impl App {
    /// The sound for a new message, unless the user sees it anyway. During a call the others would hear it too.
    fn ping(&self, place: &Place) {
        let same = |here: &Place| match (here, place) {
            (Place::Person(here), Place::Person(there)) | (Place::Group(here), Place::Group(there)) => {
                here.eq_ignore_ascii_case(there)
            }
            _ => false,
        };
        let seen = screen::looking() && self.place.as_ref().is_some_and(same);
        notify::ping(seen || self.calls.connected());
    }

    pub fn show_history(&self, name: &str, ids: bool) -> Result<()> {
        let history = self.client()?.history(name)?;
        if history.is_empty() {
            say!("no saved messages with {}", printable(name));
        }
        earlier(&history, ids);
        Ok(())
    }

    /// Only what is saved on this computer; nobody else is asked.
    pub fn search(&self, words: &str) -> Result<()> {
        let (words, mut found) = (words.to_lowercase(), 0);
        for (name, history) in self.client()?.histories()? {
            let history = match history {
                Ok(history) => history,
                Err(error) => {
                    say!("{error}");
                    continue;
                }
            };
            for record in history.records().iter().filter(|record| record.text.to_lowercase().contains(&words)) {
                let (at, from, text) =
                    (printable(&record.at), printable(&record.from), printable_message(&record.text));
                say!("[{}] {at} {from} > {text}", printable(&name));
                found += 1;
                if found >= MOST_FOUND {
                    say!("search stopped at {MOST_FOUND} results");
                    return Ok(());
                }
            }
        }
        if found == 0 {
            say!("no saved messages match");
        }
        Ok(())
    }

    pub fn show_members(&self, group: &Group) {
        let me = self.client().map(|client| client.name().to_lowercase()).unwrap_or_default();
        let member = |member: &wire_core::directory::Member| {
            let name = printable(member.identity.name());
            let you = if name.to_lowercase() == me { " (you)" } else { "" };
            let role = if member.role == "member" { String::new() } else { format!(" {}", printable(&member.role)) };
            format!("{name}{you} [{}{role}]", presence(member.online))
        };
        say!("GROUP {}  MEMBERS", printable(&group.name));
        let members: Vec<String> = group.members.iter().map(member).collect();
        say!("{}", if members.is_empty() { "no members".into() } else { members.join(" | ") });
    }

    fn show_groups(&self) {
        let me = self.client().map(|client| client.name().to_lowercase()).unwrap_or_default();
        say!("GROUPS");
        if self.groups.is_empty() {
            say!("no groups yet; use /group create <name> <people...>");
        }
        let width = self.groups.iter().map(|group| group.name.chars().count()).max().unwrap_or(0);
        for group in &self.groups {
            let online = group.members.iter().filter(|member| member.online).count();
            let mine = group.members.iter().find(|member| member.identity.name().to_lowercase() == me);
            let role = mine.map_or("member", |member| member.role.as_str());
            let name = printable(&group.name);
            say!("  {name:width$}  [{online}/{} online]  {}", group.members.len(), printable(role));
        }
    }

    pub async fn show(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Online { version } => say!("username directory online (server {})", printable(&version)),
            ClientEvent::Offline { reason } => {
                say!("directory disconnected ({}); reconnecting in the background", printable(&reason));
            }
            ClientEvent::RoomRequest { from } => {
                say!("{from} wants to open a room. Type: /accept {from}");
                notify::toast(&format!("{from} wants to open a room"));
            }
            ClientEvent::FriendRequest { from } => {
                let from = printable(&from);
                say!("friend request from {from}: /friend accept {from} or /friend decline {from}");
                notify::toast(&format!("friend request from {from}"));
            }
            ClientEvent::FriendAdded { name } => say!("friends with {}", printable(&name)),
            ClientEvent::Friends { mut users, requests } => {
                say!("FRIENDS");
                if users.is_empty() {
                    say!("no friends yet; use /friend add <username>");
                }
                users.sort_by_key(|user| (!user.online, user.name.to_lowercase()));
                let width = users.iter().map(|user| user.name.chars().count()).max().unwrap_or(0).max(4);
                for user in users {
                    let busy = if user.dnd { "; do not disturb" } else { "" };
                    say!("  {:width$}  [{}{busy}]", printable(&user.name), presence(user.online));
                }
                for name in requests.iter().map(|name| printable(name)) {
                    say!("friend request from {name}: /friend accept {name} or /friend decline {name}");
                }
            }
            ClientEvent::Found(users) => {
                say!("DISCOVER");
                if users.is_empty() {
                    say!("no usernames found");
                }
                for user in users {
                    say!("{}  [{}]", printable(&user.name), presence(user.online));
                }
            }
            ClientEvent::ServerStats(stats) => {
                say!("WIRE SERVER STATUS");
                let (days, hours) = (stats.uptime / 86400, stats.uptime % 86400 / 3600);
                say!("version {}; uptime {days}d {hours}h", printable(&stats.version));
                say!("online {}; accounts {}; groups {}", stats.online, stats.accounts, stats.groups);
                let turn = if stats.turn { "enabled" } else { "disabled" };
                say!("queued packets {}; TURN {turn}", stats.queued_packets);
            }
            ClientEvent::SettingsReceived => self.calls.settings_changed(),
            ClientEvent::RoomOpen { peer, fingerprint, safety_number, history } => {
                say!("connected: {peer}  fingerprint: {fingerprint}");
                say!("room open: {peer} (type normally; /help for commands)");
                earlier(&history, false);
                // What is being typed for somebody else must not go to this person.
                match &self.place {
                    None => self.place = Some(Place::Person(peer.clone())),
                    Some(Place::Person(name)) if name.to_lowercase() == peer.to_lowercase() => {}
                    Some(Place::Person(name) | Place::Group(name)) => {
                        say!("you are still writing to {}; /room {peer} switches", printable(name));
                    }
                }
                let connected = Connected { name: peer.clone(), fingerprint, safety_number };
                self.rooms.insert(peer.to_lowercase(), connected);
            }
            // A link that only carries group messages looks after itself.
            ClientEvent::Path { peer, path } => match path {
                PathNews::StillLost => self.calls.peer_left(&peer).await,
                _ if !self.rooms.contains_key(&peer.to_lowercase()) => {}
                PathNews::Lost => {
                    say!(
                        "connection to {peer} interrupted; looking for another path. What you write is kept until then"
                    );
                }
                PathNews::Back => say!("connection to {peer} is back"),
            },
            ClientEvent::NotDelivered { peer, messages, changes } => {
                if messages > 0 {
                    let (what, were) = if messages == 1 { ("message", "was") } else { ("messages", "were") };
                    say!(
                        "{messages} {what} to {peer} {were} not delivered, or not confirmed; /history {peer} shows which"
                    );
                }
                if changes > 0 {
                    say!("{changes} edits, reactions or deletions may not have reached {peer}");
                }
            }
            ClientEvent::RoomClosed { peer } => {
                let key = peer.to_lowercase();
                self.typing.remove(&peer);
                // Not in the list: we have closed it.
                if self.rooms.remove(&key).is_some() {
                    say!("{peer} disconnected");
                }
                self.shares.peer_left(&peer).await;
                self.calls.peer_left(&peer).await;
                self.files.peer_left(&peer);
                self.place.take_if(|place| matches!(place, Place::Person(name) if name.to_lowercase() == key));
                self.status();
            }
            ClientEvent::Room { peer, event } => self.room_event(&peer, event).await,
            ClientEvent::Groups(groups) => {
                self.groups = groups;
                if std::mem::take(&mut self.show_groups) {
                    self.show_groups();
                }
            }
            ClientEvent::GroupInvite { group, from } => {
                let (group, from) = (printable(&group), printable(&from));
                say!("{from} invited you to group {group}. Type /group accept {group}");
                notify::toast(&format!("{from} invited you to group {group}"));
            }
            ClientEvent::GroupLeft { group, kicked } => {
                say!("{} {}", if kicked { "you were removed from group" } else { "left group" }, printable(&group));
                self.groups.retain(|known| known.name.to_lowercase() != group.to_lowercase());
                self.place.take_if(
                    |place| matches!(place, Place::Group(name) if name.to_lowercase() == group.to_lowercase()),
                );
            }
            ClientEvent::GroupOpen { group, history } => {
                let name = printable(&group.name);
                say!("group open: {name} (type normally; /group leave {name} to leave)");
                self.show_members(&group);
                earlier(&history, false);
                self.place = Some(Place::Group(group.name));
            }
            ClientEvent::GroupMessage { group, from, text } => {
                let group = printable(&group);
                say!("[{group}] {from} > {}", printable_message(&text));
                notify::toast(&format!("new group message in {group} from {from}"));
                self.ping(&Place::Group(group));
            }
            ClientEvent::Notice(text) => say!("{}", printable(&text)),
        }
    }

    async fn room_event(&mut self, peer: &str, event: RoomEvent) {
        match event {
            RoomEvent::Message { id, text, reply_to } => {
                self.typing.remove(peer);
                self.status();
                say!("{}", render(&Record::new(id, peer, &text, reply_to), false));
                notify::toast(&format!("new message from {peer}"));
                self.ping(&Place::Person(peer.to_owned()));
            }
            RoomEvent::Typing => {
                self.typing.insert(peer.to_owned(), Instant::now() + TYPING_LASTS);
                self.status();
            }
            RoomEvent::Edited { id, .. } => say!("{peer} edited message {}", code(&id)),
            RoomEvent::Deleted { id } => say!("{peer} deleted message {}", code(&id)),
            RoomEvent::Reacted { id, reaction } => {
                say!("{peer} reacted {} to {}", printable_line(&reaction), code(&id))
            }
            RoomEvent::Declined(what) => {
                say!("{peer} offered a {what}; this version cannot do that yet, declined");
            }
            RoomEvent::Transfer(event) => {
                let done = match &event {
                    TransferEvent::Offered { name, .. } => Some(format!("{peer} wants to send {name}")),
                    TransferEvent::Received { .. } => Some(format!("file received from {peer}")),
                    _ => None,
                };
                self.files.show(peer, event);
                if let Some(text) = done {
                    notify::toast(&text);
                }
            }
            RoomEvent::Share(signal) => {
                if let Some(SignedIn { client, .. }) = &self.signed_in {
                    self.shares.signal(client, peer, signal).await;
                }
            }
            RoomEvent::Voice(signal) => {
                if let Some(SignedIn { client, .. }) = &self.signed_in {
                    self.calls.signal(client, peer, signal).await;
                    self.status();
                }
            }
            RoomEvent::Read { .. } | RoomEvent::Audio(_) | RoomEvent::GroupMessage { .. } => {}
        }
    }
}
