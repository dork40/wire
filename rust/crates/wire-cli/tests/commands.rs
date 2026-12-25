//! Every command of /help that the other test files do not cover, between the real programs.
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set (see scripts/vectors.py).
#![cfg_attr(windows, allow(dead_code, unused_imports))] // the tests with Python need Unix
mod common;

use std::fs;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::*;

/// The code in brackets behind this message in the history.
fn code_of(client: &mut Client, with: &str, text: &str) -> String {
    client.skip();
    client.send(&format!("/history {with} ids"));
    client.wait("-- earlier messages --");
    client.wait(&format!("> {text}  ("));
    client.next_word().trim_end_matches(')').to_owned()
}

/// Asks again until the answer has this in it: some things take a moment on the other side.
fn ask_until(client: &mut Client, command: &str, wanted: &str) {
    let start = Instant::now();
    loop {
        client.skip();
        client.send(command);
        sleep(Duration::from_millis(300));
        let output = client.new_output();
        if output.contains(wanted) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "no {wanted:?} after {command}:\n{output}");
    }
}

/// `a` is always Rust. Replies, reactions, changes and history, in both directions.
fn messages(other: Program) {
    let Pair { mut a, mut b, home_a: _home_a, home_b: _home_b, _server } = pair(Program::Rust, other);
    a.send("first");
    b.wait("atest1 > first");
    b.send("second");
    a.wait("btest2 > second");
    ask_until(&mut a, "/history btest2", "atest1 > first  read");

    let first = code_of(&mut a, "btest2", "first");
    a.send(&format!("/edit {first} first, better"));
    a.wait(&format!("edited message {first}"));
    b.wait(&format!("atest1 edited message {first}"));
    let second = code_of(&mut a, "btest2", "second");
    a.send(&format!("/react {second} 👍"));
    b.wait(&format!("atest1 reacted 👍 to {second}"));
    a.send(&format!("/reply {second} an answer"));
    b.wait(&format!("atest1 > an answer  reply:{second}"));
    a.send(&format!("/edit {second} forged"));
    a.wait("did not match exactly one saved message");

    b.send(&format!("/react {first} ok"));
    a.wait(&format!("btest2 reacted ok to {first}"));
    b.send(&format!("/edit {second} second, better"));
    a.wait(&format!("btest2 edited message {second}"));
    b.send(&format!("/reply {first} also an answer"));
    a.wait(&format!("btest2 > also an answer  reply:{first}"));
    b.send(&format!("/delete {second}"));
    a.wait(&format!("btest2 deleted message {second}"));
    a.send(&format!("/delete {first}"));
    b.wait(&format!("atest1 deleted message {first}"));
    // Receipts are only shown for one's own messages.
    for (me, with, first, second) in [(&mut a, "btest2", "  read", ""), (&mut b, "atest1", "", "  read")] {
        me.skip();
        me.send(&format!("/history {with}"));
        me.wait(&format!("atest1 > [deleted]  edited{first}  btest2:ok"));
        me.wait(&format!("btest2 > [deleted]  edited{second}  atest1:👍"));
    }
    // Search looks at the text of all chats, not at capitals.
    a.skip();
    a.send("/search ALSO an");
    a.wait("[btest2] ");
    a.wait("btest2 > also an answer");
    a.send("/search better");
    a.wait("no saved messages match"); // deleted
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn messages_with_python() {
    messages(Program::Python);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn messages_with_rust() {
    messages(Program::Rust);
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn people_and_security() {
    let Pair { mut a, mut b, home_a, home_b: _home_b, _server } = pair(Program::Rust, Program::Python);
    // Both programs show the same numbers.
    let mut told = Vec::new();
    for (client, other) in [(&mut a, "btest2"), (&mut b, "atest1")] {
        client.send(&format!("/safety {other}"));
        client.wait(&format!("safety number with {other}: "));
        let number = client.rest_of_line();
        client.wait("forward secrecy: on");
        let mut answer = |command: &str| {
            client.skip();
            client.send(command);
            sleep(Duration::from_millis(400));
            // Python's prompt is in the same line.
            client
                .new_output()
                .lines()
                .filter_map(|line| line.rsplit("> ").next())
                .find(|t| t.len() > 60)
                .unwrap()
                .to_owned()
        };
        let (own, theirs) = (answer("/identity"), answer(&format!("/fingerprint {other}")));
        told.push((number, own, theirs));
    }
    assert_eq!(told[0].0, told[1].0, "safety numbers");
    assert_eq!(told[0].0.split(' ').count(), 6);
    assert_eq!((&told[0].1, &told[0].2), (&told[1].2, &told[1].1), "fingerprints");

    a.send("/peers");
    a.wait("btest2  (current chat)");
    a.send("/leave");
    a.wait("room closed");
    a.send("to nobody");
    a.wait("unknown command");
    a.send("/msg btest2 without switching");
    b.wait("atest1 > without switching");
    a.send("/room BTEST2");
    a.wait("room open: btest2");
    a.send("back again");
    b.wait("atest1 > back again");
    a.send("/discover btes");
    a.wait("btest2  [online]");
    a.send("/ping");
    a.wait("ping: ");
    a.send("/server stats");
    a.wait("WIRE SERVER STATUS");
    a.wait("online 2; accounts 2; groups 0");

    // Blocking ends the room, and nobody gets in again before /unblock.
    a.send("/block btest2");
    a.wait("blocked: btest2");
    b.wait("atest1 disconnected");
    a.send("/blocked");
    a.wait("btest2");
    a.send("/open btest2");
    a.wait("unblock that user before opening a room");
    b.send("/open atest1");
    a.wait("ignored room request from blocked user btest2");
    a.send("/accept btest2");
    a.wait("unblock that user before accepting");
    a.send("/unblock btest2");
    a.wait("unblocked: btest2");
    a.send("/blocked");
    a.wait("no blocked users");
    open_room(&mut a, &mut b);
    chat(&mut a, &mut b);

    // /exit is noticed by the other one, and we can sign out and in again in the same program.
    a.send("/exit");
    a.wait("chat closed");
    b.wait("atest1 disconnected");
    a.send("/exit");
    a.wait("no chat is open");
    a.send("/logout");
    a.wait("signed out of atest1");
    a.send("/peers");
    a.send("/friends");
    a.wait("sign in first");
    a.skip();
    a.log_in();
    open_room(&mut b, &mut a);
    chat(&mut a, &mut b);

    #[cfg(unix)]
    {
        // Notifications: there is no terminal, so nobody is looking.
        let notes = || fs::read_to_string(home_a.path().join("notifications")).unwrap_or_default();
        a.send("/testnotify");
        a.wait("sent a test notification");
        sleep(Duration::from_millis(300));
        assert!(notes().contains("Wire notifications are working."), "{}", notes());
        assert!(notes().contains("new message from btest2"), "{}", notes());
        assert!(!notes().contains("réponse"), "what was written stays private: {}", notes());
    }
}

#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn pins_and_members_of_a_group() {
    let Pair { mut a, mut b, home_a: _home_a, home_b: _home_b, _server } = pair(Program::Rust, Program::Python);
    a.send("/group create duo btest2");
    b.wait("invited you to group duo");
    b.send("/group accept duo");
    ask_until(&mut a, "/group list", "[2/2 online]  owner");
    a.send("/group open duo");
    a.wait("group open: duo");
    a.wait("atest1 (you) [online owner] | btest2 [online]");
    a.send("worth keeping");
    b.wait("[duo] atest1 > worth keeping");
    let code = code_of(&mut a, "group-duo", "worth keeping");
    a.send(&format!("/group pin duo {code}"));
    ask_until(&mut b, "/group pins duo", "atest1 > worth keeping");
    ask_until(&mut a, "/group pins duo", "atest1 > worth keeping");
    a.send(&format!("/group jump duo {code}"));
    a.wait(&format!("atest1 > worth keeping  ({code})"));
    a.send(&format!("/group unpin duo {code}"));
    ask_until(&mut a, "/group pins duo", "no pinned messages");
    a.send("/group admin duo btest2");
    ask_until(&mut a, "/group members duo", "btest2 [online admin]");
    a.send("/group kick duo btest2");
    b.wait("you were removed from that group");
    a.send("/group invite duo btest2");
    b.wait("invited you to group duo");
    b.send("/group accept duo");
    ask_until(&mut a, "/group members duo", "btest2 [online]");
    a.send("/group admin duo btest2");
    ask_until(&mut a, "/group members duo", "btest2 [online admin]");
    a.send("/group member duo btest2");
    ask_until(&mut a, "/group members duo", "btest2 [online]");
    a.send("/group leave duo");
    a.wait("left group duo");
    a.send("/group pins duo");
    a.wait("unknown group");
}

fn settings(home: &Path) -> serde_json::Value {
    let text = fs::read_to_string(home.join("data/wire/settings.json")).unwrap_or("{}".into());
    serde_json::from_str(&text).unwrap()
}

/// One account on two computers, one with Rust and one with Python: settings follow, devices stay.
#[cfg(unix)]
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn settings_reach_the_other_computer() {
    let server = Server::start();
    let (rust, python) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut one = Client::start(Program::Rust, "moved1", rust.path(), &server);
    one.sign_up();
    one.send("/voice mode open");
    one.wait("voice is always on");
    one.send("/voice volume ann 55");
    one.wait("55%");
    sleep(Duration::from_millis(500));
    one.quit();
    let mut two = Client::start(Program::Python, "moved1", python.path(), &server);
    two.log_in();
    ask_file(python.path(), "voice_mode", "open");
    assert_eq!(settings(python.path())["voice_volumes"]["ann"], 55);
    two.send("/voice ptt f9");
    two.wait("push-to-talk");
    sleep(Duration::from_millis(500));
    two.quit();
    fs::write(rust.path().join("data/wire/settings.json"), {
        let mut old = settings(rust.path());
        old["stream_monitor"] = 3.into();
        old.to_string()
    })
    .unwrap();
    let mut one = Client::start(Program::Rust, "moved1", rust.path(), &server);
    one.log_in();
    ask_file(rust.path(), "voice_mode", "ptt");
    assert_eq!(
        (&settings(rust.path())["voice_ptt_key"], &settings(rust.path())["stream_monitor"]),
        (&"f9".into(), &3.into())
    );
    one.send("/settings");
    one.wait("Voice activation: Push-to-talk");
    one.wait("Share monitor: 1"); // no such display here
    one.send("/diagnose");
    one.wait("WIRE DIAGNOSTICS");
    one.wait("directory: connected and authenticated");
    one.send("/diagnose network");
    one.wait("network candidates: host");
}

fn ask_file(home: &Path, name: &str, wanted: &str) {
    let start = Instant::now();
    while settings(home)[name] != wanted {
        assert!(start.elapsed() < Duration::from_secs(10), "{name}: {}", settings(home));
        sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn servers_accounts_and_offline() {
    let (mut first, second) = (Server::start(), Server::start());
    let home = tempfile::tempdir().unwrap();
    let mut me = Client::start(Program::Rust, "mover1", home.path(), &first);
    me.send("/private");
    me.wait(&format!("private server: {HOST}:"));
    me.sign_up();
    me.send("/private not a server");
    me.wait("enter only a server IP or DNS name");
    me.send("/private 127.0.0.2:1");
    me.wait("error: ");
    me.send("/ping");
    me.wait("ping: "); // still with the first one
    me.send(&format!("/private {HOST}:{}", second.port()));
    me.wait(&format!("using private server: {HOST}:{}", second.port()));
    me.send("/server stats");
    me.wait("online 1; accounts 1");
    me.quit();

    // Without a server the account can still be used, and it goes online later by itself.
    first.stop();
    let mut me = Client::start(Program::Rust, "mover1", home.path(), &first);
    me.send("login mover1");
    me.send(PASSWORD);
    me.wait("signed in as mover1");
    me.wait("reconnecting in the background");
    me.send("/search anything");
    me.wait("no saved messages match");
    me.send("/friends");
    me.wait("the username directory is offline");
    first.restart();
    me.wait("username directory online");

    me.send("/settings delete");
    me.send("DELETE somebody");
    me.wait("account deletion cancelled");
    me.send("/settings delete");
    me.send("DELETE mover1");
    me.wait("deleted local account mover1");
    me.has_ended();
    let users = fs::read_to_string(home.path().join("data/wire/users.json")).unwrap();
    assert!(!users.contains("mover1"), "{users}");
}

#[cfg(unix)] // Windows says so in ways that a test cannot
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_program_that_is_told_to_stop_says_goodbye() {
    let Pair { mut a, mut b, home_a: _home_a, home_b: _home_b, _server } = pair(Program::Rust, Program::Rust);
    a.stop();
    let start = Instant::now();
    b.wait("atest1 disconnected");
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    a.has_ended();
}

/// Two members who have never talked write to the group at the same moment, so both begin to connect. Again and again.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn members_who_connect_at_the_same_moment_find_each_other() {
    let rounds: usize = std::env::var("ROUNDS").map_or(3, |rounds| rounds.parse().unwrap());
    let server = Server::start();
    let homes = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let mut people: Vec<Client> = Vec::new();
    for (home, name) in homes.iter().zip(["amember1", "bmember2", "cmember3"]) {
        let mut person = Client::start(Program::Rust, name, home.path(), &server);
        person.sign_up();
        people.push(person);
    }
    let [a, b, c] = &mut people[..] else { panic!() };
    for other in [&mut *b, &mut *c] {
        a.send(&format!("/friend add {}", other.name));
        other.wait("friend request from amember1");
        other.send("/friend accept amember1");
        a.wait(&format!("friends with {}", other.name));
    }
    a.send("/group create crew bmember2 cmember3");
    for other in [&mut *b, &mut *c] {
        other.wait("invited you to group crew");
        other.send("/group accept crew");
    }
    for round in 0..rounds {
        ask_until(b, "/group list", "[3/3 online]");
        ask_until(c, "/group list", "[3/3 online]");
        for person in [&mut *b, &mut *c] {
            person.skip();
            person.send("/group open crew");
            person.wait("group open: crew");
        }
        let start = Instant::now();
        b.send(&format!("b in round {round}"));
        sleep(Duration::from_millis((round * 7 % 40) as u64));
        c.send(&format!("c in round {round}"));
        c.wait(&format!("bmember2 > b in round {round}"));
        b.wait(&format!("cmember3 > c in round {round}"));
        assert!(start.elapsed() < Duration::from_secs(10), "round {round}: {:?}", start.elapsed());
        for person in [&mut *b, &mut *c] {
            person.send("/logout");
            person.wait("signed out");
            person.log_in();
        }
    }
}

/// The server can send the lists of two changes in the wrong order, the older one last. Nobody may be left with that.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn two_who_join_at_the_same_moment_are_both_known() {
    let rounds: usize = std::env::var("ROUNDS").map_or(5, |rounds| rounds.parse().unwrap());
    let server = Server::start();
    let homes = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let mut people: Vec<Client> = Vec::new();
    for (home, name) in homes.iter().zip(["ajoiner1", "bjoiner2", "cjoiner3"]) {
        let mut person = Client::start(Program::Rust, name, home.path(), &server);
        person.sign_up();
        people.push(person);
    }
    for other in 1..3 {
        let name = people[other].name;
        people[0].send(&format!("/friend add {name}"));
        people[other].wait("friend request from ajoiner1");
        people[other].send("/friend accept ajoiner1");
        people[0].wait(&format!("friends with {name}"));
    }
    let mut stale = 0;
    for round in 0..rounds {
        people[0].send(&format!("/group create team{round} bjoiner2 cjoiner3"));
        for other in &mut people[1..] {
            other.wait(&format!("invited you to group team{round}"));
        }
        for other in &mut people[1..] {
            other.send(&format!("/group accept team{round}"));
        }
        sleep(Duration::from_millis(2500));
        for person in &mut people {
            person.skip();
            person.send(&format!("/group members team{round}")); // from memory, the server is not asked
            person.wait(&format!("GROUP team{round}  MEMBERS"));
            sleep(Duration::from_millis(50));
            let list = person.new_output();
            stale += usize::from(["ajoiner1", "bjoiner2", "cjoiner3"].iter().any(|name| !list.contains(name)));
        }
    }
    assert_eq!(stale, 0, "old lists in {rounds} rounds");
}

/// A member gets our addresses, so whoever is no longer one has to be forgotten, also when we were not there to see it.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_group_that_was_lost_while_offline_is_forgotten() {
    let Pair { mut a, mut b, home_a: _home_a, home_b: _home_b, mut _server } = pair(Program::Rust, Program::Rust);
    for group in ["duo", "trio"] {
        a.send(&format!("/group create {group} btest2"));
        b.wait(&format!("invited you to group {group}"));
        b.send(&format!("/group accept {group}"));
        ask_until(&mut b, &format!("/group members {group}"), "btest2 (you) [online]");
    }
    _server.stop();
    b.wait("directory disconnected");
    let path = _server.state().join("groups.json");
    let mut groups: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    groups["duo"]["members"].as_array_mut().unwrap().retain(|member| member != "btest2");
    fs::write(&path, groups.to_string()).unwrap();
    _server.restart();
    b.wait("username directory online");
    b.wait("you were removed from group duo");
    b.send("/group members duo");
    b.wait("unknown group");
    ask_until(&mut b, "/group members trio", "btest2 (you) [online]");
}

/// Their names go into a file here. Nothing is played.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_call_rings_and_a_burst_of_messages_makes_one_sound() {
    let Pair { mut a, mut b, home_a, home_b, _server } = pair(Program::Rust, Program::Rust);
    let sounds = |home: &Path| fs::read_to_string(home.join("sounds")).unwrap_or_default();
    sleep(Duration::from_secs(4)); // the greeting of the pair
    let before = sounds(home_b.path());
    for n in 0..4 {
        a.send(&format!("number {n}"));
        b.wait(&format!("number {n}"));
    }
    a.send("/call");
    b.wait("atest1 wants a voice call");
    b.send("/declinecall atest1");
    a.wait("declined the voice call");
    assert_eq!(sounds(home_b.path()).strip_prefix(&before).unwrap(), "ping\nring\n");
    b.send("/dnd on");
    sleep(Duration::from_secs(4));
    a.send("psst");
    b.wait("psst");
    a.send("/call");
    b.wait("atest1 wants a voice call");
    assert_eq!(sounds(home_b.path()).strip_prefix(&before).unwrap(), "ping\nring\n", "do not disturb");
    assert!(!sounds(home_a.path()).contains("ring"));
}

