//! Several voices at once.
use crate::{FRAME, Sound};

/// Above this it gets softer instead of clipped.
const KNEE: f32 = 24_000.0;
const REST: f32 = 32_767.0 - KNEE;

pub fn mix<'a>(voices: impl IntoIterator<Item = (&'a Sound, f32)>) -> Sound {
    let mut sum = [0.0_f32; FRAME];
    for (voice, volume) in voices {
        for (sum, sample) in sum.iter_mut().zip(voice) {
            *sum += f32::from(*sample) * volume;
        }
    }
    sum.map(|value| {
        let over = value.abs() - KNEE;
        if over <= 0.0 { value as i16 } else { (KNEE + REST * (over / REST).tanh()).copysign(value) as i16 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_voices_add_up_and_loud_ones_never_wrap() {
        assert_eq!(mix([(&[1000; FRAME], 1.0), (&[-300; FRAME], 2.0)]), [400; FRAME]);
        assert_eq!(mix([]), [0; FRAME]);
        let loud = mix([(&[30_000; FRAME], 2.0), (&[30_000; FRAME], 2.0)]);
        assert!(loud.iter().all(|sample| *sample > 32_000));
        assert!(mix([(&[-32_768; FRAME], 2.0)]).iter().all(|sample| *sample < -32_000));
    }
}
