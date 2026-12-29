//! Windows' sound interface with virtual devices: from Linux through Wine in audio_lab.sh, where nothing can be heard or
//! recorded. Never with real devices, so only when WIRE_AUDIO_LAB says so.
#![cfg(windows)]
use std::sync::mpsc::channel;
use std::time::Duration;

use wire_voice::device::{self, Choice};
use wire_voice::engine::{self, Effects, Engine};
use wire_voice::system::{Playing, listen};
use wire_voice::{FRAME, RATE, packet};

const PLAIN: Effects = Effects { echo: false, noise: 0, gain: false };

fn in_lab() -> bool {
    let there = std::env::var_os("WIRE_AUDIO_LAB").is_some();
    if !there {
        println!("skipped: only in the lab");
    }
    there
}

fn tone<const N: usize>(time: u32, channels: usize) -> [i16; N] {
    std::array::from_fn(|n| {
        let t = (time as usize * FRAME + n / channels) as f32 / RATE as f32;
        (8000.0 * (t * 440.0 * std::f32::consts::TAU).sin()) as i16
    })
}

/// A partner who always says the same tone.
fn say(engine: &Engine, count: u32) {
    let mut opus = opus::Encoder::new(RATE as u32, opus::Channels::Mono, opus::Application::Voip).unwrap();
    for time in 0..count {
        let data = opus.encode_vec(&tone::<FRAME>(time, 1), 1500).unwrap();
        engine.received("bob", &packet::Packet { number: time as u16, time, flags: 1, opus: data }.write());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Without a device, as on a build server, this has to be a sentence and not a crash.
#[test]
fn devices_are_listed_or_the_answer_is_plain() {
    match device::list() {
        Ok(list) => println!("{list:?}"),
        Err(problem) => assert!(problem.starts_with("the sound devices cannot be listed: "), "{problem}"),
    }
    let (_engine, microphone, speaker) = engine::start(PLAIN, |_: &str, _: &[u8]| {}).unwrap();
    // On a real computer this would switch the microphone on.
    if device::list().is_ok_and(|list| list.microphones.is_empty()) {
        let problem = device::open(Choice::default(), microphone, speaker, |_| {}).err().unwrap();
        assert!(problem.starts_with("the microphone cannot be opened: "), "{problem}");
    }
}

/// The lab's default microphone hears what its default speaker plays.
#[test]
#[ignore = "needs WIRE_AUDIO_LAB"]
fn sound_goes_out_and_comes_back_in() {
    if !in_lab() {
        return;
    }
    let list = device::list().unwrap();
    println!("{list:?}");
    assert_eq!(list.speakers.iter().filter(|info| info.default).count(), 1);
    assert_eq!(list.microphones.iter().filter(|info| info.default).count(), 1);
    let (sent, received) = channel();
    let send = move |_: &str, data: &[u8]| {
        let _ = sent.send(data.len());
    };
    let (engine, microphone, speaker) = engine::start(PLAIN, send).unwrap();
    engine.add("bob", true, 1.0).unwrap();
    engine.push_to_talk(true);
    engine.talk(true);
    let notify = |text: &str| println!("notice: {text}");
    // A device that is gone: the default one takes its place.
    let gone = Choice { microphone: Some("gone".into()), speaker: Some("gone".into()) };
    let running = device::open(gone, microphone, speaker, notify).unwrap();
    say(&engine, 150);
    let back = received.try_iter().filter(|size| *size > 20).count();
    println!("{back} of 150 frames came back, {:?}", engine.reports()[0].counts);
    assert!(back > 100, "{back}");
    // The same devices by name.
    let by_name = |list: &[device::Info]| list.iter().find(|info| info.default).map(|info| info.name.clone());
    running.choose(Choice { microphone: by_name(&list.microphones), speaker: by_name(&list.speakers) });
    std::thread::sleep(Duration::from_millis(800));
    received.try_iter().count();
    say(&engine, 100);
    let back = received.try_iter().filter(|size| *size > 20).count();
    println!("{back} of 100 after choosing by name");
    assert!(back > 60, "{back}");
    drop(running);
    received.try_iter().count();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(received.try_iter().count(), 0, "the microphone is off");
}

#[test]
#[ignore = "needs WIRE_AUDIO_LAB"]
fn the_sound_of_a_share_is_recorded_and_played() {
    if !in_lab() {
        return;
    }
    let (sent, received) = channel();
    let listening = listen(move |packet| drop(sent.send(packet))).unwrap();
    let mut playing = Playing::open(None).unwrap();
    let mut encoder = opus::Encoder::new(RATE as u32, opus::Channels::Stereo, opus::Application::Audio).unwrap();
    for time in 0..100 {
        playing.add(&encoder.encode_vec(&tone::<{ FRAME * 2 }>(time, 2), 1500).unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
    drop((playing, listening));
    let mut decoder = opus::Decoder::new(RATE as u32, opus::Channels::Stereo).unwrap();
    let mut sound = [0_i16; FRAME * 2];
    let loud = received.try_iter().filter(|packet| {
        decoder.decode(packet, &mut sound, false).unwrap();
        sound.iter().any(|sample| sample.abs() > 3000)
    });
    let loud = loud.count();
    println!("{loud} of 100 frames were heard");
    assert!(loud > 60, "{loud}");
}
