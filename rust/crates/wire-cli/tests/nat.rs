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

/// TLS in front of the TURN server's TCP port, with a certificate only this lab knows.
const TLS_FRONT: &str = r#"
import asyncio, ssl, sys
async def copy(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except OSError:
        pass
    finally:
        writer.close()
async def connected(reader, writer):
    turn_reader, turn_writer = await asyncio.open_connection("203.0.113.1", 3478)
    await asyncio.gather(copy(reader, turn_writer), copy(turn_reader, writer))
async def main():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(sys.argv[1], sys.argv[2])
    server = await asyncio.start_server(connected, "203.0.113.1", 5349, ssl=context)
    print("ready", flush=True)
    await server.serve_forever()
asyncio.run(main())
"#;

fn through_tls(first: Program, second: Program) {
    use std::io::BufRead;
    let (key, certificate) = ("/run/wire-test-key.pem", "/run/wire-test-certificate.pem");
    // An authority and a certificate signed by it. rustls takes no certificate that is both.
    let make = |name: &str, more: &[&str]| {
        let made = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "2"])
            .args(["-subj", &format!("/CN={name}")])
            .args(more)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    };
    let root_key = "/run/wire-test-root-key.pem";
    make("Wire test authority", &["-keyout", root_key, "-out", TEST_ROOT]);
    let address = ["-addext", "subjectAltName=IP:203.0.113.1", "-addext", "basicConstraints=critical,CA:FALSE"];
    let signed = ["-CA", TEST_ROOT, "-CAkey", root_key, "-keyout", key, "-out", certificate];
    make("Wire test relay", &[&address[..], &signed[..]].concat());
    let mut front =
        Command::new(python()).args(["-c", TLS_FRONT, certificate, key]).stdout(Stdio::piped()).spawn().unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(front.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    let _front = Helper(front);
    assert_eq!(ready, "ready\n");
    through_turn(first, second, "turns:203.0.113.1:5349?transport=tcp");

    // This process has not been told to trust the certificate. The name and password are good for a day.
    let script = format!(
        "u=$(($(date +%s)+86400)):x; echo $u; printf %s $u | openssl dgst -sha1 -hmac '{SECRET}' -binary | base64"
    );
    let output = String::from_utf8(Command::new("sh").args(["-c", &script]).output().unwrap().stdout).unwrap();
    let [username, credential] = output.lines().collect::<Vec<_>>()[..] else { panic!("{output}") };
    let _turn = Helper::turn();
    // The one before used the same port, and the system may not give it back at once.
    let begun = std::time::Instant::now();
    while std::net::TcpStream::connect("203.0.113.1:3478").is_err() {
        assert!(begun.elapsed().as_secs() < 30, "the relay does not start");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    eprintln!("the relay listens after {:?}", begun.elapsed());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let relay = |url: &str| {
        let turn = wire_core::directory::Turn {
            urls: vec![url.into()],
            username: username.into(),
            credential: credential.into(),
        };
        let servers = wire_p2p::network::IceServers { stun: None, turn: Some(turn) };
        runtime.block_on(wire_p2p::network::kinds_of_addresses(&servers)).unwrap().contains(&"relay")
    };
    assert!(relay("turn:203.0.113.1:3478?transport=tcp"), "the name and password are right");
    assert!(!relay("turns:203.0.113.1:5349?transport=tcp"), "nobody vouches for this certificate");
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn turn_over_tls_with_python() {
    if in_lab("relay-only", "turn_over_tls_with_python") {
        through_tls(Program::Python, Program::Rust);
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and WIRE_TEST_TURNSERVER"]
fn turn_over_tls_between_two_rust_clients() {
    if in_lab("relay-only", "turn_over_tls_between_two_rust_clients") {
        through_tls(Program::Rust, Program::Rust);
    }
}
