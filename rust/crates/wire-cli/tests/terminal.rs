//! The program in a real terminal: what somebody would see on the screen, read by a terminal emulator.
//! Needs WIRE_TEST_PYTHON for the server, and `script` from util-linux.
#![cfg(target_os = "linux")]
mod common;

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;

struct Terminal {
    process: Child,
    keys: ChildStdin,
    screen: Arc<Mutex<vt100::Parser>>,
    raw: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    fn start(home: &Path, server: &Server) -> Terminal {
        let mut command = Command::new("script");
        prepare(&mut command, home, server);
        let program = format!("stty rows 20 cols 60; exec {}", env!("CARGO_BIN_EXE_wire"));
        let mut process = command
            .args(["-qfec", &program, "/dev/null"])
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let screen = Arc::new(Mutex::new(vt100::Parser::new(20, 60, 500)));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let (mut output, shown, bytes) = (process.stdout.take().unwrap(), screen.clone(), raw.clone());
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = output.read(&mut buffer) {
                shown.lock().unwrap().process(&buffer[..read]);
                bytes.lock().unwrap().extend(&buffer[..read]);
            }
        });
        let keys = process.stdin.take().unwrap();
        Terminal { process, keys, screen, raw }
    }

    fn press(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).unwrap();
        self.keys.flush().unwrap();
    }

    fn text(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    #[track_caller]
    fn sees(&self, what: &str, test: impl Fn(&str) -> bool) {
        let start = Instant::now();
        while !test(&self.text()) {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}:\n{}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    fn shows(&self, text: &str) {
        self.sees(text, |screen| screen.contains(text));
    }

    /// The last line on the screen.
    #[track_caller]
    fn line_is(&self, line: &str) {
        self.sees(line, |screen| {
            screen.trim_end().lines().last().is_some_and(|last| last.trim_end() == line.trim_end())
        });
    }

    fn sign_up(&mut self, name: &str) {
        self.line_is("wire >");
        self.press(&format!("/signup {name}\r"));
        self.line_is("password:");
        self.press(&format!("{PASSWORD}\r"));
        self.line_is("again:");
        self.press(&format!("{PASSWORD}\r"));
        self.shows(&format!("made user {name}"));
        self.press(&format!("/login {name}\r"));
        self.line_is("password:");
        self.press(&format!("{PASSWORD}\r"));
        self.shows("username directory online");
        self.line_is(&format!("{name} >"));
        assert!(!self.text().contains(PASSWORD), "{}", self.text());
        self.press("/friends\r");
        self.shows("no friends yet");
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON"]
fn a_chat_as_it_looks() {
    let server = Server::start();
    let (home_a, home_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, mut b) = (Terminal::start(home_a.path(), &server), Terminal::start(home_b.path(), &server));
    a.sign_up("aterm1");
    b.sign_up("bterm2");
    a.press("/open bterm2\r");
    b.shows("aterm1 wants to open a room. Type: /accept aterm1");
    b.press("/accept aterm1\r");
    a.shows("room open: bterm2");
    b.shows("room open: aterm1");

    // Typing is seen by the other one, and what is unfinished survives a message.
    a.press("half a tho");
    a.line_is("aterm1 > half a tho");
    b.shows("aterm1 is typing...");
    b.press("a message in between\r");
    a.shows("bterm2 > a message in between");
    a.line_is("aterm1 > half a tho");
    a.press("\x1b[D\x1b[D\x1b[Dvery t\x1b[F");
    a.line_is("aterm1 > half a very ttho");
    a.press("\x15");
    a.line_is("aterm1 >");
    b.sees("typing is over", |screen| !screen.contains("is typing"));

    // Longer than a row, with wide characters, and pasted with a line break.
    let long = "ein langer Satz mit 你好 und 🙂 ".repeat(4);
    a.press(&format!("\x1b[200~{long}\nnext line\x1b[201~"));
    a.shows("↵next line");
    a.press("\r");
    b.shows("next line");
    b.sees("the whole text", |screen| screen.replace(['\n', ' '], "").contains(&long.replace(' ', "")));
    a.line_is("aterm1 >");

    // Up brings the last line back.
    a.press("again\r");
    a.press("\x1b[A");
    a.line_is("aterm1 > again");
    a.press("\x15");

    // The menu covers the chat; what happens meanwhile is there afterwards.
    a.press("/settings\r");
    a.shows("WIRE SETTINGS");
    a.shows("> Notifications             < On >");
    a.press("\x1b[C");
    a.shows("> Notifications             < Off >");
    a.press("\x1b[B\x1b[B\x1b[B\x1b[B");
    a.shows("> Allow group invites       < On >");
    b.press("while the menu is open\r");
    b.line_is("bterm2 >");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!a.text().contains("while the menu"), "{}", a.text());
    a.press("\x1b[A\x1b[A\x1b[A\x1b[A\x1b[D");
    a.shows("> Notifications             < On >");
    a.press("\x1b");
    a.shows("bterm2 > while the menu is open");
    a.sees("the chat is back", |screen| screen.contains("again") && !screen.contains("WIRE SETTINGS"));

    // Whoever looks at the window needs no notification.
    let notes = || std::fs::read_to_string(home_a.path().join("notifications")).unwrap_or_default();
    assert_eq!(notes(), "");
    a.press("\x1b[O"); // the window is no longer in front
    std::thread::sleep(Duration::from_millis(200));
    b.press("are you there?\r");
    a.shows("are you there?");
    std::thread::sleep(Duration::from_millis(300));
    assert!(notes().contains("new message from bterm2"), "{}", notes());

    a.press("/quit\r");
    b.shows("aterm1 disconnected");
    let start = Instant::now();
    while a.process.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10), "it does not end");
        std::thread::sleep(Duration::from_millis(20));
    }
    let raw = String::from_utf8_lossy(&a.raw.lock().unwrap()).into_owned();
    assert!(raw.contains("\x1b[?2004l") && raw.contains("\x1b[?1004l"), "the terminal is as it was");
}
