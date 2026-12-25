//! Voice calls between the real programs with a real sound server that has only virtual devices (audio_lab.sh): nothing
//! can be heard or recorded. A made-up voice goes into one microphone, and its pitch has to come out of the other speaker.
//! Needs WIRE_TEST_PYTHON, PipeWire with WirePlumber, and pactl.
#![cfg(target_os = "linux")]
mod common;
#[path = "common/terminal.rs"]
mod emulator;

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use common::*;
use emulator::Terminal;

const RATE: usize = 48_000;

/// Runs this same test again inside the lab. True when we are already there.
fn in_lab(test: &str) -> bool {
    if std::env::var_os("WIRE_AUDIO_LAB").is_some() {
        assert_eq!(std::fs::read_dir("/dev/snd").unwrap().count(), 0, "real sound cards are out of reach");
        return true;
    }
    // Sound has to be on time, and six labs at once keep a laptop too busy for that.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let status = Command::new("sh")
        .arg(checkout("rust/crates/wire-voice/tests/audio_lab.sh"))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        // Python's push-to-talk must not watch the real keyboard.
        .env("PYNPUT_BACKEND", "dummy")
        .status()
        .unwrap();
    assert!(status.success());
    false
}

fn pactl(words: &[&str]) -> String {
    let output = Command::new("pactl").args(words).output().unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Someone speaking into a virtual microphone, in syllables with pauses.
struct Speech {
    stop: Arc<AtomicBool>,
    player: Child,
}

impl Speech {
    fn into(microphone: &str, pitch: f32) -> Speech {
        let device = format!("--device={microphone}");
        let words = ["--playback", &device, "--rate=48000", "--channels=1", "--format=s16le", "--latency-msec=40"];
        let mut player = Command::new("pacat").args(words).stdin(Stdio::piped()).spawn().unwrap();
        let (stop, mut input) = (Arc::new(AtomicBool::new(false)), player.stdin.take().unwrap());
        let stopped = stop.clone();
        std::thread::spawn(move || {
            for n in 0.. {
                let t = n as f32 / RATE as f32;
                let loud = if (t * 5.0) as usize % 3 == 2 { 0.0 } else { 6000.0 };
                let wave = |times: f32| (t * times * pitch * std::f32::consts::TAU).sin();
                let sample = (loud * (wave(1.0) + 0.5 * wave(2.0) + 0.3 * wave(3.0))) as i16;
                if stopped.load(Ordering::Relaxed) || input.write_all(&sample.to_le_bytes()).is_err() {
                    return;
                }
            }
        });
        Speech { stop, player }
    }
}

impl Drop for Speech {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.player.kill();
        let _ = self.player.wait();
    }
}

/// Two seconds of what a virtual speaker plays.
fn listen(speaker: &str) -> Vec<f32> {
    let device = format!("--device={speaker}.monitor");
    let words = ["--record", &device, "--rate=48000", "--channels=1", "--format=s16le", "--latency-msec=40"];
    let mut recorder = Command::new("pacat").args(words).stdout(Stdio::piped()).spawn().unwrap();
    let mut data = vec![0; RATE * 2 * 2];
    recorder.stdout.take().unwrap().read_exact(&mut data).unwrap();
    let _ = recorder.kill();
    let _ = recorder.wait();
    data.as_chunks::<2>().0.iter().map(|bytes| f32::from(i16::from_le_bytes(*bytes))).collect()
}

