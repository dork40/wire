//! Somebody changes to another network while a room is open: the address goes away and later a different one appears.
//! Runs in network namespaces (nat_lab.sh); the real network is never touched. Needs WIRE_TEST_PYTHON.
#![cfg(target_os = "linux")]
mod common;

use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::*;
use tempfile::TempDir;

fn ip(network: &str, words: &str) {
    let status = Command::new("ip").args(["-n", network]).args(words.split(' ')).status().unwrap();
    assert!(status.success(), "ip -n {network} {words}");
}

/// The way out has to be named again, too.
fn arrive_at_home(network: &str, address: &str, router: &str) {
    arrive(network, address);
    ip(network, &format!("route add default via {router}"));
}

struct Lab {
    a: Client,
    b: Client,
    server: Server,
    homes: [TempDir; 2],
}

/// `a` makes the WebRTC offer. Both are on one network and have a room open.
fn lab(first: Program, second: Program) -> Lab {
    lab_with(first, second, Server::start_on(INTERNET, None))
}

fn lab_with(first: Program, second: Program, server: Server) -> Lab {
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let mut a = Client::start_in(Some("a"), first, "atest1", homes[0].path(), &server);
    let mut b = Client::start_in(Some("b"), second, "btest2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    chat(&mut a, &mut b);
    Lab { a, b, server, homes }
}

fn leave(network: &str) {
    ip(network, "addr flush dev eth0");
}

fn arrive(network: &str, address: &str) {
    ip(network, &format!("addr add {address}/24 dev eth0"));
}

/// Every line once and in this order.
fn assert_once(client: &Client, from: &str, texts: &[String]) {
    let output = client.output();
    let start = format!("{from} > ");
    let got: Vec<&str> = output.lines().filter_map(|line| Some(line.split_once(&start)?.1.trim())).collect();
    let got: Vec<&&str> = got.iter().filter(|text| texts.iter().any(|wanted| wanted == **text)).collect();
    assert_eq!(got, texts.iter().collect::<Vec<_>>(), "{} got", client.name);
}

/// Both write while one of them has no network.
fn move_and_write(lab: Lab, mover: &str, away: u64, arrive: impl FnOnce()) {
    let Lab { mut a, mut b, server: _server, homes: _homes } = lab;
    let (from_a, from_b): (Vec<String>, Vec<String>) =
        (0..5).map(|n| (format!("a wrote {n}"), format!("b wrote {n}"))).unzip();
    leave(mover);
    let left = Instant::now();
    for (to_b, to_a) in from_a.iter().zip(&from_b) {
        sleep(Duration::from_secs(1));
        a.send(to_b);
        b.send(to_a);
    }
    sleep(Duration::from_secs(away).saturating_sub(left.elapsed()));
    arrive();
    let back = Instant::now();
    b.wait(from_a.last().unwrap());
    a.wait(from_b.last().unwrap());
    let took = back.elapsed().as_secs_f64();
    eprintln!("{mover} was away for {away} s; everything was there {took:.1} s after the return");
    // And it goes on as before.
    a.send("afterwards");
    b.wait("atest1 > afterwards");
    b.send("yes, still here");
    a.wait("btest2 > yes, still here");
    assert_once(&b, "atest1", &from_a);
    assert_once(&a, "btest2", &from_b);
    for person in [&mut a, &mut b] {
        assert!(!person.output().contains("test1 disconnected") && !person.output().contains("test2 disconnected"));
    }
    a.send("/history btest2");
    a.wait("yes, still here");
    assert!(!a.output().contains("not delivered"));
}

macro_rules! moves {
    ($name:ident, $first:ident, $second:ident, $mover:literal, $away:literal) => {
        #[test]
        #[ignore = "needs WIRE_TEST_PYTHON"]
        fn $name() {
            if in_net_lab("lan", stringify!($name)) {
                let lab = lab(Program::$first, Program::$second);
                move_and_write(lab, $mover, $away, || arrive($mover, "203.0.113.77"));
            }
        }
    };
}

moves!(the_offering_side_moves, Rust, Rust, "a", 6);
moves!(the_answering_side_moves, Rust, Rust, "b", 6);
moves!(longer_away_than_the_connection_lasts_by_itself, Rust, Rust, "a", 60);

/// The same address again, as after a short loss of the Wi-Fi: this works with Python too.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn python_keeps_the_room_when_the_same_address_comes_back() {
    if in_net_lab("lan", "python_keeps_the_room_when_the_same_address_comes_back") {
        move_and_write(lab(Program::Rust, Program::Python), "a", 6, || arrive("a", "203.0.113.11"));
    }
}

