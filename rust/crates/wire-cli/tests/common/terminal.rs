//! The program in a terminal emulator of 20 rows and 60 columns.
#![allow(dead_code)] // each test file uses a part of this
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::common::*;

pub struct Terminal {
    pub process: Child,
    keys: ChildStdin,
    screen: Arc<Mutex<vt100::Parser>>,
    pub raw: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    pub fn start(home: &Path, server: &Server) -> Terminal {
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

    pub fn press(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).unwrap();
        self.keys.flush().unwrap();
    }

    pub fn text(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    #[track_caller]
    pub fn sees(&self, what: &str, test: impl Fn(&str) -> bool) {
        let start = Instant::now();
        while !test(&self.text()) {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}:\n{}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[track_caller]
    pub fn shows(&self, text: &str) {
        self.sees(text, |screen| screen.contains(text));
    }

    /// The last line on the screen.
    #[track_caller]
    pub fn line_is(&self, line: &str) {
        self.sees(line, |screen| {
            screen.trim_end().lines().last().is_some_and(|last| last.trim_end() == line.trim_end())
        });
    }

    pub fn sign_up(&mut self, name: &str) {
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
