//! Connections between two home networks behind routers: through holes found with STUN, and through a
//! TURN server when the routers let nothing else pass. Everything runs in network namespaces of its own
//! (nat_lab.sh); no packet reaches the real network.
//! Needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER (coturn's `turnserver` or a script that starts it).
#![cfg(target_os = "linux")]
mod common;

use std::process::{Child, Command, Stdio};

use common::*;

const INTERNET: &str = "203.0.113.1";
const SECRET: &str = "a secret for the test server only, 0123456789";

/// Runs this same test again inside the lab. True when we are already there.
fn in_lab(paths: &str, test: &str) -> bool {
    if std::env::var_os("WIRE_LAB").is_some() {
        return true;
    }
    let script = checkout("rust/crates/wire-cli/tests/nat_lab.sh");
    let status = Command::new("unshare")
        .args(["-rnm", "sh"])
        .arg(script)
        .arg(paths)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .env("WIRE_LAB", "1")
        .status()
        .unwrap();
    assert!(status.success());
    false
}

struct Helper(Child);

impl Helper {
    fn start(port: &str, options: &[&str]) -> Helper {
        let program = std::env::var("WIRE_TEST_TURNSERVER").expect("set WIRE_TEST_TURNSERVER");
        let mut command = Command::new(program);
        command.args(["-n", "--no-cli", "--no-tls", "--log-file=stdout", "--pidfile=/tmp/wire-test-turn.pid"]);
        command.args(["--listening-ip", INTERNET, "--relay-ip", INTERNET, "--listening-port", port]);
        // WIRE_TEST_TURNLOG=<file> shows what the server saw.
        let output = match std::env::var("WIRE_TEST_TURNLOG") {
            Ok(path) => {
                command.arg("-v");
                std::fs::File::create(format!("{path}.{port}")).unwrap().into()
            }
            Err(_) => Stdio::null(),
        };
        Helper(command.args(options).stdout(output).stderr(Stdio::null()).spawn().unwrap())
    }

    fn stun() -> Helper {
        Helper::start("19302", &["--stun-only"])
    }

    fn turn() -> Helper {
        Helper::start("3478", &["--use-auth-secret", "--static-auth-secret", SECRET, "--realm", "wire.test"])
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const HOMES: [Option<&str>; 2] = [Some("a"), Some("b")];

fn through_stun(first: Program, second: Program) {
    let _stun = Helper::stun();
    friends_and_chat_in(HOMES, first, second, Server::start_on(INTERNET, None), "");
}

fn through_turn(first: Program, second: Program, url: &'static str) {
    let (_stun, _turn) = (Helper::stun(), Helper::turn());
    let server = Server::start_on(INTERNET, Some(Turn { url, secret: SECRET }));
    friends_and_chat_in(HOMES, first, second, server, "using the encrypted TURN relay");
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn stun_rust_offers() {
    if in_lab("open", "stun_rust_offers") {
        through_stun(Program::Rust, Program::Python);
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn stun_python_offers() {
    if in_lab("open", "stun_python_offers") {
        through_stun(Program::Python, Program::Rust);
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn turn_over_udp_rust_offers() {
    if in_lab("relay-only", "turn_over_udp_rust_offers") {
        through_turn(Program::Rust, Program::Python, "turn:203.0.113.1:3478?transport=udp");
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn turn_over_tcp_python_offers() {
    if in_lab("relay-only", "turn_over_tcp_python_offers") {
        through_turn(Program::Python, Program::Rust, "turn:203.0.113.1:3478?transport=tcp");
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn turn_between_two_rust_clients() {
    if in_lab("relay-only", "turn_between_two_rust_clients") {
        through_turn(Program::Rust, Program::Rust, "turn:203.0.113.1:3478?transport=udp");
    }
}
