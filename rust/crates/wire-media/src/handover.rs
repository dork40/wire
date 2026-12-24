//! Who encodes a share: it begins on the CPU, and the video engine takes over once the line is known to be good.
//!
//! The video engine of an AMD card hung twice right after a new encoder for a small picture with little bitrate (DECISIONS.md,
//! section 17). So it is never asked for that, and never again and again within a short time.
use std::time::{Duration, Instant};

use crate::video::Settings;

/// Bits per second from which the video engine is worth it, and below which it has to go. The gap keeps it from going back and forth.
pub const ENOUGH: u32 = 4_000_000;
const TOO_LITTLE: u32 = 3_000_000;
/// Pixels. The hangs were at 960x540; the CPU does such pictures easily.
const SMALLEST: u32 = 800_000;
/// The line has to hold for this long, or for the second time when it does not carry full quality.
const HELD: Duration = Duration::from_millis(500);
const HELD_WITH_LESS: Duration = Duration::from_secs(2);
/// Before the video engine is tried again: after the line was too weak, and after it stopped by itself, as when a window gets
/// another size. Doubles each time.
const AFTER_WEAK: Duration = Duration::from_secs(10);
const AFTER_STOP: Duration = Duration::from_secs(3);
const LONGEST: Duration = Duration::from_secs(300);
/// After working for so long the pauses begin short again.
const SETTLED: Duration = Duration::from_secs(60);

/// Whether the video engine may be asked for this. `settings` holds the real size of the pictures.
pub fn safe(settings: &Settings) -> bool {
    settings.bitrate >= TOO_LITTLE && settings.width * settings.height >= SMALLEST
}

pub struct Handover {
    possible: bool,
    /// The video engine has the work, or is getting it.
    engine: bool,
    since: Option<Instant>,
    /// How long the line has been good.
    good: Option<Instant>,
    pause: Option<Duration>,
}

impl Handover {
    pub fn new(possible: bool) -> Handover {
        Handover { possible, engine: false, since: None, good: None, pause: None }
    }

    /// Whether the video engine should do the work now. `wanted` is what it would be asked for, `full` that it cannot get better.
    pub fn decide(&mut self, wanted: &Settings, full: bool, now: Instant) -> bool {
        if self.engine {
            if !safe(wanted) {
                self.stopped(AFTER_WEAK, now);
            }
        } else if !self.possible || !safe(wanted) || wanted.bitrate < ENOUGH {
            self.good = None;
        } else {
            let good = now.saturating_duration_since(*self.good.get_or_insert(now));
            if good >= self.pause.unwrap_or(if full { HELD } else { HELD_WITH_LESS }) {
                (self.engine, self.since) = (true, Some(now));
            }
        }
        self.engine
    }

    fn stopped(&mut self, least: Duration, now: Instant) {
        let settled = self.since.is_none_or(|since| now.saturating_duration_since(since) >= SETTLED);
        let longer = self.pause.filter(|_| !settled).map_or(least, |pause| pause * 2);
        self.pause = Some(longer.clamp(least, LONGEST));
        (self.engine, self.good) = (false, None);
    }

    /// It worked and then ended by itself.
    pub fn ended(&mut self, now: Instant) {
        self.stopped(AFTER_STOP, now);
    }

    /// It never worked, so it is not tried again.
    pub fn impossible(&mut self) {
        (self.possible, self.engine) = (false, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(width: u32, height: u32, megabits: f64) -> Settings {
        Settings { width, height, fps: 60, bitrate: (megabits * 1e6) as u32, high_profile: true }
    }

    /// When it first has the engine, in ms, asked every 100 ms.
    fn first(
        handover: &mut Handover,
        wanted: &Settings,
        full: bool,
        (from, to): (u64, u64),
        start: Instant,
    ) -> Option<u64> {
        (from / 100..to / 100)
            .map(|n| n * 100)
            .find(|ms| handover.decide(wanted, full, start + Duration::from_millis(*ms)))
    }

    #[test]
    fn a_good_line_gets_the_engine_soon_and_a_fair_one_a_little_later() {
        let start = Instant::now();
        assert_eq!(first(&mut Handover::new(true), &at(1920, 1080, 8.0), true, (0, 9000), start), Some(500));
        assert_eq!(first(&mut Handover::new(true), &at(1600, 900, 4.0), false, (0, 9000), start), Some(2000));
    }

    #[test]
    fn little_bitrate_and_small_pictures_stay_on_the_cpu() {
        let start = Instant::now();
        for wanted in [at(1280, 720, 3.9), at(960, 540, 20.0), at(640, 360, 1.0)] {
            assert_eq!(first(&mut Handover::new(true), &wanted, true, (0, 60_000), start), None, "{wanted:?}");
        }
        assert_eq!(first(&mut Handover::new(false), &at(1920, 1080, 20.0), true, (0, 60_000), start), None);
    }

    #[test]
    fn a_line_that_is_good_only_for_moments_does_not_count() {
        let start = Instant::now();
        let mut handover = Handover::new(true);
        for n in 0..100 {
            let wanted = at(1920, 1080, if n % 4 == 3 { 2.0 } else { 9.0 });
            assert!(!handover.decide(&wanted, true, start + Duration::from_millis(n * 100)));
        }
    }

    #[test]
    fn it_goes_at_once_when_the_line_gets_weak_and_comes_back_later_each_time() {
        let start = Instant::now();
        let mut handover = Handover::new(true);
        let good = at(1920, 1080, 20.0);
        let mut now = first(&mut handover, &good, true, (0, 1000), start).unwrap();
        assert!(
            handover.decide(&at(1600, 900, 3.2), false, start + Duration::from_millis(now)),
            "a little less is fine"
        );
        for pause in [10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000] {
            now += 1000;
            assert!(!handover.decide(&at(1280, 720, 2.9), false, start + Duration::from_millis(now)));
            let again = first(&mut handover, &good, true, (now + 100, now + 400_000), start).unwrap();
            assert_eq!(again - now - 100, pause);
            now = again;
        }
        // After a good while the past is forgotten.
        now += 60_000;
        assert!(!handover.decide(&at(1280, 720, 1.0), false, start + Duration::from_millis(now)));
        assert_eq!(first(&mut handover, &good, true, (now + 100, now + 400_000), start), Some(now + 10_100));
    }

    #[test]
    fn an_engine_that_stops_gets_another_chance_and_one_that_never_worked_does_not() {
        let start = Instant::now();
        let mut handover = Handover::new(true);
        let good = at(1920, 1080, 20.0);
        assert_eq!(first(&mut handover, &good, true, (0, 1000), start), Some(500));
        handover.ended(start + Duration::from_millis(600));
        assert_eq!(first(&mut handover, &good, true, (600, 9000), start), Some(3600));
        handover.ended(start + Duration::from_millis(3700));
        assert_eq!(first(&mut handover, &good, true, (3700, 20_000), start), Some(9700));
        handover.impossible();
        assert_eq!(first(&mut handover, &good, true, (9800, 900_000), start), None);
    }
}
