//! The real programs against each other: wire-rs, `wire.py` and `wire-server.py`, all from this
//! checkout, on the loopback interface with throwaway accounts in temporary folders.
//! Run with `cargo test -- --include-ignored` and WIRE_TEST_PYTHON set (see scripts/vectors.py).
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// Not 127.0.0.1: for that address `wire.py` starts a second server of its own on port 47666,
/// reachable from the network, and leaves it running.
const HOST: &str = "127.0.0.2";
const PASSWORD: &str = "correct horse battery 9";

fn python() -> String {
    std::env::var("WIRE_TEST_PYTHON").expect("set WIRE_TEST_PYTHON to a Python with wire's dependencies")
}

fn checkout(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(file)
}

struct Server {
    process: Child,
    port: u16,
    state: TempDir,
}

impl Server {
    fn start() -> Server {
        let port = TcpListener::bind((HOST, 0)).unwrap().local_addr().unwrap().port();
        let state = tempfile::tempdir().unwrap();
        Server { process: Self::run(port, state.path()), port, state }
    }

    fn stop(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    fn restart(&mut self) {
        self.process = Self::run(self.port, self.state.path());
    }

    fn run(port: u16, state: &Path) -> Child {
        let process = Command::new(python())
            .arg(checkout("wire-server.py"))
            .env("WIRE_HOST", HOST)
            .env("WIRE_PORT", port.to_string())
            .env("WIRE_STATE", state.join("state"))
            .env_remove("WIRE_BACKUP_DIR")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while TcpStream::connect((HOST, port)).is_err() {
            assert!(start.elapsed() < Duration::from_secs(15), "server did not start");
            sleep(Duration::from_millis(50));
        }
        process
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Program {
    Rust,
    Python,
}

struct Client {
    name: &'static str,
    process: Child,
    input: ChildStdin,
    output: Arc<Mutex<String>>,
    seen: usize,
}

impl Client {
    fn start(program: Program, name: &'static str, home: &Path, server: &Server) -> Client {
        // Written before the first start, so no client ever looks at the public server.
        let data = home.join("data/wire");
        std::fs::create_dir_all(&data).unwrap();
        let config = format!(r#"{{"mode": "private", "host": "{HOST}", "port": {}}}"#, server.port);
        std::fs::write(data.join("server.json"), config).unwrap();
        // A new session has no terminal, so Python's getpass reads the password from stdin.
        let mut command = Command::new("setsid");
        command.arg("--wait");
        match program {
            Program::Rust => command.arg(env!("CARGO_BIN_EXE_wire-rs")),
            Program::Python => command.arg(python()).arg(checkout("wire.py")),
        };
        let mut process = command
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("PYTHONUNBUFFERED", "1")
            .env("TERM", "dumb")
            .env_remove("WIRE_DIRECTORY_KEY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS") // no desktop notifications
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let streams: [Box<dyn std::io::Read + Send>; 2] =
            [Box::new(process.stdout.take().unwrap()), Box::new(process.stderr.take().unwrap())];
        for stream in streams {
            let output = output.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let mut all = output.lock().unwrap();
                    all.push_str(&line);
                    all.push('\n');
                }
            });
        }
        let input = process.stdin.take().unwrap();
        Client { name, process, input, output, seen: 0 }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.input, "{line}").unwrap();
    }

    /// Waits for text in the output after the last match.
    fn wait(&mut self, needle: &str) {
        let start = Instant::now();
        loop {
            let all = self.output.lock().unwrap().clone();
            if let Some(at) = all[self.seen..].find(needle) {
                self.seen += at + needle.len();
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(75), "{}: no {needle:?} in:\n{all}", self.name);
            sleep(Duration::from_millis(30));
        }
    }

    fn sign_up(&mut self) {
        for line in [&format!("signup {}", self.name), PASSWORD, PASSWORD] {
            self.send(line);
        }
        self.wait("made user");
        self.log_in();
    }

    fn log_in(&mut self) {
        self.send(&format!("login {}", self.name));
        self.send(PASSWORD);
        self.wait("username directory online");
        self.send("/friends"); // answered only once the server has stored the account
        self.wait("FRIENDS");
    }

