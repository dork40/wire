//! What the computer plays, for a screen share with sound, and the same from somebody else.
//! Stereo, 20 ms per packet, Opus: the format of the Python client's shares.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use opus::{Application, Bitrate, Channels, Decoder, Encoder};

use crate::backend::{self, Playback, Recording, What};
use crate::device::Samples;
use crate::engine::Result;
use crate::{FRAME, RATE};

/// Left and right in turn.
const SAMPLES: usize = FRAME * 2;
const BITRATE: i32 = 128_000;
/// Sound begins once this much is there, and what is more than the limit is left out to keep up with the picture.
const START: usize = SAMPLES * 3;
const LIMIT: usize = SAMPLES * 12;
/// The longest packet Opus knows, 120 ms.
const LONGEST: usize = SAMPLES * 6;

/// Recording what the speakers play. Dropping it ends that.
pub struct Listening {
    _record: Recording,
}

/// Gives a packet every 20 ms to `send`, which must not wait.
pub fn listen(mut send: impl FnMut(Vec<u8>) + Send + 'static) -> Result<Listening> {
    let text = |error: opus::Error| format!("the sound cannot be encoded: {error}");
    let mut encoder = Encoder::new(RATE as u32, Channels::Stereo, Application::Audio).map_err(text)?;
    encoder.set_bitrate(Bitrate::Bits(BITRATE)).map_err(text)?;
    let (mut samples, mut sound) = (Samples::default(), Vec::with_capacity(SAMPLES));
    let recorded = move |data: &[u8]| {
        samples.read(data, |sample| {
            sound.push(sample);
            if sound.len() == SAMPLES {
                if let Ok(packet) = encoder.encode_vec(&sound, 1500) {
                    send(packet);
                }
                sound.clear();
            }
        });
    };
    let record = backend::record(What::Played, 2, recorded)
        .map_err(|error| format!("the sound of this computer cannot be recorded: {error}"))?;
    Ok(Listening { _record: record })
}

/// Holds sound back a little, so that late packets leave no holes.
#[derive(Default)]
struct Buffer {
    samples: VecDeque<i16>,
    running: bool,
}

impl Buffer {
    fn add(&mut self, sound: &[i16]) {
        self.samples.extend(sound);
        if self.samples.len() > LIMIT {
            // Whole pairs, or left and right change places.
            let extra = self.samples.len() - START;
            self.samples.drain(..extra - extra % 2);
        }
        self.running |= self.samples.len() >= START;
    }

    fn fill(&mut self, data: &mut [u8]) {
        if self.samples.len() * 2 < data.len() {
            self.running = false;
        }
        for sample in data.as_chunks_mut::<2>().0 {
            *sample = if self.running { self.samples.pop_front().unwrap_or(0) } else { 0 }.to_le_bytes();
        }
    }
}

/// The sound of somebody else's share. Dropping it ends that.
pub struct Playing {
    _playback: Playback,
    buffer: Arc<Mutex<Buffer>>,
    decoder: Decoder,
}

fn locked(buffer: &Mutex<Buffer>) -> MutexGuard<'_, Buffer> {
    buffer.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Playing {
    /// `speaker` is the one from the settings; none is the default one.
    pub fn open(speaker: Option<&str>) -> Result<Playing> {
        let decoder = Decoder::new(RATE as u32, Channels::Stereo).map_err(|error| error.to_string())?;
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let source = buffer.clone();
        let playback = backend::play(speaker, 2, move |data| locked(&source).fill(data))
            .map_err(|error| format!("the speaker cannot be opened: {error}"))?;
        Ok(Playing { _playback: playback, buffer, decoder })
    }

    /// What cannot be decoded is left out.
    pub fn add(&mut self, packet: &[u8]) {
        let mut sound = [0; LONGEST];
        if let Ok(pairs) = self.decoder.decode(packet, &mut sound, false) {
            locked(&self.buffer).add(&sound[..pairs * 2]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_waits_for_a_reserve_and_never_falls_far_behind() {
        let mut buffer = Buffer::default();
        let mut out = [1; SAMPLES * 2];
        buffer.add(&[7; SAMPLES]);
        buffer.fill(&mut out);
        assert_eq!(out, [0; SAMPLES * 2], "not yet");
        buffer.add(&[7; SAMPLES * 2]);
        buffer.fill(&mut out);
        assert_eq!(out[..2], 7_i16.to_le_bytes());
        for _ in 0..100 {
            buffer.add(&[7; SAMPLES]);
        }
        assert!(buffer.samples.len() <= LIMIT);
        for _ in 0..20 {
            buffer.fill(&mut out);
        }
        assert!(!buffer.running && out == [0; SAMPLES * 2], "empty: silence until there is a reserve again");
    }
}
