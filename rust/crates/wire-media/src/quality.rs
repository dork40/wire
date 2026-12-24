//! Picks size, speed and bitrate of a share from what the network carries and the CPU can encode.
use std::time::{Duration, Instant};

use crate::video::Settings;

/// Largest size, pictures per second, bits per second it needs at least, and the most worth spending on it.
struct Level {
    size: (u32, u32),
    fps: u32,
    least: u32,
    most: u32,
    who: Who,
}

/// Whose shortage a level is for.
#[derive(Clone, Copy, PartialEq)]
enum Who {
    Both,
    Network,
    Processor,
}

const fn level(width: u32, fps: u32, least: u32, most: u32, who: Who) -> Level {
    // 16:10, so that laptop screens keep their full width too.
    Level { size: (width, width * 10 / 16), fps, least, most, who }
}

/// On a weak line a sharp picture counts for more than a smooth one: text has to stay readable. A slow CPU gets smaller
/// pictures instead, as half as many would be a waste of a good line.
const LEVELS: [Level; 10] = [
    level(2560, 60, 12_000_000, 30_000_000, Who::Both),
    level(1920, 60, 5_000_000, 20_000_000, Who::Both),
    level(1600, 60, 3_500_000, 14_000_000, Who::Both),
    level(1280, 60, 2_200_000, 9_000_000, Who::Both),
    level(1280, 30, 1_200_000, 5_000_000, Who::Both),
    level(1280, 15, 500_000, 2_500_000, Who::Network),
    level(960, 30, 0, 2_500_000, Who::Processor),
    level(960, 15, 250_000, 1_500_000, Who::Network),
    level(640, 30, 0, 1_200_000, Who::Processor),
    level(640, 15, 0, 800_000, Who::Both),
];
/// Where a computer without a video engine begins: 720p30, or 540p30 with few cores.
const SOFTWARE_START: usize = 4;
const WEAK_START: usize = 6;

/// Enough for a size somebody has chosen.
const PLENTY: u32 = 8_000_000;

/// Of the time between two pictures, the part encoding may take. The rest is for the shared program.
const BUSY: f64 = 0.6;
/// What the next better level may take by calculation before it is tried.
const ROOM: f64 = 0.4;
const SLOW_AFTER: Duration = Duration::from_secs(1);
const TRY_AFTER: Duration = Duration::from_secs(6);
/// After a better level turned out to be too much.
const TRY_AGAIN_AFTER: Duration = Duration::from_secs(60);

/// What the user asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Wish {
    /// `None` leaves size and speed to us.
    pub size: Option<(u32, u32)>,
    pub fps: Option<u32>,
    pub bitrate: Option<u32>,
}

impl Wish {
    fn automatic(&self) -> bool {
        self.size.is_none() && self.fps.is_none()
    }

    /// The most the encoder may ever produce.
    pub fn highest_bitrate(&self, original: (u32, u32)) -> u32 {
        self.bitrate.unwrap_or_else(|| {
            let (width, height) = self.size.map_or(original, |size| (size.0.min(original.0), size.1.min(original.1)));
            let pixels = f64::from(width) * f64::from(height) * f64::from(self.fps.unwrap_or(60));
            // 20 Mbit/s for 1080p60.
            ((pixels / (1920.0 * 1080.0 * 60.0) * 20e6) as u32).clamp(1_200_000, 40_000_000)
        })
    }
}

pub struct Quality {
    wish: Wish,
    original: (u32, u32),
    high_profile: bool,
    /// What the network carries.
    bitrate: u32,
    /// The best level each of them allows. Larger numbers are worse pictures.
    network: usize,
    processor: usize,
    /// Since when encoding has been too slow, or fast enough for more.
    slow: Option<Instant>,
    fast: Option<Instant>,
    failed: Option<Instant>,
}