/// The directory of today passes on an "accept" that nobody asked for. That must not open a room, nor show our addresses.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn nobody_gets_a_room_by_accepting_what_was_never_asked() {
    use serde_json::json;
    use wire_core::directory::{Directory, ServerPacket};
    use wire_core::identity::Identity;
    use wire_core::store::DataDir;
    use wire_p2p::link;

    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut b = Client::start(Program::Rust, "btest2", home_b.path(), &server);
    b.sign_up();
    let answered = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let me = Identity::from_keys("atest1", [1; 32], [2; 32]);
        let mut a = Directory::login(&DataDir::new(home_a.path()), HOST, server.port(), &me).await.unwrap();
        a.writer.send(&json!({"type": "accept", "from": "btest2"})).await.unwrap();
        let (_offer, sdp) = link::offer(&Default::default()).await.unwrap();
        let signal = json!({"type": "p2p_signal", "to": "btest2", "id": "1".repeat(32), "kind": "offer", "sdp": sdp});
        a.writer.send(&signal).await.unwrap();
        let answer = async { while !matches!(a.reader.next().await.unwrap(), ServerPacket::P2pSignal { .. }) {} };
        tokio::time::timeout(Duration::from_secs(4), answer).await.is_ok()
    });
    b.wait("ignored room from atest1: you did not ask for it");
    assert!(!answered);
}