/// Python goes on sending to the old address, so nothing can come back, no confirmation either. The room ends on both sides as
/// it always did, and Rust says which messages it knows nothing about.
fn python_stays_behind(first: Program, second: Program, mover: &str) {
    let Lab { mut a, mut b, server: _server, homes: _homes } = lab(first, second);
    leave(mover);
    sleep(Duration::from_secs(5));
    arrive(mover, "203.0.113.77");
    let (rust, python) = if mover == "a" { (&mut a, &mut b) } else { (&mut b, &mut a) };
    rust.send("does this arrive?");
    rust.wait_long(&format!("1 message to {} was not delivered, or not confirmed", python.name), 90);
    rust.wait(&format!("{} disconnected", python.name));
    python.wait_long(&format!("{} disconnected", rust.name), 90);
    assert!(python.output().matches("does this arrive?").count() <= 1);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn python_does_not_follow_rust() {
    if in_net_lab("lan", "python_does_not_follow_rust") {
        python_stays_behind(Program::Rust, Program::Python, "a");
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn an_offering_python_does_not_follow_rust() {
    if in_net_lab("lan", "an_offering_python_does_not_follow_rust") {
        python_stays_behind(Program::Python, Program::Rust, "b");
    }
}

/// Both behind routers and connected directly. The router of the one who stays lets in only whom it knows, so they meet at the
/// relay. Without a relay such a room ends: nobody can tell the one who stays about the new address (DECISIONS.md, section 18).
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn moving_behind_a_router() {
    if in_net_lab("open", "moving_behind_a_router") {
        let (_stun, _turn) = (Helper::stun(), Helper::turn());
        let turn = Turn { url: "turn:203.0.113.1:3478?transport=udp", secret: SECRET };
        let lab = lab_with(Program::Rust, Program::Rust, Server::start_on(INTERNET, Some(turn)));
        assert!(!lab.a.output().contains("using the encrypted TURN relay"));
        move_and_write(lab, "a", 6, || arrive_at_home("a", "192.168.11.77", "192.168.11.1"));
    }
}

/// Only the relay is left between them, and the one who moves needs a new one.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn moving_with_a_relay() {
    if in_net_lab("relay-only", "moving_with_a_relay") {
        let (_stun, _turn) = (Helper::stun(), Helper::turn());
        let turn = Turn { url: "turn:203.0.113.1:3478?transport=udp", secret: SECRET };
        let lab = lab_with(Program::Rust, Program::Rust, Server::start_on(INTERNET, Some(turn)));
        assert!(lab.a.output().contains("using the encrypted TURN relay"));
        move_and_write(lab, "a", 6, || arrive_at_home("a", "192.168.11.77", "192.168.11.1"));
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_file_goes_on_after_the_move() {
    if !in_net_lab("lan", "a_file_goes_on_after_the_move") {
        return;
    }
    let Lab { mut a, mut b, server: _server, homes } = lab(Program::Rust, Program::Rust);
    let file = homes[0].path().join("large.bin");
    let data: Vec<u8> = (0..300_000_000_u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    std::fs::write(&file, &data).unwrap();
    // Slow enough to be in the middle of it.
    let slow = "qdisc add dev eth0 root tbf rate 200mbit burst 256k latency 50ms".split(' ');
    assert!(Command::new("tc").args(["-n", "a"]).args(slow).status().unwrap().success());
    a.send(&format!("/send {}", file.display()));
    b.wait("/file accept ");
    let code = b.next_word();
    b.send(&format!("/file accept {code}"));
    b.wait("downloading");
    leave("a");
    a.send("next to the file");
    sleep(Duration::from_secs(6));
    assert!(!b.output().contains("verified"), "it was too fast for this test");
    arrive("a", "203.0.113.77");
    b.wait("atest1 > next to the file");
    b.wait_long("file received and verified", 120);
    a.wait_long("file sent and verified", 30);
    assert!(!b.output().contains("paused"));
    let got = homes[1].path().join("Downloads/Wire/Files/large.bin");
    assert!(std::fs::read(got).unwrap() == data);
}

/// `b` has only a link for the group, no room.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_group_goes_on_after_the_move() {
    if !in_net_lab("lan", "a_group_goes_on_after_the_move") {
        return;
    }
    let server = Server::start_on(INTERNET, None);
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let mut a = Client::start_in(Some("a"), Program::Rust, "atest1", homes[0].path(), &server);
    let mut b = Client::start_in(Some("b"), Program::Rust, "btest2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    a.send("/group create duo btest2");
    b.wait("invited you to group duo");
    b.send("/group accept duo");
    sleep(Duration::from_secs(1));
    for person in [&mut a, &mut b] {
        person.send("/group open duo");
        person.wait("group open: duo");
    }
    a.send("hello group");
    b.wait("[duo] atest1 > hello group");
    leave("b");
    let texts: Vec<String> = (0..3).map(|n| format!("group wrote {n}")).collect();
    texts.iter().for_each(|text| a.send(text));
    sleep(Duration::from_secs(6));
    arrive("b", "203.0.113.77");
    b.wait(texts.last().unwrap());
    b.send("got it");
    a.wait("[duo] btest2 > got it");
    assert_once(&b, "[duo] atest1", &texts);
}

/// The number before `what` in the last report.
fn number(client: &mut Client, command: &str, line: &str, what: &str) -> f64 {
    client.skip();
    client.send(command);
    client.wait(line);
    let words = client.rest_of_line();
    let number = words.split(what).next().and_then(|start| start.trim().rsplit(' ').next()?.parse().ok());
    number.unwrap_or_else(|| panic!("no number before {what:?} in {words:?}"))
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_share_goes_on_after_the_move() {
    if !in_net_lab("lan", "a_share_goes_on_after_the_move") {
        return;
    }
    for mover in ["a", "b"] {
        let Lab { mut a, mut b, server: _server, homes: _homes } = lab(Program::Rust, Program::Rust);
        a.send("/share --res 720p --fps 30");
        b.wait("/share accept ");
        let code = b.next_word();
        b.send(&format!("/share accept {code}"));
        sleep(Duration::from_secs(4));
        assert!(number(&mut b, "/share stats", "watching atest1", " pictures") > 10.0);
        leave(mover);
        sleep(Duration::from_secs(5));
        arrive(mover, "203.0.113.77");
        let back = Instant::now();
        // The report looks back 10 seconds.
        while number(&mut b, "/share stats", "watching atest1", " pictures") < 20.0 {
            assert!(back.elapsed() < Duration::from_secs(40), "no pictures any more");
            sleep(Duration::from_millis(500));
        }
        eprintln!(
            "{mover} moved: the share had its speed again {:.0} s after the return",
            back.elapsed().as_secs_f64()
        );
        ip(mover, "addr flush dev eth0");
        arrive(mover, if mover == "a" { "203.0.113.11" } else { "203.0.113.12" });
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn a_call_goes_on_after_the_move() {
    let test = "a_call_goes_on_after_the_move";
    if std::env::var_os("WIRE_AUDIO_LAB").is_none() {
        let lab = checkout("rust/crates/wire-voice/tests/audio_lab.sh");
        let mut command = Command::new("sh");
        command.arg(lab).arg(std::env::current_exe().unwrap()).args([
            "--exact",
            test,
            "--include-ignored",
            "--nocapture",
        ]);
        assert!(command.status().unwrap().success());
        return;
    }
    if !in_net_lab("lan", test) {
        return;
    }
    let Lab { mut a, mut b, server: _server, homes: _homes } = lab(Program::Rust, Program::Rust);
    for person in [&mut a, &mut b] {
        person.send("/voice mode open");
        person.send("/voice noise 0"); // the sound of this test is one
    }
    // Opus sends nothing while it is quiet, so there has to be a sound.
    let sound = "pacat --playback --device=room --rate=48000 --channels=1 --format=s16le /dev/urandom";
    let mut sound = Command::new("sh").args(["-c", &format!("exec {sound}")]).spawn().unwrap();
    a.send("/call");
    b.wait("wants a voice call");
    b.send("/acceptcall atest1");
    a.wait("voice call connected");
    sleep(Duration::from_secs(4));
    let heard = |client: &mut Client, line: &str| number(client, "/voice stats", line, " packets");
    assert!(heard(&mut b, "atest1: ") > 20.0);
    leave("a");
    sleep(Duration::from_secs(6));
    arrive("a", "203.0.113.77");
    sleep(Duration::from_secs(4));
    let before = [heard(&mut a, "btest2: "), heard(&mut b, "atest1: ")];
    sleep(Duration::from_secs(3));
    let after = [heard(&mut a, "btest2: "), heard(&mut b, "atest1: ")];
    let _ = sound.kill();
    let _ = sound.wait();
    eprintln!("packets heard 4 and 7 s after the return: {before:?} {after:?}");
    assert!(after[0] > before[0] + 50.0 && after[1] > before[1] + 50.0);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn whoever_does_not_come_back_has_not_got_the_messages() {
    if !in_net_lab("lan", "whoever_does_not_come_back_has_not_got_the_messages") {
        return;
    }
    let Lab { mut a, b: _b, server: _server, homes: _homes } = lab(Program::Rust, Program::Rust);
    leave("b");
    a.send("into the void");
    a.wait("btest2 interrupted");
    a.send("this as well");
    a.wait_long("2 messages to btest2 were not delivered", 200);
    a.wait("btest2 disconnected");
    a.send("/history btest2");
    a.wait("into the void  not delivered");
    a.wait("this as well  not delivered");
    assert!(!a.output().contains("quoted\"  not delivered"), "that one was read");
}