impl Quality {
    /// `original` is the size of the screen, window or camera.
    pub fn new(wish: Wish, original: (u32, u32), high_profile: bool) -> Quality {
        let bitrate = wish.highest_bitrate(original);
        // The smallest one that shows everything. A larger one would only waste bitrate.
        let covers = |level: &Level| level.fps == 60 && level.size.0 >= original.0 && level.size.1 >= original.1;
        let first = LEVELS.iter().rposition(covers).unwrap_or(0);
        Quality {
            wish,
            original,
            high_profile,
            bitrate,
            network: first,
            processor: first,
            slow: None,
            fast: None,
            failed: None,
        }
    }

    /// The encoder turned out to run on the CPU.
    pub fn software(&mut self, cores: usize) {
        self.processor = self.processor.max(if cores < 4 { WEAK_START } else { SOFTWARE_START });
    }

    /// The video engine has the work now, and the CPU no longer limits anything.
    pub fn engine(&mut self) {
        self.processor = 0;
        (self.slow, self.fast) = (None, None);
    }

    pub fn settings(&self) -> Settings {
        self.at(self.network.max(self.processor))
    }

    /// What a video engine would be asked for.
    pub fn for_engine(&self) -> Settings {
        self.at(self.network)
    }

    /// The network carries the best this share can be, or nearly.
    pub fn full(&self) -> bool {
        let best = Quality::new(self.wish, self.original, self.high_profile);
        if self.wish.automatic() { self.network == best.network } else { self.bitrate >= best.bitrate.min(PLENTY) }
    }

    fn at(&self, level: usize) -> Settings {
        let level = &LEVELS[level];
        let (size, fps, most) = if self.wish.automatic() {
            (level.size, level.fps, self.wish.bitrate.unwrap_or(level.most))
        } else {
            (self.wish.size.unwrap_or(self.original), self.wish.fps.unwrap_or(60), u32::MAX)
        };
        Settings {
            width: size.0,
            height: size.1,
            fps,
            bitrate: self.bitrate.min(most),
            high_profile: self.high_profile,
        }
    }

    /// The network's estimate has changed.
    pub fn network(&mut self, bitrate: u32) {
        self.bitrate = bitrate;
        let ours = |level: &Level| level.who != Who::Processor;
        let fits = |level: &Level| ours(level) && level.least <= bitrate;
        let now = &LEVELS[self.network];
        if !fits(now) {
            self.network = LEVELS.iter().position(fits).unwrap_or(LEVELS.len() - 1).max(self.network);
        } else {
            // Better again only with some room, or it would go back and forth.
            let better =
                LEVELS.iter().position(|level| ours(level) && f64::from(level.least) * 1.25 <= f64::from(bitrate));
            let best = Quality::new(self.wish, self.original, self.high_profile).network;
            self.network = self.network.min(better.unwrap_or(self.network).max(best));
        }
    }

