//! What cameras have in common on every system: which of their modes to take, and which of their pictures.
#[cfg(any(windows, test))]
use std::cmp::Reverse;
use std::time::Duration;

use crate::clock::now_us;
use crate::desktop::CAMERA_SIZE;
use crate::video::{Settings, fit};

pub const FPS: u32 = 30;
/// Longer without a picture means that the camera is stuck.
pub const SILENCE: Duration = Duration::from_secs(5);

/// No camera sends more than this, whatever the settings say.
pub fn limited(settings: Settings) -> Settings {
    let (width, height) = fit(CAMERA_SIZE, (settings.width, settings.height));
    Settings { width, height, fps: settings.fps.min(FPS), ..settings }
}

/// Leaves pictures out when the camera is faster than wanted.
#[derive(Default)]
pub struct Rhythm {
    due: i64,
}

impl Rhythm {
    /// When the picture was taken, or `None` when it is not needed. `taken` is what the driver says.
    pub fn next(&mut self, taken: i64, fps: u32) -> Option<i64> {
        self.at(taken, now_us(), fps)
    }

    fn at(&mut self, taken: i64, now: i64, fps: u32) -> Option<i64> {
        // Some drivers use another clock.
        let taken = if (now - 1_000_000..=now).contains(&taken) { taken } else { now };
        let interval = 1_000_000 / i64::from(fps);
        // A little early is fine: the camera's rhythm is not exact.
        if taken < self.due - interval / 4 {
            return None;
        }
        self.due = (self.due + interval).max(taken);
        Some(taken)
    }
}

/// One of the ways a camera can send pictures.
#[cfg(any(windows, test))] // FFmpeg chooses on Linux
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mode {
    pub size: (u32, u32),
    pub fps: f64,
    /// Has to be decoded first.
    pub compressed: bool,
}

/// All of them on one line.
#[cfg(any(windows, test))]
pub fn summary(modes: &[Mode]) -> String {
    let one = |Mode { size, fps, compressed }: &Mode| {
        format!("{}x{}@{fps:.0}{}", size.0, size.1, if *compressed { " compressed" } else { "" })
    };
    let mut all: Vec<String> = modes.iter().map(one).collect();
    all.dedup();
    all.join(", ")
}

/// The mode that is nearest to what is wanted: first smooth, then large enough, then no larger than needed.
#[cfg(any(windows, test))]
pub fn best(modes: &[Mode]) -> Option<usize> {
    let area = |(width, height): (u32, u32)| u64::from(width) * u64::from(height);
    let worth = |mode: &Mode| {
        let seen = area((mode.size.0.min(CAMERA_SIZE.0), mode.size.1.min(CAMERA_SIZE.1)));
        // Cameras say 29.97, or 30.00003.
        let rate = (mode.fps.min(f64::from(FPS)) * 2.0).round() as u64;
        (mode.fps >= 24.0, seen, rate, Reverse(area(mode.size)), !mode.compressed)
    };
    let usable = modes.iter().enumerate().filter(|(_, mode)| area(mode.size) > 0 && mode.fps >= 1.0);
    // The first one of several equals.
    usable.rev().max_by_key(|(_, mode)| worth(mode)).map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u32, height: u32, fps: f64, compressed: bool) -> Mode {
        Mode { size: (width, height), fps, compressed }
    }

    #[test]
    fn the_smooth_mode_of_the_right_size_is_taken() {
        let usual = [
            mode(640, 480, 30.0, false),
            mode(1280, 720, 10.0, false),
            mode(1920, 1080, 5.0, false),
            mode(1920, 1080, 30.0, true),
            mode(1280, 720, 60.0, true),
            mode(1280, 720, 30.0, true),
            mode(1280, 720, 29.97, false),
        ];
        assert_eq!(best(&usual), Some(6), "no decoding where it is not needed");
        assert_eq!(summary(&usual[4..6]), "1280x720@60 compressed, 1280x720@30 compressed");
        assert_eq!(best(&usual[..6]), Some(4));
        assert_eq!(best(&usual[..4]), Some(3), "larger is fine, it is scaled down");
        assert_eq!(best(&usual[..3]), Some(0), "10 pictures per second are none");
        assert_eq!(best(&usual[1..3]), Some(0));
        assert_eq!(best(&[mode(0, 0, 30.0, false), mode(640, 480, 0.0, false)]), None);
    }

    #[test]
    fn a_fast_camera_is_slowed_down_and_a_strange_clock_is_ignored() {
        let mut rhythm = Rhythm::default();
        let taken = (0..60).filter_map(|n| rhythm.at(5_000_000 + n * 16_667, 5_000_000 + n * 16_667 + 9000, 30));
        assert!((29..=31).contains(&taken.count()));
        assert_eq!(Rhythm::default().at(77, 9_000_000, 30), Some(9_000_000));
        assert_eq!(Rhythm::default().at(8_990_000, 9_000_000, 30), Some(8_990_000));
    }
}
