//! Somebody changes to another network while a room is open: the address goes away and later a different one appears.
//! Runs in network namespaces (nat_lab.sh); the real network is never touched. Needs WIRE_TEST_PYTHON.
#![cfg(target_os = "linux")]
mod common;

use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::*;
use tempfile::TempDir;

const SERVER: &str = "203.0.113.1";

fn ip(network: &str, words: &str) {
    let status = Command::new("ip").args(["-n", network]).args(words.split(' ')).status().unwrap();
    assert!(status.success(), "ip -n {network} {words}");
}

struct Lab {
    a: Client,
    b: Client,
    server: Server,
    _homes: [TempDir; 2],
}

/// `a` makes the WebRTC offer. Both are on one network and have a room open.
fn lab(first: Program, second: Program) -> Lab {
    let server = Server::start_on(SERVER, None);
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let mut a = Client::start_in(Some("a"), first, "atest1", homes[0].path(), &server);
    let mut b = Client::start_in(Some("b"), second, "btest2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    chat(&mut a, &mut b);
    Lab { a, b, server, _homes: homes }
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
fn move_and_write(first: Program, second: Program, mover: &str, away: u64) {
    let Lab { mut a, mut b, server: _server, _homes } = lab(first, second);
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
    arrive(mover, "203.0.113.77");
    let back = Instant::now();
    b.wait(from_a.last().unwrap());
    a.wait(from_b.last().unwrap());
    eprintln!(
        "{mover} was away for {away} s; everything was there {:.1} s after the return",
        back.elapsed().as_secs_f64()
    );
    assert_once(&b, "atest1", &from_a);
    assert_once(&a, "btest2", &from_b);
    // And it goes on as before.
    a.send("afterwards");
    b.wait("atest1 > afterwards");
    b.send("yes, still here");
    a.wait("btest2 > yes, still here");
    assert!(!a.output().contains("disconnected\n") && !b.output().contains("disconnected\n"));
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
                move_and_write(Program::$first, Program::$second, $mover, $away);
            }
        }
    };
}

moves!(the_offering_side_moves, Rust, Rust, "a", 6);
moves!(the_answering_side_moves, Rust, Rust, "b", 6);
moves!(longer_away_than_the_connection_lasts_by_itself, Rust, Rust, "a", 60);
moves!(rust_moves_away_from_python, Rust, Python, "a", 6);
moves!(rust_moves_away_from_an_offering_python, Python, Rust, "b", 6);

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn whoever_does_not_come_back_has_not_got_the_messages() {
    if !in_net_lab("lan", "whoever_does_not_come_back_has_not_got_the_messages") {
        return;
    }
    let Lab { mut a, b: _b, server: _server, _homes } = lab(Program::Rust, Program::Rust);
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
