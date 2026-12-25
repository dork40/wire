//! With a real sound server that has only virtual devices (audio_lab.sh). Nothing can be heard or recorded.
#![cfg(target_os = "linux")]
use std::process::Command;
use std::sync::mpsc::channel;
use std::time::Duration;

use wire_voice::device::{self, Choice};
use wire_voice::engine::{self, Effects, Engine};
use wire_voice::packet;

const PLAIN: Effects = Effects { echo: false, noise: 0, gain: false };

/// Runs this same test again inside the lab. True when we are already there.
fn in_lab(test: &str) -> bool {
    if std::env::var_os("WIRE_AUDIO_LAB").is_some() {
        assert_eq!(std::fs::read_dir("/dev/snd").unwrap().count(), 0, "real sound cards are out of reach");
        return true;
    }
    let status = Command::new("sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/audio_lab.sh"))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .status()
        .unwrap();
    assert!(status.success());
    false
}

fn pactl(words: &[&str]) -> String {
    let output = Command::new("pactl").args(words).output().unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn choice(microphone: &str, speaker: &str) -> Choice {
    Choice { microphone: Some(microphone.into()), speaker: Some(speaker.into()) }
}

/// A partner who always says the same tone.
fn tone(engine: &Engine, count: u32) {
    let (mut opus, name) = (opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip).unwrap(), "bob");
    for time in 0..count {
        let sound: wire_voice::Sound = std::array::from_fn(|n| {
            let t = (time as usize * wire_voice::FRAME + n) as f32 / 48_000.0;
            (8000.0 * (t * 440.0 * std::f32::consts::TAU).sin()) as i16
        });
        let data = opus.encode_vec(&sound, 1500).unwrap();
        engine.received(name, &packet::Packet { number: time as u16, time, flags: 1, opus: data }.write());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "needs PipeWire with WirePlumber, pactl and unshare"]
fn sound_goes_out_and_comes_back_in_and_the_devices_are_released() {
    if !in_lab("sound_goes_out_and_comes_back_in_and_the_devices_are_released") {
        return;
    }
    let list = device::list().unwrap();
    assert!(list.speakers.iter().any(|info| info.name == "far" && info.default), "{list:?}");
    assert!(list.microphones.iter().any(|info| info.name == "room.monitor"), "{list:?}");

    // Bob's tone is played to "far", whose monitor is the microphone: so it has to be sent back to him.
    let (sent, received) = channel();
    let send = move |_: &str, data: &[u8]| {
        let _ = sent.send(data.len());
    };
    let (engine, microphone, speaker) = engine::start(PLAIN, send).unwrap();
    engine.add("bob", true, 1.0).unwrap();
    // A steady tone is no speech. Hold the key to send it all the same.
    engine.push_to_talk(true);
    engine.talk(true);
    let running = device::open(choice("far.monitor", "far"), microphone, speaker, |_| {}).unwrap();
    tone(&engine, 100);
    let back = received.try_iter().filter(|size| *size > 20).count();
    println!("{back} of 100 frames came back, {:?}", engine.reports()[0].counts);
    assert!(back > 70, "{back}");

    // Other devices while it runs: nobody plays into this microphone.
    running.choose(choice("room.monitor", "far"));
    std::thread::sleep(Duration::from_millis(800));
    received.try_iter().count();
    tone(&engine, 50);
    assert!(received.try_iter().filter(|size| *size > 40).count() < 5);
    assert_eq!(pactl(&["list", "short", "source-outputs"]).lines().count(), 1);
    drop(running);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(pactl(&["list", "short", "source-outputs"]).trim(), "", "the microphone is released");
    assert_eq!(pactl(&["list", "short", "sink-inputs"]).trim(), "");
}

#[test]
#[ignore = "needs PipeWire with WirePlumber, pactl and unshare"]
fn a_call_survives_the_loss_of_its_devices() {
    if !in_lab("a_call_survives_the_loss_of_its_devices") {
        return;
    }
    let module = pactl(&["load-module", "module-null-sink", "sink_name=headset"]);
    let (said, notices) = channel();
    let (sent, received) = channel();
    let send = move |_: &str, data: &[u8]| {
        let _ = sent.send(data.len());
    };
    let (engine, microphone, speaker) = engine::start(PLAIN, send).unwrap();
    engine.add("bob", true, 1.0).unwrap();
    // A steady tone is no speech. Hold the key to send it all the same.
    engine.push_to_talk(true);
    engine.talk(true);
    let notify = move |text: &str| {
        let _ = said.send(text.to_owned());
    };
    let running = device::open(choice("headset.monitor", "headset"), microphone, speaker, notify).unwrap();
    tone(&engine, 50);
    assert!(received.try_iter().filter(|size| *size > 20).count() > 20);
    // The headset is unplugged.
    pactl(&["unload-module", module.trim()]);
    tone(&engine, 250);
    println!("notices: {:?}", notices.try_iter().collect::<Vec<_>>());
    let before = engine.reports()[0].counts;
    tone(&engine, 50);
    println!("before {before:?}, after {:?}", engine.reports()[0].counts);
    assert_eq!(pactl(&["list", "short", "sink-inputs"]).lines().count(), 1, "it plays on another device");
    assert_eq!(pactl(&["list", "short", "source-outputs"]).lines().count(), 1);
    drop(running);
}

/// Programs like EasyEffects take every recording to themselves, and their noise gate swallows quiet voices. Who picks a
/// microphone here gets that one. Who does not follows the desktop, as before.
#[test]
#[ignore = "needs PipeWire with WirePlumber, pactl and unshare"]
fn a_picked_microphone_is_not_taken_away_by_other_programs() {
    if !in_lab("a_picked_microphone_is_not_taken_away_by_other_programs") {
        return;
    }
    let source_of = |name: &str| {
        let list = pactl(&["list", "short", "sources"]);
        list.lines().find(|line| line.contains(name)).unwrap().split_whitespace().next().unwrap().to_owned()
    };
    for (picked, stays) in [(Some("far.monitor"), true), (None, false)] {
        let (engine, microphone, speaker) = engine::start(PLAIN, |_: &str, _: &[u8]| ()).unwrap();
        engine.add("bob", true, 1.0).unwrap();
        let choice = Choice { microphone: picked.map(str::to_owned), speaker: None };
        let running = device::open(choice, microphone, speaker, |_| {}).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let stream = || {
            let line = pactl(&["list", "short", "source-outputs"]);
            let mut words = line.split_whitespace().map(str::to_owned);
            (words.next().unwrap(), words.next().unwrap())
        };
        let (number, before) = stream();
        let other = source_of(if picked.is_some() { "room.monitor" } else { "far.monitor" });
        assert_ne!(before, other);
        pactl(&["move-source-output", &number, &other]);
        std::thread::sleep(Duration::from_millis(700));
        let after = stream().1;
        assert_eq!(after == before, stays, "picked {picked:?}: {before} -> {after}, asked for {other}");
        drop(running);
    }
}
