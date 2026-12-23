//! Tells speech from background noise by how far it stands out.
use crate::Sound;

/// 300 ms, so that ends of words and short pauses are not cut off.
const HOLD: u32 = 15;
const ABOVE_NOISE_DB: f32 = 9.0;
/// Words can begin with little more than a breath. Python takes -55 and cuts up to 40 ms off quiet voices.
const QUIETEST_DB: f32 = -62.0;

pub struct Detector {
    noise: f32,
    hold: u32,
}

impl Default for Detector {
    fn default() -> Detector {
        Detector { noise: -60.0, hold: 0 }
    }
}

/// 0 dB is a full-scale square wave.
pub fn level_db(sound: &Sound) -> f32 {
    let power = sound.iter().map(|sample| f32::from(*sample).powi(2)).sum::<f32>() / sound.len() as f32;
    20.0 * (power.sqrt().max(1.0) / 32_768.0).log10()
}

impl Detector {
    pub fn speech(&mut self, sound: &Sound) -> bool {
        let level = level_db(sound);
        // Down at once, up slowly, and slower still while someone speaks.
        let speed = if self.hold > 0 { 0.01 } else { 0.05 };
        self.noise = if level < self.noise { level } else { self.noise + speed * (level - self.noise) };
        if level > self.noise + ABOVE_NOISE_DB && level > QUIETEST_DB {
            self.hold = HOLD + 1;
        } else {
            self.hold = self.hold.saturating_sub(1);
        }
        self.hold > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME;

    fn tone(amplitude: f32) -> Sound {
        std::array::from_fn(|n| (amplitude * (n as f32 * 0.13).sin()) as i16)
    }

    #[test]
    fn a_voice_is_found_and_its_end_is_not_cut_off() {
        let mut detector = Detector::default();
        assert!(!(0..50).any(|_| detector.speech(&[0; FRAME])));
        assert!(detector.speech(&tone(4000.0)));
        let after = (0..100).take_while(|_| detector.speech(&tone(20.0))).count();
        assert_eq!(after, HOLD as usize);
    }

    #[test]
    fn a_steady_fan_is_not_speech_for_long() {
        let mut detector = Detector::default();
        let last = (0..500).filter(|_| detector.speech(&tone(600.0))).count();
        assert!(last < 250, "{last}");
        assert!(!detector.speech(&tone(600.0)));
        assert!(detector.speech(&tone(6000.0)), "a voice over the fan");
    }
}