/// Every offer that is answered costs the other side sockets, for up to 45 seconds.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn one_member_cannot_begin_any_number_of_connections() {
    use serde_json::json;
    use wire_core::directory::{Directory, ServerPacket};
    use wire_core::identity::Identity;
    use wire_core::store::DataDir;
    use wire_p2p::link;

    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut b = Client::start(Program::Rust, "btest2", home_b.path(), &server);
    b.sign_up();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut a = runtime.block_on(async {
        let me = Identity::from_keys("atest1", [1; 32], [2; 32]);
        let mut a = Directory::login(&DataDir::new(home_a.path()), HOST, server.port(), &me).await.unwrap();
        a.writer.send(&json!({"type": "group_create", "name": "duo", "members": ["btest2"]})).await.unwrap();
        a
    });
    b.wait("invited you to group duo");
    b.send("/group accept duo");
    ask_until(&mut b, "/group members duo", "btest2 (you) [online]");
    let answers = runtime.block_on(async {
        let mut offers = Vec::new();
        for n in 0..20 {
            let (offer, sdp) = link::offer(&Default::default()).await.unwrap();
            offers.push(offer);
            let signal =
                json!({"type": "p2p_signal", "to": "btest2", "id": format!("{n:032x}"), "kind": "offer", "sdp": sdp});
            a.writer.send(&signal).await.unwrap();
        }
        let mut answers = 0;
        let _ = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let ServerPacket::P2pSignal { kind, .. } = a.reader.next().await.unwrap() {
                    answers += usize::from(kind == "answer");
                }
            }
        })
        .await;
        answers
    });
    assert!((1..=4).contains(&answers), "{answers}");
}
