//! Wire's own sounds: ringing, and a new message. They go to the default speaker on a stream of their own, so they are no part of
//! what a call sends.
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lewton::inside_ogg::OggStreamReader;

use crate::RATE;
use crate::backend;
use crate::engine::Result;

/// Made by sounds/make_sounds.py.
pub const RING: &[u8] = include_bytes!("../sounds/ring_morse.ogg");
pub const PING: &[u8] = include_bytes!("../sounds/ping_w.ogg");

/// What still waits in the sound card when the last piece has been handed over.
const REST: Duration = Duration::from_millis(150);
const LOOK: Duration = Duration::from_millis(20);
/// Samples for fading out, 10 ms.
const FADE: i32 = RATE as i32 / 100;

/// Left and right by turns, 48 kHz.
fn decode(file: &[u8]) -> Result<Vec<i16>> {
    let text = |error: lewton::VorbisError| error.to_string();
    let mut reader = OggStreamReader::new(Cursor::new(file)).map_err(text)?;
    if (reader.ident_hdr.audio_sample_rate as usize, reader.ident_hdr.audio_channels) != (RATE, 2) {
        return Err("not 48 kHz stereo".into());
    }
    let mut sound = Vec::new();
    while let Some(packet) = reader.read_dec_packet_itl().map_err(text)? {
        sound.extend(packet);
    }
    Ok(sound)
}

/// Fills buffers of the sound card. Afterwards there is silence.
struct Tape {
    sound: Vec<i16>,
    at: usize,
    again: bool,
    /// Pairs left until silence, once it has been told to stop.
    fading: Option<i32>,
}

impl Tape {
    fn over(&self) -> bool {
        self.fading == Some(0) || !self.again && self.at >= self.sound.len()
    }

    fn fill(&mut self, data: &mut [u8]) {
        for pair in data.chunks_mut(4) {
            pair.fill(0);
            if self.over() || self.sound.is_empty() {
                continue;
            }
            self.at = if self.at >= self.sound.len() { 0 } else { self.at };
            let left = self.fading.unwrap_or(FADE);
            for (n, bytes) in pair.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let sample = self.sound.get(self.at + n).copied().unwrap_or(0);
                bytes.copy_from_slice(&((i32::from(sample) * left / FADE) as i16).to_le_bytes());
            }
            self.at += 2;
            self.fading = self.fading.map(|left| left - 1);
        }
    }
}

/// Dropping it ends the sound.
pub struct Playing(Arc<AtomicBool>);

impl Drop for Playing {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Plays it to its end. Returns at once; without a speaker nothing happens.
pub fn once(file: &'static [u8]) {
    begin(file, None);
}

/// Plays it again and again, for as long as `longest` says.
pub fn repeat(file: &'static [u8], longest: Duration) -> Playing {
    Playing(begin(file, Some(longest)))
}

fn begin(file: &'static [u8], again: Option<Duration>) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::spawn(move || {
        if let Err(problem) = run(file, again, &stopped) {
            crate::note(&format!("a sound was not played: {problem}"));
        }
    });
    stop
}

fn run(file: &[u8], again: Option<Duration>, stopped: &AtomicBool) -> Result<()> {
    let sound = decode(file)?;
    let tape = Arc::new(Mutex::new(Tape { sound, at: 0, again: again.is_some(), fading: None }));
    let inside = tape.clone();
    let locked = |tape: &Mutex<Tape>| tape.lock().unwrap_or_else(PoisonError::into_inner).over();
    let playback =
        backend::play(None, 2, move |data| inside.lock().unwrap_or_else(PoisonError::into_inner).fill(data))?;
    let start = Instant::now();
    // A device that no longer asks for sound must not keep this going forever.
    let longest = again.unwrap_or(Duration::from_secs(10));
    while !locked(&tape) && start.elapsed() < longest + Duration::from_secs(1) {
        if stopped.load(Ordering::Relaxed) || start.elapsed() > longest {
            tape.lock().unwrap_or_else(PoisonError::into_inner).fading.get_or_insert(FADE);
        }
        std::thread::sleep(LOOK);
    }
    std::thread::sleep(REST);
    drop(playback);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(tape: &mut Tape, count: usize) -> Vec<i16> {
        let mut data = vec![1; count * 2];
        // Sound cards ask for pieces of any size.
        data.chunks_mut(1236).for_each(|piece| tape.fill(piece));
        data.as_chunks::<2>().0.iter().map(|bytes| i16::from_le_bytes(*bytes)).collect()
    }

    #[test]
    fn both_sounds_can_be_decoded_and_are_not_silent() {
        for (file, seconds) in [(RING, 4.0..6.0), (PING, 1.0..1.4)] {
            let sound = decode(file).unwrap();
            assert!(seconds.contains(&(sound.len() as f64 / 2.0 / RATE as f64)), "{}", sound.len());
            let loudest = sound.iter().map(|sample| sample.unsigned_abs()).max().unwrap();
            assert!((3_000..32_768).contains(&loudest), "{loudest}");
        }
        assert!(decode(b"nonsense").is_err());
    }

    #[test]
    fn a_ping_ends_and_a_ring_goes_on_until_it_is_told_to_stop() {
        let sound: Vec<i16> = (0..3000).map(|n| 1000 + n).collect();
        let mut ping = Tape { sound: sound.clone(), at: 0, again: false, fading: None };
        let out = pieces(&mut ping, 5000);
        assert!(out[..3000] == sound && out[3000..].iter().all(|sample| *sample == 0) && ping.over());
        let mut ring = Tape { sound: sound.clone(), at: 0, again: true, fading: None };
        let out = pieces(&mut ring, 9000);
        assert!(out == sound.repeat(3) && !ring.over());
        ring.fading = Some(FADE);
        let out = pieces(&mut ring, 4000);
        assert!(ring.over() && out[960..].iter().all(|sample| *sample == 0), "10 ms, then silence");
        assert!(out.windows(3).all(|three| three[0].abs_diff(three[2]) < 3000), "no click");
    }
}
