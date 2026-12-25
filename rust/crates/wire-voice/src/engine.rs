//! One microphone and one loudspeaker, shared by everyone in the call.
//!
//! `Speaker` runs on the sound card's clock and must never wait long. `Microphone` does the expensive part: echo, noise,
//! Opus and sending.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, NoiseSuppression, NoiseSuppressionLevel,
    TransparentModeType,
};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::jitter::{Counts, Jitter, Play};
use crate::packet::{self, END, Packet, Received, SPEECH};
use crate::speech::{Detector, level_db};
use crate::{FRAME, RATE, SILENCE, Sound, mixer};

const MOST_BITRATE: i32 = 64_000;
/// Opus sends one packet per 400 ms to describe silence. Python counts the same way.
const NOISE_EVERY: u32 = 20;
/// 200 ms of what was played, for the echo canceller.
const PLAYED: usize = 10;
/// Between what a normal microphone needs (about 0) and a quiet one (15 and more). It goes on from there by itself.
const FIRST_GAIN_DB: f32 = 8.0;
/// Without it Opus adds no copies for repairs.
const LEAST_LOSS: i32 = 5;

pub type Result<T> = std::result::Result<T, String>;

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Effects {
    pub echo: bool,
    /// 0 off, 1 light, 2 normal, 3 strong.
    pub noise: u8,
    /// Keeps the volume even.
    pub gain: bool,
}

impl Default for Effects {
    fn default() -> Effects {
        Effects { echo: true, noise: 2, gain: true }
    }
}

impl Effects {
    fn build(self) -> AudioProcessing {
        let level = match self.noise {
            1 => NoiseSuppressionLevel::Low,
            2 => NoiseSuppressionLevel::Moderate,
            _ => NoiseSuppressionLevel::High,
        };
        let volume = AdaptiveDigital { initial_gain_db: FIRST_GAIN_DB, ..Default::default() };
        let config = Config {
            high_pass_filter: Some(HighPassFilter::default()),
            // Notices headphones. The default does not, and then takes our words for echo while the others talk.
            echo_canceller: self
                .echo
                .then(|| EchoCanceller { transparent_mode: TransparentModeType::Hmm, ..Default::default() }),
            noise_suppression: (self.noise > 0).then(|| NoiseSuppression { level, ..Default::default() }),
            gain_controller2: self
                .gain
                .then(|| GainController2 { adaptive_digital: Some(volume), ..Default::default() }),
            ..Default::default()
        };
        let mono = || StreamConfig::new(RATE as u32, 1);
        AudioProcessing::builder().config(config).capture_config(mono()).render_config(mono()).build()
    }
}

/// One of the others.
struct Voice {
    jitter: Jitter,
    decoder: Decoder,
    /// What an old client without Opus sent, by its place in the jitter buffer.
    legacy: bool,
    legacy_count: u32,
    last: Sound,
    volume: f32,
    opus: bool,
    round_trip: Option<f64>,
    /// How our voice arrives there.
    their_loss: f64,
    their_jitter: f64,
    heard: Option<Instant>,
    level: f32,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub name: String,
    pub opus: bool,
    pub counts: Counts,
    pub loss: f64,
    pub jitter_ms: f64,
    pub buffer_ms: f64,
    pub round_trip_ms: Option<f64>,
    pub volume: f32,
    pub speaking: bool,
}

struct Shared {
    voices: Mutex<BTreeMap<String, Voice>>,
    effects: Mutex<(Effects, bool)>,
    muted: AtomicBool,
    deafened: AtomicBool,
    push_to_talk: AtomicBool,
    talking: AtomicBool,
    speaking: AtomicBool,
    start: Instant,
}