    fn quit(mut self) {
        self.send("/quit");
        let start = Instant::now();
        while self.process.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(15), "{} did not quit", self.name);
            sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn open_room(asking: &mut Client, accepting: &mut Client) {
    asking.send(&format!("/open {}", accepting.name));
    accepting.wait(&format!("{} wants to open a room", asking.name));
    accepting.send(&format!("/accept {}", asking.name));
    asking.wait(&format!("room open: {}", accepting.name));
    accepting.wait(&format!("room open: {}", asking.name));
}

fn chat(one: &mut Client, two: &mut Client) {
    one.send("first ✓ \"quoted\"");
    two.wait(&format!("{} > first ✓ \"quoted\"", one.name));
    two.send("réponse 🙂");
    one.wait(&format!("{} > réponse 🙂", two.name));
}

/// `first` sorts lower and therefore creates the WebRTC offer; `second` answers.
fn friends_and_chat(first: Program, second: Program) {
    let mut server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Client::start(first, "atest1", home_a.path(), &server);
    let mut b = Client::start(second, "btest2", home_b.path(), &server);
    a.sign_up();
    b.sign_up();

    a.send("/friend add btest2");
    b.wait("friend request from atest1");
    b.send("/friend accept atest1");
    a.wait("friends with btest2");
    b.wait("friends with atest1");

    open_room(&mut b, &mut a);
    chat(&mut a, &mut b);

    // Without a server only a direct connection can still carry messages.
    server.stop();
    a.wait("directory disconnected");
    b.wait("directory disconnected");
    a.send("still here without the server");
    b.wait("atest1 > still here without the server");
    b.send("me too");
    a.wait("btest2 > me too");

    // Both come back by themselves, and the open room is not disturbed.
    server.restart();
    a.wait("username directory online");
    b.wait("username directory online");
    a.send("after the restart");
    b.wait("atest1 > after the restart");

    // When Rust leaves, the peer notices at once. Python sometimes exits before its goodbye is
    // sent; then the peer has to wait for the connection to time out (about 35 s).
    let left = Instant::now();
    a.quit();
    b.wait("atest1 disconnected");
    assert!(first == Program::Python || left.elapsed() < Duration::from_secs(5));
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn rust_offers_python_answers() {
    friends_and_chat(Program::Rust, Program::Python);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn python_offers_rust_answers() {
    friends_and_chat(Program::Python, Program::Rust);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn rust_offers_rust_answers() {
    friends_and_chat(Program::Rust, Program::Rust);
}

/// One data folder used by both programs in turn: account, stored identities and history.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn both_programs_share_an_account_and_its_history() {
    let server = Server::start();
    let (home, other_home, new_home) =
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut other = Client::start(Program::Python, "other1", other_home.path(), &server);
    other.sign_up();
    for (round, program) in [Program::Rust, Program::Python, Program::Rust].into_iter().enumerate() {
        let mut me = Client::start(program, "shared1", home.path(), &server);
        if round == 0 {
            me.sign_up()
        } else {
            me.log_in()
        }
        me.send("/open other1");
        other.wait("shared1 wants to open a room");
        other.send("/accept shared1");
        // Python prints the earlier messages after "room open", Rust before it.
        if program == Program::Python {
            me.wait("room open: other1");
        }
        for earlier in 0..round {
            me.wait(&format!("shared1 > round {earlier}"));
            me.wait(&format!("other1 > answer {earlier}"));
        }
        other.wait("room open: shared1");
        if program == Program::Rust {
            me.wait("room open: other1");
        }
        me.send(&format!("round {round}"));
        other.wait(&format!("shared1 > round {round}"));
        other.send(&format!("answer {round}"));
        me.wait(&format!("other1 > answer {round}"));
        me.quit();
        other.wait("shared1 disconnected");
    }
    // The encrypted backup made by Python restores on a new computer with Rust.
    other.quit();
    let mut restored = Client::start(Program::Rust, "other1", new_home.path(), &server);
    restored.send("login other1");
    restored.send(PASSWORD);
    restored.wait("encrypted identity restored");
    restored.wait("username directory online");
}
