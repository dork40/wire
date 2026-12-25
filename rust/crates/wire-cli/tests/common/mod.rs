//! Starts the real programs with throwaway accounts in temporary folders: wire-rs, `wire.py` and
//! `wire-server.py`, all from this checkout.
#![allow(dead_code)] // each test file uses a part of this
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
pub const HOST: &str = "127.0.0.2";
/// Trusted by the programs when a test has made it. Only nat_lab.sh has a /run where that is possible.
pub const TEST_ROOT: &str = "/run/wire-test-root.pem";
pub const PASSWORD: &str = "correct horse battery 9";

pub fn python() -> String {
    std::env::var("WIRE_TEST_PYTHON").expect("set WIRE_TEST_PYTHON to a Python with wire's dependencies")
}

pub fn checkout(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(file)
}

/// What the directory hands to its users.
#[derive(Clone, Copy)]
pub struct Turn {
    pub url: &'static str,
    pub secret: &'static str,
}

pub struct Server {
    process: Child,
    host: &'static str,
    turn: Option<Turn>,
    port: u16,
    state: TempDir,
}

impl Server {
    pub fn start() -> Server {
        Server::start_on(HOST, None)
    }

    pub fn start_on(host: &'static str, turn: Option<Turn>) -> Server {
        let port = TcpListener::bind((host, 0)).unwrap().local_addr().unwrap().port();
        let state = tempfile::tempdir().unwrap();
        Server { process: Self::run(host, port, state.path(), turn), host, turn, port, state }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Its files.
    pub fn state(&self) -> PathBuf {
        self.state.path().join("state")
    }

    pub fn stop(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    pub fn restart(&mut self) {
        self.process = Self::run(self.host, self.port, self.state.path(), self.turn);
    }

    fn run(host: &str, port: u16, state: &Path, turn: Option<Turn>) -> Child {
        let mut command = Command::new(python());
        if let Some(turn) = turn {
            command.env("WIRE_TURN_URLS", turn.url).env("WIRE_TURN_SECRET", turn.secret);
        }
        let process = command
            .arg(checkout("wire-server.py"))
            .env("WIRE_HOST", host)
            .env("WIRE_PORT", port.to_string())
            .env("WIRE_STATE", state.join("state"))
            .env_remove("WIRE_BACKUP_DIR")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while TcpStream::connect((host, port)).is_err() {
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

/// A data folder with this server in it, and surroundings in which nothing reaches the desktop or the internet.
pub fn prepare(command: &mut Command, home: &Path, server: &Server) {
    // Written before the first start, so no client ever looks at the public server.
    let data = home.join("data/wire");
    std::fs::create_dir_all(&data).unwrap();
    let config = format!(r#"{{"mode": "private", "host": "{}", "port": {}}}"#, server.host, server.port);
    std::fs::write(data.join("server.json"), config).unwrap();
    for camera in ["camera1", "camera2"] {
        std::fs::write(home.join(camera), "").unwrap();
    }
    #[cfg(unix)]
    {
        // Notifications go into a file instead of onto the desktop of whoever runs the tests.
        use std::os::unix::fs::PermissionsExt;
        let programs = home.join("bin");
        std::fs::create_dir_all(&programs).unwrap();
        let note = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", home.join("notifications").display());
        std::fs::write(programs.join("notify-send"), note).unwrap();
        std::fs::set_permissions(programs.join("notify-send"), PermissionsExt::from_mode(0o755)).unwrap();
        command.env("PATH", format!("{}:{}", programs.display(), std::env::var("PATH").unwrap()));
    }
    // In the lab for sound there are only virtual speakers. Elsewhere their names go into a file instead.
    if std::env::var_os("WIRE_AUDIO_LAB").is_none() {
        command.env("WIRE_TEST_SOUNDS", home.join("sounds"));
    }
    if Path::new(TEST_ROOT).exists() {
        command.env("SSL_CERT_FILE", TEST_ROOT);
    }
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home.join("data"))
        .env("WIRE_NO_UPDATE_CHECK", "1")
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("WIRE_TEST_MEDIA", home.join("camera")) // made-up pictures, no windows
        .env("WIRE_OPENH264", checkout("rust/target/openh264")) // fetched once, not for every test
        .env_remove("WIRE_DIRECTORY_KEY")
        .env_remove("WIRE_TURN_URL")
        .env("WIRE_STUN", "")
        .env_remove("DBUS_SESSION_BUS_ADDRESS");
}

#[derive(Clone, Copy, PartialEq)]
pub enum Program {
    Rust,
    Python,
}

pub struct Client {
    pub name: &'static str,
    process: Child,
    input: ChildStdin,
    output: Arc<Mutex<String>>,
    seen: usize,
}

impl Client {
    pub fn start(program: Program, name: &'static str, home: &Path, server: &Server) -> Client {
        Client::start_in(None, program, name, home, server)
    }

    /// `network` is the name of a network namespace.
    pub fn start_in(
        network: Option<&str>,
        program: Program,
        name: &'static str,
        home: &Path,
        server: &Server,
    ) -> Client {
        // A new session has no terminal, so Python's getpass reads the password from stdin.
        let mut words = match network {
            Some(network) => ["ip", "netns", "exec", network, "setsid", "--wait"].map(str::to_owned).to_vec(),
            None if cfg!(unix) => ["setsid", "--wait"].map(str::to_owned).to_vec(),
            // getpass reads the keys of the console there, so Python cannot be tested this way.
            None => Vec::new(),
        };
        words.extend(match program {
            Program::Rust => vec![env!("CARGO_BIN_EXE_wire-rs").to_owned()],
            Program::Python => vec![python(), checkout("wire.py").to_str().unwrap().to_owned()],
        });
        let mut command = Command::new(&words[0]);
        command.args(&words[1..]);
        prepare(&mut command, home, server);
        if network.is_some() {
            command.env("WIRE_STUN", "stun.l.google.com:19302"); // the lab has its own
        }
        let mut process = command
            .env("PYTHONUNBUFFERED", "1")
            .env("TERM", "dumb")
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

    /// The program ends without a chance to clean up.
    pub fn crash(&mut self) {
        if cfg!(unix) { self.signal("-9") } else { self.process.kill().unwrap() }
    }

    /// What a closing desktop does.
    pub fn stop(&mut self) {
        self.signal("-TERM");
    }

    pub fn new_output(&self) -> String {
        self.output()[self.seen..].to_owned()
    }

    fn signal(&self, signal: &str) {
        // The process we know is `setsid`, waiting for the program.
        let id = self.process.id();
        let children = std::fs::read_to_string(format!("/proc/{id}/task/{id}/children")).unwrap();
        let id = children.split_whitespace().next().map_or(id.to_string(), str::to_owned);
        assert!(Command::new("kill").args([signal, &id]).status().unwrap().success());
    }

    pub fn send(&mut self, line: &str) {
        writeln!(self.input, "{line}").unwrap();
    }

    /// Later waits ignore what has been printed so far.
    pub fn skip(&mut self) {
        self.seen = self.output.lock().unwrap().len();
    }

    /// Waits for text in the output after the last match.
    pub fn wait(&mut self, needle: &str) {
        if let Err(problem) = self.try_wait(needle) {
            panic!("{problem}");
        }
    }

    pub fn wait_long(&mut self, needle: &str, seconds: u64) {
        if let Err(problem) = self.wait_for(needle, Duration::from_secs(seconds)) {
            panic!("{problem}");
        }
    }

    pub fn try_wait(&mut self, needle: &str) -> Result<(), String> {
        self.wait_for(needle, Duration::from_secs(75))
    }

    fn wait_for(&mut self, needle: &str, limit: Duration) -> Result<(), String> {
        let start = Instant::now();
        loop {
            let all = self.output.lock().unwrap().clone();
            if let Some(at) = all[self.seen..].find(needle) {
                self.seen += at + needle.len();
                return Ok(());
            }
            if start.elapsed() > limit {
                return Err(format!("{}: no {needle:?} in:\n{all}", self.name));
            }
            sleep(Duration::from_millis(30));
        }
    }

    /// The word after the last match.
    pub fn next_word(&mut self) -> String {
        let line = self.rest_of_line();
        line.split_whitespace().next().expect("a word").to_owned()
    }

    pub fn rest_of_line(&mut self) -> String {
        let all = self.output();
        all[self.seen..].lines().next().unwrap_or_default().to_owned()
    }

    pub fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    pub fn sign_up(&mut self) {
        for line in [&format!("signup {}", self.name), PASSWORD, PASSWORD] {
            self.send(line);
        }
        self.wait("made user");
        self.log_in();
    }

    pub fn log_in(&mut self) {
        self.send(&format!("login {}", self.name));
        self.send(PASSWORD);
        self.wait("username directory online");
        self.send("/friends"); // answered only once the server has stored the account
        self.wait("FRIENDS");
    }

    pub fn quit(mut self) {
        self.send("/quit");
        self.has_ended();
    }

    pub fn has_ended(&mut self) {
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
        // What the others said explains most failures.
        if std::thread::panicking() {
            eprintln!("--- {}:\n{}", self.name, self.output());
        }
    }
}

pub fn open_room(asking: &mut Client, accepting: &mut Client) {
    asking.send(&format!("/open {}", accepting.name));
    accepting.wait(&format!("{} wants to open a room", asking.name));
    accepting.send(&format!("/accept {}", asking.name));
    asking.wait(&format!("room open: {}", accepting.name));
    accepting.wait(&format!("room open: {}", asking.name));
}

pub fn chat(one: &mut Client, two: &mut Client) {
    one.send("first ✓ \"quoted\"");
    two.wait(&format!("{} > first ✓ \"quoted\"", one.name));
    two.send("réponse 🙂");
    one.wait(&format!("{} > réponse 🙂", two.name));
}

/// The servers' address in nat_lab.sh.
pub const INTERNET: &str = "203.0.113.1";
pub const SECRET: &str = "a secret for the test server only, 0123456789";

/// A STUN or TURN server.
pub struct Helper(pub Child);

impl Helper {
    pub fn start(port: &str, options: &[&str]) -> Helper {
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

    pub fn stun() -> Helper {
        Helper::start("19302", &["--stun-only"])
    }

    pub fn turn() -> Helper {
        Helper::start("3478", &["--use-auth-secret", "--static-auth-secret", SECRET, "--realm", "wire.test"])
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs this same test again inside nat_lab.sh. True when we are already there.
pub fn in_net_lab(paths: &str, test: &str) -> bool {
    if std::env::var_os("WIRE_LAB").is_some() {
        return true;
    }
    let status = Command::new("unshare")
        .args(["-rnm", "sh"])
        .arg(checkout("rust/crates/wire-cli/tests/nat_lab.sh"))
        .arg(paths)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .env("WIRE_LAB", "1")
        .status()
        .unwrap();
    assert!(status.success());
    false
}

/// `first` sorts lower and therefore creates the WebRTC offer; `second` answers.
pub fn friends_and_chat(first: Program, second: Program) {
    friends_and_chat_in([None, None], first, second, Server::start(), "");
}

/// `expected` has to be in the output of the first Rust client.
pub fn friends_and_chat_in(
    networks: [Option<&str>; 2],
    first: Program,
    second: Program,
    mut server: Server,
    expected: &str,
) {
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Client::start_in(networks[0], first, "atest1", home_a.path(), &server);
    let mut b = Client::start_in(networks[1], second, "btest2", home_b.path(), &server);
    a.sign_up();
    b.sign_up();

    a.send("/friend add btest2");
    b.wait("friend request from atest1");
    b.send("/friend accept atest1");
    a.wait("friends with btest2");
    b.wait("friends with atest1");

    open_room(&mut b, &mut a);
    chat(&mut a, &mut b);
    let rust = if first == Program::Rust { &a } else { &b };
    assert!(rust.output().contains(expected), "no {expected:?} in:\n{}", rust.output());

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

pub struct Pair {
    pub a: Client,
    pub b: Client,
    pub home_a: TempDir,
    pub home_b: TempDir,
    pub _server: Server,
}

/// Both in one room.
pub fn pair(first: Program, second: Program) -> Pair {
    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Client::start(first, "atest1", home_a.path(), &server);
    let mut b = Client::start(second, "btest2", home_b.path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    Pair { a, b, home_a, home_b, _server: server }
}