/// The part everyone else talks to. Cheap to clone.
#[derive(Clone)]
pub struct Engine(Arc<Shared>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `send` gets the name of the partner and the plaintext of an `audio` frame.
pub fn start<F: FnMut(&str, &[u8])>(effects: Effects, send: F) -> Result<(Engine, Microphone<F>, Speaker)> {
    let shared = Arc::new(Shared {
        voices: Mutex::default(),
        effects: Mutex::new((effects, false)),
        muted: AtomicBool::new(false),
        deafened: AtomicBool::new(false),
        push_to_talk: AtomicBool::new(false),
        talking: AtomicBool::new(false),
        speaking: AtomicBool::new(false),
        start: Instant::now(),
    });
    let mut encoder = Encoder::new(RATE as u32, Channels::Mono, Application::Voip).map_err(text)?;
    // Next to a game: about 0.1 ms per frame.
    encoder.set_complexity(5).map_err(text)?;
    encoder.set_signal(Signal::Voice).map_err(text)?;
    encoder.set_inband_fec(true).map_err(text)?;
    encoder.set_dtx(true).map_err(text)?;
    let (played, from_speaker) = sync_channel(PLAYED);
    let microphone = Microphone {
        shared: shared.clone(),
        send,
        encoder,
        quality: (0, 0),
        processing: effects.build(),
        from_speaker,
        detector: Detector::default(),
        number: 0,
        time: 0,
        sending: false,
        quiet: 0,
    };
    Ok((Engine(shared.clone()), microphone, Speaker { shared, played }))
}

impl Engine {
    fn now(&self) -> f64 {
        self.0.start.elapsed().as_secs_f64() * 1000.0
    }

    /// `opus` is false for clients that only know raw sound.
    pub fn add(&self, name: &str, opus: bool, volume: f32) -> Result<()> {
        let voice = Voice {
            jitter: Jitter::default(),
            decoder: Decoder::new(RATE as u32, Channels::Mono).map_err(text)?,
            legacy: false,
            legacy_count: 0,
            last: SILENCE,
            volume: volume.clamp(0.0, 2.0),
            opus,
            round_trip: None,
            their_loss: 0.0,
            their_jitter: 0.0,
            heard: None,
            level: -90.0,
        };
        lock(&self.0.voices).insert(name.to_owned(), voice);
        Ok(())
    }

    pub fn remove(&self, name: &str) {
        lock(&self.0.voices).remove(name);
    }

    pub fn received(&self, name: &str, data: &[u8]) {
        let now = self.now();
        let mut voices = lock(&self.0.voices);
        let (Some(voice), Some(received)) = (voices.get_mut(name), packet::read(data)) else { return };
        match received {
            Received::Opus(packet) => {
                voice.legacy = false;
                if packet.flags & SPEECH != 0 {
                    voice.heard = Some(Instant::now());
                }
                voice.jitter.push(packet, now);
            }
            Received::Legacy(sound) => {
                voice.legacy = true;
                voice.heard = Some(Instant::now());
                let time = voice.legacy_count;
                voice.legacy_count += 1;
                let opus = packet::legacy(&sound);
                voice.jitter.push(Packet { number: time as u16, time, flags: SPEECH, opus }, now);
            }
        }
    }

    pub fn round_trip(&self, name: &str, ms: f64) {
        if let Some(voice) = lock(&self.0.voices).get_mut(name) {
            voice.round_trip = Some(ms.max(0.0));
        }
    }

    /// They say how our voice arrives.
    pub fn their_report(&self, name: &str, loss: f64, jitter: f64) {
        if let Some(voice) = lock(&self.0.voices).get_mut(name) {
            (voice.their_loss, voice.their_jitter) = (loss.clamp(0.0, 100.0), jitter.clamp(0.0, 1000.0));
        }
    }

    pub fn set_volume(&self, name: &str, volume: f32) {
        if let Some(voice) = lock(&self.0.voices).get_mut(name) {
            voice.volume = volume.clamp(0.0, 2.0);
        }
    }

    pub fn set_effects(&self, effects: Effects) {
        *lock(&self.0.effects) = (effects, true);
    }

    pub fn mute(&self, on: bool) {
        self.0.muted.store(on, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.0.muted.load(Ordering::Relaxed) || self.deafened()
    }

    /// Nobody is heard, and nobody hears you.
    pub fn deafen(&self, on: bool) {
        self.0.deafened.store(on, Ordering::Relaxed);
    }

    pub fn deafened(&self) -> bool {
        self.0.deafened.load(Ordering::Relaxed)
    }

    /// Only send while `talk` is on.
    /// Push-to-talk is on.
    pub fn waits_for_key(&self) -> bool {
        self.0.push_to_talk.load(Ordering::Relaxed)
    }

    pub fn push_to_talk(&self, on: bool) {
        self.0.push_to_talk.store(on, Ordering::Relaxed);
    }

    pub fn talk(&self, on: bool) {
        self.0.talking.store(on, Ordering::Relaxed);
    }

    /// Our own voice is being sent.
    pub fn speaking(&self) -> bool {
        self.0.speaking.load(Ordering::Relaxed)
    }

    pub fn reports(&self) -> Vec<Report> {
        let voices = lock(&self.0.voices);
        let report = |(name, voice): (&String, &Voice)| Report {
            name: name.clone(),
            opus: voice.opus,
            counts: voice.jitter.counts(),
            loss: voice.jitter.loss_percent(),
            jitter_ms: voice.jitter.jitter_ms(),
            buffer_ms: voice.jitter.target() as f64 * crate::FRAME_MS,
            round_trip_ms: voice.round_trip,
            volume: voice.volume,
            speaking: voice.level > -50.0 && voice.heard.is_some_and(|at| at.elapsed().as_millis() < 300),
        };
        voices.iter().map(report).collect()
    }
}

pub struct Speaker {
    shared: Arc<Shared>,
    played: SyncSender<Box<Sound>>,
}

impl Speaker {
    /// The next 20 ms for the loudspeaker.
    pub fn play(&mut self) -> Sound {
        let mut voices = lock(&self.shared.voices);
        let sounds: Vec<(Sound, f32)> = voices.values_mut().map(|voice| (voice.play(), voice.volume)).collect();
        drop(voices);
        let deaf = self.shared.deafened.load(Ordering::Relaxed);
        let sound = if deaf { SILENCE } else { mixer::mix(sounds.iter().map(|(sound, volume)| (sound, *volume))) };
        // Full when the microphone stands still. Then there is no echo either.
        let _ = self.played.try_send(Box::new(sound));
        sound
    }
}

impl Voice {
    fn play(&mut self) -> Sound {
        let play = self.jitter.pop();
        let sound = match (play, self.legacy) {
            (Play::Silence, _) => SILENCE,
            (Play::Opus(data), true) => match packet::read(&data) {
                Some(Received::Legacy(sound)) => *sound,
                _ => SILENCE,
            },
            // The last sound once more, ever more quietly.
            (_, true) => self.last.map(|sample| sample / 2),
            (Play::Opus(data), false) => self.decode(&data, false),
            (Play::Repair(following), false) => self.decode(&following, true),
            (Play::Conceal, false) => self.decode(&[], false),
        };
        self.level = level_db(&sound);
        self.last = sound;
        sound
    }

    fn decode(&mut self, data: &[u8], repair: bool) -> Sound {
        let mut sound = SILENCE;
        match self.decoder.decode(data, &mut sound, repair) {
            Ok(FRAME) => sound,
            // A damaged packet, or one with another length than every Wire client sends.
            _ => SILENCE,
        }
    }
}

pub struct Microphone<F> {
    shared: Arc<Shared>,
    send: F,
    encoder: Encoder,
    /// Bitrate and expected loss the encoder is set to.
    quality: (i32, i32),
    processing: AudioProcessing,
    from_speaker: Receiver<Box<Sound>>,
    detector: Detector,
    number: u16,
    time: u32,
    sending: bool,
    quiet: u32,
}

/// The less the path carries evenly, the less is sent. The same steps as in the Python client.
fn bitrate(loss: f64, jitter: f64, round_trip: f64) -> i32 {
    match () {
        () if loss >= 8.0 || round_trip > 400.0 => 32_000,
        () if loss >= 2.0 || jitter > 30.0 => 40_000,
        () if loss >= 0.5 || jitter > 10.0 => 48_000,
        () => MOST_BITRATE,
    }
}

impl<F: FnMut(&str, &[u8])> Microphone<F> {
    /// The next 20 ms from the microphone.
    pub fn hear(&mut self, sound: &Sound) -> Result<()> {
        self.time = self.time.wrapping_add(1);
        let clean = self.clean(sound)?;
        let speech = self.detector.speech(&clean);
        let flag = |flag: &AtomicBool| flag.load(Ordering::Relaxed);
        let push_to_talk = flag(&self.shared.push_to_talk);
        let silent = flag(&self.shared.muted) || flag(&self.shared.deafened);
        // Whoever holds the key wants to be heard, however quiet.
        let send = !silent && if push_to_talk { flag(&self.shared.talking) } else { speech };
        self.shared.speaking.store(send && speech, Ordering::Relaxed);
        if !send {
            if std::mem::take(&mut self.sending) {
                self.packet(END, Vec::new(), None);
            }
            return Ok(());
        }
        self.sending = true;
        self.adapt()?;
        let opus = self.encoder.encode_vec(&clean, 1500).map_err(text)?;
        self.quiet = if opus.len() <= 2 { self.quiet + 1 } else { 0 };
        let raw = Some(&clean);
        if self.quiet % NOISE_EVERY > 1 {
            self.legacy(raw);
        } else {
            self.packet(if speech { SPEECH } else { 0 }, opus, raw);
        }
        Ok(())
    }

    fn packet(&mut self, flags: u8, opus: Vec<u8>, raw: Option<&Sound>) {
        self.number = self.number.wrapping_add(1);
        let data = Packet { number: self.number, time: self.time, flags, opus }.write();
        for name in self.partners(true) {
            (self.send)(&name, &data);
        }
        self.legacy(raw);
    }

    fn legacy(&mut self, raw: Option<&Sound>) {
        let Some(raw) = raw else { return };
        for name in self.partners(false) {
            (self.send)(&name, &packet::legacy(raw));
        }
    }

    fn partners(&self, opus: bool) -> Vec<String> {
        let voices = lock(&self.shared.voices);
        voices.iter().filter(|(_, voice)| voice.opus == opus).map(|(name, _)| name.clone()).collect()
    }

    /// For the worst path of all: everyone gets the same packets.
    fn adapt(&mut self) -> Result<()> {
        let worst = |value: fn(&Voice) -> f64| lock(&self.shared.voices).values().map(value).fold(0.0, f64::max);
        let loss = worst(|voice| voice.their_loss);
        let round_trip = worst(|voice| voice.round_trip.unwrap_or(0.0));
        let wanted = (
            bitrate(loss, worst(|voice| voice.their_jitter), round_trip),
            (loss.ceil() as i32 + 2).clamp(LEAST_LOSS, 30),
        );
        if wanted != self.quality {
            self.encoder.set_bitrate(Bitrate::Bits(wanted.0)).map_err(text)?;
            self.encoder.set_packet_loss_perc(wanted.1).map_err(text)?;
            self.quality = wanted;
        }
        Ok(())
    }

    /// Takes echo and noise out.
    fn clean(&mut self, sound: &Sound) -> Result<Sound> {
        let mut effects = lock(&self.shared.effects);
        if std::mem::take(&mut effects.1) {
            self.processing = effects.0.build();
        }
        drop(effects);
        let halves = |sound: &Sound| {
            let float = |half: &[i16]| half.iter().map(|sample| f32::from(*sample) / 32_768.0).collect::<Vec<f32>>();
            [float(&sound[..FRAME / 2]), float(&sound[FRAME / 2..])]
        };
        let mut unused = vec![0.0; FRAME / 2];
        while let Ok(played) = self.from_speaker.try_recv() {
            for half in halves(&played) {
                self.processing.process_render_f32(&[&half], &mut [&mut unused]).map_err(|e| format!("{e:?}"))?;
            }
        }
        let mut clean = SILENCE;
        for (half, out) in halves(sound).iter().zip(clean.chunks_mut(FRAME / 2)) {
            self.processing.process_capture_f32(&[half], &mut [&mut unused]).map_err(|e| format!("{e:?}"))?;
            for (out, sample) in out.iter_mut().zip(&unused) {
                *out = (sample * 32_768.0) as i16;
            }
        }
        Ok(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: Effects = Effects { echo: false, noise: 0, gain: false };
    type SendTo = Box<dyn FnMut(&str, &[u8])>;
    type Sent = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    struct Side {
        engine: Engine,
        microphone: Microphone<SendTo>,
        speaker: Speaker,
        sent: Sent,
    }

    fn side(effects: Effects, partners: &[(&str, bool)]) -> Side {
        let sent = Sent::default();
        let store = sent.clone();
        let send: SendTo = Box::new(move |name, data| lock(&store).push((name.into(), data.into())));
        let (engine, microphone, speaker) = start(effects, send).unwrap();
        for (name, opus) in partners {
            engine.add(name, *opus, 1.0).unwrap();
        }
        Side { engine, microphone, speaker, sent }
    }

    impl Side {
        fn say(&mut self, sound: &Sound) -> Vec<(String, Vec<u8>)> {
            self.microphone.hear(sound).unwrap();
            std::mem::take(&mut *lock(&self.sent))
        }
    }

    /// Something like a voice: a tone with overtones in syllables of 200 ms with pauses.
    fn voice(frame: usize, pitch: f32) -> Sound {
        let loud = if frame / 10 % 3 == 2 { 0.0 } else { 6000.0 };
        std::array::from_fn(|n| {
            let t = (frame * FRAME + n) as f32 / RATE as f32 * std::f32::consts::TAU * pitch;
            (loud * (t.sin() + 0.5 * (2.0 * t).sin() + 0.3 * (3.0 * t).sin())) as i16
        })
    }

    fn tone(pitch: f32, loud: f32) -> Sound {
        std::array::from_fn(|n| (loud * (n as f32 / RATE as f32 * std::f32::consts::TAU * pitch).sin()) as i16)
    }

    /// How much of this pitch is in the sound, compared with everything in it. 0 to 1.
    fn share_of(sound: &[i16], pitch: f32) -> f32 {
        let (mut re, mut im, mut all) = (0.0_f32, 0.0_f32, 0.0_f32);
        for (n, sample) in sound.iter().enumerate() {
            let (sample, t) = (f32::from(*sample), n as f32 / RATE as f32 * std::f32::consts::TAU * pitch);
            (re, im, all) = (re + sample * t.cos(), im + sample * t.sin(), all + sample * sample);
        }
        if all == 0.0 { 0.0 } else { 2.0 * (re * re + im * im) / (all * sound.len() as f32) }
    }

    fn energy(sound: &[i16]) -> f64 {
        sound.iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>() / sound.len() as f64
    }

    #[test]
    fn a_voice_arrives_and_silence_costs_nothing() {
        let (mut a, mut b) = (side(PLAIN, &[("bob", true)]), side(PLAIN, &[("alice", true)]));
        let (mut heard, mut bytes) = (Vec::new(), 0);
        for frame in 0..150 {
            for (to, data) in a.say(&voice(frame, 220.0)) {
                assert_eq!(to, "bob");
                bytes += data.len();
                b.engine.received("alice", &data);
            }
            heard.extend(b.speaker.play());
        }
        assert!(share_of(&heard[FRAME * 5..], 220.0) > 0.5, "{}", share_of(&heard[FRAME * 5..], 220.0));
        assert!((8_000..30_000).contains(&bytes), "{bytes} bytes in 3 s");
        (0..50).for_each(|_| drop(a.say(&SILENCE)));
        assert_eq!((0..100).map(|_| a.say(&SILENCE).len()).sum::<usize>(), 0);
    }

    #[test]
    fn three_people_hear_each_other_with_their_own_volume() {
        let mut me = side(PLAIN, &[("bob", true), ("carol", true)]);
        let (mut bob, mut carol) = (side(PLAIN, &[("me", true)]), side(PLAIN, &[("me", true)]));
        me.engine.set_volume("carol", 0.0);
        let mut heard = Vec::new();
        for frame in 0..100 {
            for (_, data) in bob.say(&voice(frame, 200.0)) {
                me.engine.received("bob", &data);
            }
            for (_, data) in carol.say(&voice(frame, 310.0)) {
                me.engine.received("carol", &data);
            }
            heard.extend(me.speaker.play());
        }
        let shares = (share_of(&heard, 200.0), share_of(&heard, 310.0));
        assert!(shares.0 > 0.5 && shares.1 < 0.01, "{shares:?}");
        let to: Vec<String> = me.say(&voice(0, 250.0)).into_iter().map(|(to, _)| to).collect();
        assert_eq!(to, ["bob", "carol"], "one voice to everyone");
    }

    #[test]
    fn old_clients_get_and_send_raw_sound() {
        let mut me = side(PLAIN, &[("old", false)]);
        let sent = me.say(&voice(0, 220.0));
        assert_eq!(sent[0].1.len(), packet::LEGACY);
        let mut heard = Vec::new();
        for frame in 0..50 {
            me.engine.received("old", &packet::legacy(&voice(frame, 220.0)));
            heard.extend(me.speaker.play());
        }
        assert!(share_of(&heard, 220.0) > 0.5);
    }

    #[test]
    fn mute_deafen_and_push_to_talk() {
        let mut me = side(PLAIN, &[("bob", true)]);
        let talks = |me: &mut Side| {
            (0..20).for_each(|frame| drop(me.say(&voice(frame, 220.0))));
            !me.say(&voice(0, 220.0)).is_empty()
        };
        assert!(talks(&mut me));
        me.engine.mute(true);
        let end = me.say(&voice(0, 220.0));
        let Some(Received::Opus(end)) = packet::read(&end[0].1) else { panic!() };
        assert_eq!((end.flags, end.opus.len()), (END, 0), "the others learn that it is a pause");
        assert!(!talks(&mut me));
        me.engine.mute(false);
        me.engine.deafen(true);
        assert!(!talks(&mut me) && me.engine.muted());
        me.engine.deafen(false);
        me.engine.push_to_talk(true);
        assert!(!talks(&mut me));
        me.engine.talk(true);
        assert!(talks(&mut me) && me.engine.speaking());
        me.engine.talk(false);
        assert!(!talks(&mut me) && !me.engine.speaking());
    }

    /// The far voice comes out of the loudspeaker and back into the microphone 40 ms later, at a third of the volume.
    fn echo_left(effects: Effects, voice: impl Fn(usize) -> Sound) -> f64 {
        let (mut far, mut me) = (side(PLAIN, &[("me", true)]), side(effects, &[("far", true)]));
        let (mut air, mut before, mut after) = (vec![SILENCE; 2], 0.0, 0.0);
        for frame in 0..500 {
            for (_, data) in far.say(&voice(frame)) {
                me.engine.received("far", &data);
            }
            air.push(me.speaker.play().map(|sample| sample / 3));
            let echo = air.remove(0);
            let clean = me.microphone.clean(&echo).unwrap();
            if frame > 250 {
                (before, after) = (before + energy(&echo), after + energy(&clean));
            }
        }
        after / before
    }

    #[test]
    fn the_echo_of_the_others_is_taken_out() {
        // Speech has many frequencies at once. A canceller learns the room from that, and hardly from single tones.
        let speech = |frame: usize| {
            let (tone, mut state) = (voice(frame, 180.0 + (frame / 30 * 17 % 90) as f32), frame as u32 * 7919 + 1);
            let loud = if frame / 10 % 3 == 2 { 0 } else { 12 };
            tone.map(|sample| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                sample / 2 + (state >> 16) as i16 / 32 * loud / 4
            })
        };
        let left = echo_left(Effects { echo: true, ..PLAIN }, speech);
        let tones = echo_left(Effects { echo: true, ..PLAIN }, |frame| voice(frame, 180.0));
        println!("echo energy left: {left:.4} of speech, {tones:.4} of a single tone");
        assert!(left < 0.01, "{left} of the energy is left");
        assert!(echo_left(PLAIN, speech) > 0.5, "the test hears an echo without the canceller");
    }

    /// Many frequencies in syllables, unlike a tone, as the canceller expects it from speech. `seed` makes another voice.
    fn babble(frame: usize, seed: u32, loud: f32) -> Sound {
        let mut state = (frame as u32 + 1).wrapping_mul(7919).wrapping_mul(seed);
        let on = !(frame + seed as usize * 5).is_multiple_of(23) && (frame / 9 + seed as usize) % 4 != 3;
        let mut low = 0.0;
        std::array::from_fn(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            low += 0.2 * (((state >> 16) as i16) as f32 / 32_768.0 - low);
            (low * if on { loud * 3.0 } else { 0.0 } + f32::from((state >> 8) as i8) / 32.0) as i16
        })
    }

    /// With headphones nothing comes back. Then nobody may lose words because the other one talks, too.
    #[test]
    fn both_can_talk_at_once_with_headphones() {
        let (mut far, mut me) = (side(PLAIN, &[("me", true)]), side(Effects { echo: true, ..PLAIN }, &[("far", true)]));
        let (mut said, mut kept) = (0.0, 0.0);
        for frame in 0..600 {
            for (_, data) in far.say(&babble(frame, 3, 6000.0)) {
                me.engine.received("far", &data);
            }
            me.speaker.play();
            let mine = if frame > 200 { babble(frame, 5, 3000.0) } else { babble(frame, 5, 0.0) };
            let clean = me.microphone.clean(&mine).unwrap();
            if frame > 220 {
                (said, kept) = (said + energy(&mine), kept + energy(&clean));
            }
        }
        assert!(kept / said > 0.6, "{:.2} of the own voice is left", kept / said);
    }

    /// The first words must not be much louder than the rest, nor much quieter with a quiet microphone.
    #[test]
    fn the_volume_starts_near_where_it_ends() {
        for (loud, most) in [(5000.0, 7.0), (1000.0, 9.0)] {
            let mut me = side(Effects { gain: true, ..PLAIN }, &[]);
            let gain: Vec<f64> = (0..1500)
                .map(|frame| {
                    let mine = babble(frame, 5, loud);
                    let clean = me.microphone.clean(&mine).unwrap();
                    (energy(&mine), energy(&clean))
                })
                .collect::<Vec<_>>()
                .chunks(50)
                .map(|second| {
                    let (before, after) = second.iter().fold((0.0, 0.0), |sum, x| (sum.0 + x.0, sum.1 + x.1));
                    10.0 * (after / before).log10()
                })
                .collect();
            let (first, last) = (gain[0], gain[gain.len() - 1]);
            assert!((first - last).abs() < most, "first {first:.1} dB, later {last:.1} dB at {loud}");
        }
    }

    /// The breath of an "H" swells over 100 ms before the voice, and begins as quietly as the room.
    #[test]
    fn a_soft_beginning_is_not_cut_off() {
        const BREATH: [f32; 5] = [22.0, 40.0, 60.0, 80.0, 130.0];
        let mut me = side(PLAIN, &[("bob", true)]);
        (0..150).for_each(|_| drop(me.say(&tone(700.0, 8.0))));
        let late = BREATH.iter().take_while(|loud| me.say(&tone(1500.0, **loud)).is_empty()).count();
        assert!(late <= 2, "the first {} ms are missing", late * 20);
    }

    #[test]
    fn noise_is_reduced_and_the_voice_stays() {
        let mut state = 1_u32;
        let mut noise = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as i16 / 40
        };
        let mut me = side(Effects { noise: 3, ..PLAIN }, &[]);
        let (mut quiet, mut raw) = (0.0, 0.0);
        for _ in 0..200 {
            let sound: Sound = std::array::from_fn(|_| noise());
            let clean = me.microphone.clean(&sound).unwrap();
            (quiet, raw) = (energy(&clean), energy(&sound));
        }
        assert!(quiet < raw / 8.0, "noise {raw} -> {quiet}");
        let mut spoken = Vec::new();
        for frame in 0..60 {
            let voice = voice(frame, 220.0);
            spoken.extend(me.microphone.clean(&std::array::from_fn(|n| voice[n].saturating_add(noise()))).unwrap());
        }
        assert!(share_of(&spoken, 220.0) > 0.5 && energy(&spoken) > 4e6, "{}", energy(&spoken));
    }

    #[test]
    fn the_bitrate_follows_the_worst_path() {
        let mut me = side(PLAIN, &[("bob", true), ("carol", true)]);
        me.say(&voice(0, 220.0));
        assert_eq!(me.microphone.quality, (64_000, 5));
        me.engine.their_report("carol", 9.4, 3.0);
        me.say(&voice(1, 220.0));
        assert_eq!(me.microphone.quality, (32_000, 12));
    }

    #[test]
    fn random_packets_do_no_harm() {
        let mut me = side(PLAIN, &[("bob", true)]);
        let mut state = 7_u32;
        for number in 0..3000_u32 {
            let opus = (0..number % 90).map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            });
            let packet = Packet { number: number as u16, time: number, flags: 0, opus: opus.collect() };
            me.engine.received("bob", &packet.write());
            me.speaker.play();
        }
    }
}