    /// Called about once per picture with the CPU time one takes, zero with a video engine. True when `settings`
    /// has changed.
    pub fn processor(&mut self, cost: Duration, now: Instant) -> bool {
        if cost.is_zero() || !self.wish.automatic() {
            return false;
        }
        let current = self.network.max(self.processor);
        let share = |cost: f64, level: &Level| cost * f64::from(level.fps);
        let pixels = |level: &Level| f64::from(level.size.0) * f64::from(level.size.1);
        let cost = cost.as_secs_f64();
        if share(cost, &LEVELS[current]) > BUSY {
            self.fast = None;
            let slow = now.duration_since(*self.slow.get_or_insert(now)) >= SLOW_AFTER;
            let Some(less) = (current + 1..LEVELS.len()).find(|n| LEVELS[*n].who != Who::Network).filter(|_| slow)
            else {
                return false;
            };
            self.slow = None;
            self.failed = Some(now);
            self.processor = less;
            return true;
        }
        self.slow = None;
        // Only when the CPU is what holds the quality down.
        if self.processor <= self.network {
            return false;
        }
        let Some(more) = (0..self.processor).rfind(|n| LEVELS[*n].who != Who::Network) else { return false };
        let next = &LEVELS[more];
        let predicted = share(cost * pixels(next) / pixels(&LEVELS[current]), next);
        let best = Quality::new(self.wish, self.original, self.high_profile).processor;
        if self.processor == best || predicted > ROOM {
            self.fast = None;
            return false;
        }
        let since = now.duration_since(*self.fast.get_or_insert(now));
        if since < TRY_AFTER || self.failed.is_some_and(|at| now.duration_since(at) < TRY_AGAIN_AFTER) {
            return false;
        }
        self.fast = None;
        self.processor = more;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: (u32, u32) = (1920, 1200);

    fn size(quality: &Quality) -> (u32, u32, u32) {
        let settings = quality.settings();
        (settings.width, settings.height, settings.fps)
    }

    #[test]
    fn begins_with_the_full_picture_and_follows_the_network() {
        let mut quality = Quality::new(Wish::default(), SCREEN, true);
        assert_eq!(size(&quality), (1920, 1200, 60));
        quality.network(4_000_000);
        assert_eq!(size(&quality), (1600, 1000, 60));
        assert_eq!(quality.settings().bitrate, 4_000_000);
        quality.network(1_000_000);
        assert_eq!(size(&quality), (1280, 800, 15), "fewer pictures before smaller ones");
        quality.network(1_300_000);
        assert_eq!(size(&quality), (1280, 800, 15), "too little room to go up");
        quality.network(18_000_000);
        assert_eq!(size(&quality), (1920, 1200, 60));
        quality.network(50_000);
        assert_eq!(size(&quality), (640, 400, 15));
    }

    #[test]
    fn a_chosen_size_stays_and_only_the_bitrate_adapts() {
        let wish = Wish { size: Some((1280, 720)), fps: Some(30), bitrate: None };
        let mut quality = Quality::new(wish, SCREEN, true);
        quality.software(2);
        quality.network(900_000);
        assert!(!quality.processor(Duration::from_millis(500), Instant::now()));
        assert_eq!((size(&quality), quality.settings().bitrate), ((1280, 720, 30), 900_000));
    }

    #[test]
    fn software_begins_low_and_steps_by_the_measured_time() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let ms = Duration::from_millis;
        let mut quality = Quality::new(Wish::default(), SCREEN, true);
        quality.software(2);
        assert_eq!(size(&quality), (960, 600, 30));
        assert!(!quality.processor(ms(3), after(0)));
        assert!(!quality.processor(ms(3), after(5000)));
        assert!(quality.processor(ms(3), after(6100)), "enough room for 720p30");
        assert_eq!(size(&quality), (1280, 800, 30));
        assert!(!quality.processor(ms(25), after(7000)), "one slow second first");
        assert!(quality.processor(ms(25), after(8100)));
        assert_eq!(size(&quality), (960, 600, 30));
        assert!(!quality.processor(ms(3), after(9000)));
        assert!(!quality.processor(ms(3), after(30_000)), "not again so soon");
        assert!(quality.processor(ms(3), after(70_000)));
    }

    #[test]
    fn a_weak_line_and_a_slow_cpu_have_their_own_steps() {
        let start = Instant::now();
        let mut quality = Quality::new(Wish::default(), SCREEN, true);
        quality.software(8);
        for second in 0..60 {
            quality.processor(Duration::from_millis(200), start + Duration::from_secs(second));
        }
        assert_eq!(size(&quality), (640, 400, 15), "there is always a last step");
        let mut quality = Quality::new(Wish::default(), SCREEN, true);
        quality.software(8);
        for (bitrate, wanted) in [(1_000_000, (1280, 800, 15)), (400_000, (960, 600, 15)), (200_000, (640, 400, 15))] {
            quality.network(bitrate);
            assert_eq!(size(&quality), wanted);
        }
    }

    #[test]
    fn small_windows_are_not_enlarged_and_video_engines_are_not_limited() {
        let mut quality = Quality::new(Wish::default(), (800, 600), true);
        assert_eq!(quality.settings().fps, 60);
        assert!(!quality.processor(Duration::ZERO, Instant::now()));
        quality.network(20_000_000);
        assert_eq!(quality.settings().fps, 60);
    }
}