/// How much of a virtual speaker's sound has each of these pitches, 0 to 1. Listens for two seconds, keeps nothing.
fn heard(speaker: &str, pitches: &[f32]) -> Vec<f32> {
    let sound = listen(speaker);
    let all: f32 = sound.iter().map(|sample| sample * sample).sum();
    if all / (sound.len() as f32) < 100.0 {
        return vec![0.0; pitches.len()];
    }
    let share = |pitch: &f32| {
        // In pieces of 50 ms, because the clocks on the way are not quite the same.
        let piece = |piece: &[f32]| {
            let (mut re, mut im) = (0.0, 0.0);
            for (n, sample) in piece.iter().enumerate() {
                let t = n as f32 / RATE as f32 * pitch * std::f32::consts::TAU;
                (re, im) = (re + sample * t.cos(), im + sample * t.sin());
            }
            2.0 * (re * re + im * im) / piece.len() as f32
        };
        sound.chunks(RATE / 20).map(piece).sum::<f32>() / all
    };
    pitches.iter().map(share).collect()
}

/// Gives a program microphone and speaker of its own: `<name>mic` and `<name>out`.
fn devices(home: &Path, name: &str) {
    for sink in ["mic", "out"] {
        pactl(&["load-module", "module-null-sink", &format!("sink_name={name}{sink}")]);
    }
    let folder = home.join("data/wire");
    std::fs::create_dir_all(&folder).unwrap();
    let ours = format!(r#"{{"microphone": "{name}mic.monitor", "speaker": "{name}out"}}"#);
    std::fs::write(folder.join("wire-rs.json"), ours).unwrap();
    // As Wire 1.x leaves it for everybody who never chose anything. That has to mean an open microphone.
    let old = r#"{"voice_mode": "ptt", "voice_ptt_key": "f12", "notifications": false}"#;
    std::fs::write(folder.join("settings.json"), old).unwrap();
}

/// Python stays with push-to-talk unless told otherwise.
fn python_devices(home: &Path, name: &str) {
    devices(home, name);
    std::fs::write(home.join("data/wire/settings.json"), r#"{"voice_mode": "open", "notifications": false}"#).unwrap();
}

fn microphones_in_use() -> usize {
    std::thread::sleep(Duration::from_millis(300));
    pactl(&["list", "short", "source-outputs"]).lines().filter(|line| !line.trim().is_empty()).count()
}

fn call(from: &mut Client, to: &mut Client) {
    from.send("/call");
    to.wait(&format!("{} wants a voice call", from.name));
    to.send(&format!("/acceptcall {}", from.name));
    to.wait("voice call connected with");
    from.wait("voice call connected with");
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn two_people_hear_each_other_and_every_way_out_releases_the_microphone() {
    if !in_lab("two_people_hear_each_other_and_every_way_out_releases_the_microphone") {
        return;
    }
    let server = Server::start();
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    devices(homes[0].path(), "a");
    devices(homes[1].path(), "b");
    let mut a = Client::start(Program::Rust, "avoice1", homes[0].path(), &server);
    // The keys of the desktop go to the program that was started last. That has to be b.
    a.wait("type /help");
    let mut b = Client::start(Program::Rust, "bvoice2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    assert_eq!(microphones_in_use(), 0);
    a.send("/call");
    b.wait("wants a voice call");
    assert_eq!(microphones_in_use(), 0, "off until the other one accepts");
    b.send("/declinecall avoice1");
    a.wait("bvoice2 declined the voice call");
    b.send("/acceptcall avoice1");
    b.wait("no voice call request from that person");
    call(&mut a, &mut b);
    assert_eq!(microphones_in_use(), 2);

    let (_one, _two) = (Speech::into("amic", 230.0), Speech::into("bmic", 330.0));
    std::thread::sleep(Duration::from_secs(1));
    let at_b = heard("bout", &[230.0, 330.0]);
    let at_a = heard("aout", &[230.0, 330.0]);
    println!("at b: {at_b:?}, at a: {at_a:?}");
    assert!(at_b[0] > 0.4 && at_b[1] < 0.05 && at_a[1] > 0.4 && at_a[0] < 0.05);
    // The made-up speech has pauses, so ask until it is not in one.
    for _ in 0..50 {
        a.skip();
        a.send("/voice stats");
        std::thread::sleep(Duration::from_millis(130));
        if a.new_output().contains("bvoice2: opus speaking") {
            break;
        }
    }
    a.wait("bvoice2: opus speaking");
    println!("{}", a.rest_of_line());

    a.send("/mute");
    a.wait("voice: muted, nobody hears you");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(heard("bout", &[230.0]), [0.0], "muted");
    a.send("/unmute");
    a.wait("voice: microphone on");
    a.send("/voice volume bvoice2 0");
    a.wait("voice volume for bvoice2: 0%");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(heard("aout", &[330.0]), [0.0], "volume 0");
    a.send("/voice volume bvoice2 100");
    a.send("/voice deafen");
    a.wait("voice: muted, deafened");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((heard("aout", &[330.0]), heard("bout", &[230.0])), (vec![0.0], vec![0.0]), "deafened");
    a.send("/voice undeafen");

    // Push-to-talk with a key of the desktop: that starts the program once more.
    a.send("/voice mode ptt");
    a.wait("voice is push-to-talk");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(heard("bout", &[230.0]), [0.0], "the key is not held");
    a.send("/voice talk on");
    a.wait("voice: talking");
    std::thread::sleep(Duration::from_millis(500));
    assert!(heard("bout", &[230.0])[0] > 0.4);
    b.send("/voice mode ptt");
    b.wait("voice is push-to-talk");
    let key = |word: &str| Command::new(env!("CARGO_BIN_EXE_wire")).args(["talk", word]).status().unwrap();
    assert!(key("on").success());
    std::thread::sleep(Duration::from_millis(500));
    assert!(heard("aout", &[330.0])[0] > 0.4, "the key of the desktop");
    assert!(key("off").success());
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(heard("aout", &[330.0]), [0.0]);

    a.send("/hangup");
    a.wait("voice call with bvoice2 ended");
    b.wait("voice call with avoice1 ended");
    assert_eq!(microphones_in_use(), 0, "after /hangup");
    a.send("/voice mode open");
    b.send("/voice mode open");
    call(&mut b, &mut a);
    b.send("/exit");
    a.wait("bvoice2 disconnected");
    assert_eq!(microphones_in_use(), 0, "after the room was closed");
    open_room(&mut a, &mut b);
    call(&mut a, &mut b);
    b.quit();
    a.wait("voice call with bvoice2 ended");
    assert_eq!(microphones_in_use(), 0, "after /quit");
}

/// Nobody chose anything here: one is new, the other comes from Wire 1.x. Then the key, and what the line above the prompt says.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn the_microphone_is_on_from_the_start_and_one_key_mutes_it() {
    if !in_lab("the_microphone_is_on_from_the_start_and_one_key_mutes_it") {
        return;
    }
    let server = Server::start();
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    devices(homes[0].path(), "a");
    devices(homes[1].path(), "b");
    std::fs::remove_file(homes[0].path().join("data/wire/settings.json")).unwrap();
    let mut a = Terminal::start(homes[0].path(), &server);
    let mut b = Client::start(Program::Rust, "bvoice2", homes[1].path(), &server);
    a.sign_up("avoice1");
    b.sign_up();
    b.send("/open avoice1");
    a.shows("bvoice2 wants to open");
    a.press("/accept bvoice2\r");
    b.wait("room open");
    a.press("/call\r");
    b.wait("wants a voice call");
    assert_eq!(microphones_in_use(), 0, "nobody has answered yet");
    b.send("/acceptcall avoice1");
    b.wait("microphone: on, /mute or Ctrl+T to mute");
    a.shows("call: microphone on (Ctrl+T mutes)");
    let (_one, _two) = (Speech::into("amic", 230.0), Speech::into("bmic", 330.0));
    std::thread::sleep(Duration::from_secs(1));
    let (at_b, at_a) = (heard("bout", &[230.0])[0], heard("aout", &[330.0])[0]);
    assert!(at_b > 0.4 && at_a > 0.4, "{at_b} {at_a}");

    a.press("half a line");
    a.press("\x14");
    a.shows("call: MUTED (Ctrl+T)");
    a.shows("half a line");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(heard("bout", &[230.0]), [0.0], "muted");
    a.press("\x14");
    a.shows("call: microphone on");
    std::thread::sleep(Duration::from_millis(500));
    assert!(heard("bout", &[230.0])[0] > 0.4);

    // Muted when the call ends; the next one begins like any other.
    a.press("\x15/mute\r");
    a.shows("call: MUTED");
    a.press("/hangup\r");
    b.wait("voice call with avoice1 ended");
    assert_eq!(microphones_in_use(), 0);
    a.sees("no line about a call", |screen| !screen.contains(" call: "));
    a.press("\x14");
    a.shows("no active voice call");
    // Also when the other side ends it.
    a.press("/call\r");
    b.wait("wants a voice call");
    b.send("/acceptcall avoice1");
    a.shows("call: microphone on");
    b.send("/hangup");
    a.sees("no line about a call", |screen| !screen.contains(" call: "));
    // Who mutes before a call is muted when it begins.
    b.send("/mute");
    b.wait("(from your next call on)");
    a.press("/call\r");
    b.wait("wants a voice call");
    b.send("/acceptcall avoice1");
    b.wait("microphone: MUTED, /unmute to talk");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(heard("aout", &[330.0]), [0.0]);
}

/// The room is open and the other program says whatever it likes. Only an own /call or /acceptcall may switch the microphone on.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn nobody_else_can_switch_the_microphone_on() {
    use wire_core::identity::Account;
    use wire_core::store::DataDir;
    use wire_core::voice::VoiceSignal;
    use wire_p2p::client::{self, ClientEvent};

    if !in_lab("nobody_else_can_switch_the_microphone_on") {
        return;
    }
    let server = Server::start();
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    devices(homes[1].path(), "b");
    let mut b = Client::start(Program::Rust, "bvoice2", homes[1].path(), &server);
    b.sign_up();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mallory = runtime.block_on(async {
        let (account, me) = Account::create("mallory", PASSWORD).unwrap();
        let data = DataDir::new(homes[0].path());
        let (mallory, mut events) = client::Client::start(data, HOST, server.port(), &account, me).await.unwrap();
        mallory.open("bvoice2").await.unwrap();
        b.wait("mallory wants to open");
        b.send("/accept mallory");
        while !matches!(events.recv().await.unwrap(), ClientEvent::RoomOpen { .. }) {}
        tokio::spawn(async move { while events.recv().await.is_some() {} });
        mallory
    });
    b.wait("room open");
    let say = |signals: Vec<VoiceSignal>| {
        runtime.block_on(async {
            for signal in signals {
                mallory.voice_signal("bvoice2", signal).await.unwrap();
            }
        });
        std::thread::sleep(Duration::from_millis(700));
        microphones_in_use()
    };
    let everything = || {
        vec![
            VoiceSignal::Accept { opus: true },
            VoiceSignal::Roster(vec!["mallory".into(), "bvoice2".into()]),
            VoiceSignal::Offer { opus: true, mesh: true },
            VoiceSignal::Accept { opus: true },
        ]
    };
    assert_eq!(say(everything()), 0);
    b.wait("mallory wants a voice call");
    b.send("/declinecall mallory");
    b.wait("voice call declined");
    assert_eq!(say(vec![VoiceSignal::Accept { opus: true }]), 0, "after a refusal");
    // An own call that was given up again.
    b.send("/call");
    b.wait("calling mallory");
    b.send("/hangup");
    b.wait("no longer calling mallory");
    assert_eq!(say(everything()), 0, "after giving up");
    // And the same words do work when they are the answer to an own call.
    b.send("/hangup");
    b.send("/declinecall mallory");
    b.send("/call");
    b.wait("calling mallory");
    assert_eq!(say(vec![VoiceSignal::Accept { opus: true }]), 1);
    assert_eq!(say(vec![VoiceSignal::End]), 0, "off again at the end");
    assert_eq!(say(everything()), 0, "after a call");
}

/// To the default speaker, which is not the one of the call here, and with the microphone off.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn a_call_can_be_heard_ringing_until_it_is_answered() {
    if !in_lab("a_call_can_be_heard_ringing_until_it_is_answered") {
        return;
    }
    let server = Server::start();
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    devices(homes[0].path(), "a");
    devices(homes[1].path(), "b");
    pactl(&["set-default-sink", "far"]);
    let mut a = Client::start(Program::Rust, "avoice1", homes[0].path(), &server);
    let mut b = Client::start(Program::Rust, "bvoice2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    let level = || {
        let sound = listen("far");
        (sound.iter().map(|sample| sample * sample).sum::<f32>() / sound.len() as f32).sqrt()
    };
    assert!(level() < 1.0);
    a.send("/call");
    b.wait("wants a voice call");
    let ringing = [level(), level(), level()];
    assert!(ringing.iter().all(|level| *level > 100.0), "{ringing:?}");
    assert_eq!(microphones_in_use(), 0);
    b.send("/declinecall avoice1");
    a.wait("bvoice2 declined the voice call");
    std::thread::sleep(Duration::from_millis(300));
    assert!(level() < 1.0, "quiet after an answer");
    a.send("/call");
    b.wait("wants a voice call");
    a.send("/hangup");
    b.wait("no longer wants to call");
    std::thread::sleep(Duration::from_millis(300));
    assert!(level() < 1.0, "quiet after they gave up");
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn python_and_rust_hear_each_other() {
    if !in_lab("python_and_rust_hear_each_other") {
        return;
    }
    let server = Server::start();
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    devices(homes[0].path(), "a");
    python_devices(homes[1].path(), "b");
    // Python uses the system's devices.
    pactl(&["set-default-sink", "bout"]);
    pactl(&["set-default-source", "bmic.monitor"]);
    let mut a = Client::start(Program::Rust, "avoice1", homes[0].path(), &server);
    let mut b = Client::start(Program::Python, "bvoice2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    for python_calls in [false, true] {
        if python_calls {
            call(&mut b, &mut a);
        } else {
            call(&mut a, &mut b);
        }
        let (_one, _two) = (Speech::into("amic", 230.0), Speech::into("bmic", 330.0));
        std::thread::sleep(Duration::from_millis(1500));
        let (at_b, at_a) = (heard("bout", &[230.0, 330.0]), heard("aout", &[230.0, 330.0]));
        println!("python calls: {python_calls}; at python: {at_b:?}, at rust: {at_a:?}");
        a.skip();
        a.send("/voice stats");
        a.wait("bvoice2: opus");
        println!("rust: {}", a.rest_of_line());
        b.skip();
        b.send("/voice stats");
        b.wait("avoice1: opus");
        println!("python: {}", b.rest_of_line());
        assert!(at_b[0] > 0.4 && at_a[1] > 0.4);
        a.send("/hangup");
        b.wait("voice call with avoice1 ended");
        assert_eq!(microphones_in_use(), 0);
    }
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn a_group_call_connects_everyone_with_everyone() {
    if !in_lab("a_group_call_connects_everyone_with_everyone") {
        return;
    }
    let server = Server::start();
    let homes = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let names = ["avoice1", "bvoice2", "cvoice3"];
    let mut people: Vec<Client> = Vec::new();
    for (n, name) in names.into_iter().enumerate() {
        devices(homes[n].path(), &name[..1]);
        // Auto volume and noise removal change the loudness of made-up tones by themselves. This is about who hears whom.
        let plain = r#"{"voice_mode": "open", "notifications": false, "voice_echo": false, "voice_noise": 0, "voice_gain": false}"#;
        std::fs::write(homes[n].path().join("data/wire/settings.json"), plain).unwrap();
        people.push(Client::start(Program::Rust, name, homes[n].path(), &server));
        people[n].sign_up();
    }
    let [a, b, c] = &mut people[..] else { panic!() };
    for other in [&mut *b, &mut *c] {
        a.send(&format!("/friend add {}", other.name));
        other.wait("friend request from avoice1");
        other.send("/friend accept avoice1");
        a.wait(&format!("friends with {}", other.name));
    }
    a.send("/group create crew bvoice2 cvoice3");
    for other in [&mut *b, &mut *c] {
        other.wait("invited you to group crew");
        other.send("/group accept crew");
    }
    // Lists of members can be out of date for a moment, see two_who_join_at_the_same_moment_are_both_known.
    std::thread::sleep(Duration::from_millis(2500));
    // Nobody has a room open: the links are made for the call. b and c are not even friends.
    a.send("/group open crew");
    a.wait("group open: crew");
    a.send("/call");
    for other in [&mut *b, &mut *c] {
        other.wait("avoice1 wants a voice call");
        other.send("/acceptcall avoice1");
        other.wait("voice call connected with avoice1");
    }
    b.wait("voice call connected with cvoice3");
    c.wait("voice call connected with bvoice2");
    let pitches = [230.0, 330.0, 410.0];
    let _speech = [Speech::into("amic", 230.0), Speech::into("bmic", 330.0), Speech::into("cmic", 410.0)];
    std::thread::sleep(Duration::from_millis(1500));
    for (n, speaker) in ["aout", "bout", "cout"].into_iter().enumerate() {
        let shares = heard(speaker, &pitches);
        println!("{speaker}: {shares:?}");
        for (other, share) in shares.iter().enumerate() {
            assert!(if other == n { *share < 0.03 } else { *share > 0.1 }, "{speaker}: {shares:?}");
        }
    }
    a.send("/hangup");
    b.wait("voice call with avoice1 ended");
    c.wait("voice call with avoice1 ended");
    std::thread::sleep(Duration::from_millis(500));
    let left = heard("bout", &pitches);
    assert!(left[0] < 0.03 && left[2] > 0.4, "the others go on: {left:?}");
    assert_eq!(microphones_in_use(), 2);
}

/// Something plays on the sharer's computer; the viewer has to hear it. Made-up pictures, no windows.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn a_share_brings_its_sound() {
    if !in_lab("a_share_brings_its_sound") {
        return;
    }
    let server = Server::start();
    let homes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    devices(homes[0].path(), "a");
    devices(homes[1].path(), "b");
    let mut a = Client::start(Program::Rust, "avoice1", homes[0].path(), &server);
    let mut b = Client::start(Program::Rust, "bvoice2", homes[1].path(), &server);
    a.sign_up();
    b.sign_up();
    open_room(&mut a, &mut b);
    let _music = Speech::into("far", 440.0);
    let share = |a: &mut Client, b: &mut Client, options: &str| {
        a.send(&format!("/share {options}"));
        b.wait("Type /share accept ");
        let code = b.next_word();
        b.send(&format!("/share accept {code}"));
        a.wait("sees your screen");
        std::thread::sleep(Duration::from_secs(3));
    };
    share(&mut a, &mut b, "--audio");
    let at_b = heard("bout", &[440.0, 230.0]);
    println!("at the viewer: {at_b:?}");
    assert!(at_b[0] > 0.4 && at_b[1] < 0.05);
    a.send("/share pause");
    a.wait("paused");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(heard("bout", &[440.0]), [0.0], "paused");
    a.send("/share stop");
    b.wait("screen share");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(microphones_in_use(), 0, "nothing is recorded any more");
    a.skip();
    b.skip();
    share(&mut a, &mut b, "--no-audio");
    assert_eq!(heard("bout", &[440.0]), [0.0], "not asked for");
}

/// Python's share engine without its window, which needs a display.
#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn python_plays_the_sound_of_our_share() {
    if !in_lab("python_plays_the_sound_of_our_share") {
        return;
    }
    devices(tempfile::tempdir().unwrap().path(), "b");
    let folder = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _music = Speech::into("far", 440.0);
    let servers = wire_p2p::network::IceServers::default();
    let (pending, offer) = runtime.block_on(wire_media::transport::offer(&servers, 1_000_000, true)).unwrap();
    // We record the speaker "far"; Python plays on the default one, which is another one from here on.
    let (packets, mut recorded) = tokio::sync::mpsc::channel(16);
    let listening = wire_voice::system::listen(move |packet| drop(packets.try_send(packet))).unwrap();
    pactl(&["set-default-sink", "bout"]);
    std::fs::write(folder.path().join("offer"), offer).unwrap();
    let mut python = Command::new(python())
        .arg(checkout("rust/scripts/share_peer.py"))
        .args(["receive", folder.path().to_str().unwrap()])
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while !folder.path().join("answer").exists() {
        assert!(start.elapsed() < Duration::from_secs(40), "no answer");
        std::thread::sleep(Duration::from_millis(50));
    }
    let answer = std::fs::read_to_string(folder.path().join("answer")).unwrap();
    let at_python = runtime.block_on(async {
        let link = pending.accept(&answer).unwrap();
        let sound = link.sound.clone();
        tokio::spawn(async move {
            while let Some(packet) = recorded.recv().await {
                let _ = sound.send(packet).await;
            }
        });
        tokio::time::sleep(Duration::from_secs(4)).await;
        let heard = tokio::task::spawn_blocking(|| heard("bout", &[440.0, 230.0])).await.unwrap();
        drop(link);
        heard
    });
    drop(listening);
    let _ = python.kill();
    let _ = python.wait();
    println!("at Python: {at_python:?}");
    // Python's player leaves out blocks here: with Python sending as well it is 0.05 to 0.96 in 20 runs, the same as from us.
    // So this only asks whether it is our tone that is heard. How evenly we send is seen in a_share_brings_its_sound.
    assert!(at_python[0] > 0.03 && at_python[0] > at_python[1] * 20.0);
}

#[test]
#[ignore = "needs WIRE_TEST_PYTHON and PipeWire"]
fn the_sound_of_a_python_share_arrives() {
    if !in_lab("the_sound_of_a_python_share_arrives") {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let mut python = Command::new(python())
        .arg(checkout("rust/scripts/share_peer.py"))
        .args(["send-with-sound", folder.path().to_str().unwrap(), "12"])
        .spawn()
        .unwrap();
    let _music = Speech::into("far", 440.0);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let packets = runtime.block_on(async {
        let offer = loop {
            match std::fs::read_to_string(folder.path().join("offer")) {
                Ok(offer) => break offer,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        let servers = wire_p2p::network::IceServers::default();
        let (mut link, answer) = wire_media::transport::answer(&offer, &servers).await.unwrap();
        std::fs::write(folder.path().join("part"), answer).unwrap();
        std::fs::rename(folder.path().join("part"), folder.path().join("answer")).unwrap();
        let mut playing =
            tokio::task::spawn_blocking(|| wire_voice::system::Playing::open(Some("room")).unwrap()).await.unwrap();
        let mut packets = 0;
        let end = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            tokio::select! {
                Some(packet) = link.sound.recv() => {
                    playing.add(&packet);
                    packets += 1;
                }
                Some(_) = link.pictures.recv() => {}
                () = tokio::time::sleep_until(end) => break,
            }
            if packets == 100 {
                let at_us = tokio::task::spawn_blocking(|| heard("room", &[440.0]));
                while !at_us.is_finished() {
                    tokio::select! {
                        Some(packet) = link.sound.recv() => playing.add(&packet),
                        Some(_) = link.pictures.recv() => {}
                        () = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                }
                let at_us = at_us.await.unwrap();
                println!("from Python: {at_us:?}");
                assert!(at_us[0] > 0.4);
                return packets;
            }
        }
        packets
    });
    let _ = python.kill();
    let _ = python.wait();
    assert!(packets >= 100, "{packets}");
}
