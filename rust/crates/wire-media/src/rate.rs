//! Chooses the encoder's bitrate from the network's estimate. Every change costs a keyframe with today's
//! encoders, so small ones are ignored, going down is quick and going up takes its time.
use std::time::{Duration, Instant};

const LOWEST: u32 = 400_000;
/// The rest is for repeated packets, headers and keyframes.
const SHARE_OF_ESTIMATE: f64 = 0.8;
const DOWN: f64 = 0.85;
const UP: f64 = 1.25;
const CEILING_STEP: f64 = 1.5;
/// Of the bitrate that turned out to be too much.
const CONGESTED: f64 = 0.5;
const PAUSE_DOWN: Duration = Duration::from_millis(500);
const PAUSE_UP: Duration = Duration::from_secs(4);

pub struct Rate {
    highest: u32,
    current: u32,
    changed: Option<Instant>,
    /// After congestion the estimate is not believed at once. This limit rises step by step.
    ceiling: u32,
}

impl Rate {
    pub fn new(highest: u32) -> Rate {
        Rate { highest, current: highest, changed: None, ceiling: highest }
    }

    pub fn highest(&self) -> u32 {
        self.highest
    }

    /// The new bitrate, if it is worth a change.
    pub fn estimate(&mut self, estimate: u64, now: Instant) -> Option<u32> {
        let since = self.changed.map_or(Duration::MAX, |at| now.saturating_duration_since(at));
        if since >= PAUSE_UP && self.ceiling <= self.current {
            self.ceiling = ((f64::from(self.ceiling) * CEILING_STEP) as u32).min(self.highest);
        }
        let wanted = (estimate as f64 * SHARE_OF_ESTIMATE).min(self.ceiling.into()).max(LOWEST.into());
        let ratio = wanted / f64::from(self.current);
        let to_the_top = wanted >= f64::from(self.highest) && self.current < self.highest;
        let change = (ratio < DOWN && since >= PAUSE_DOWN) || ((ratio > UP || to_the_top) && since >= PAUSE_UP);
        change.then(|| {
            self.changed = Some(now);
            self.current = wanted as u32;
            self.current
        })
    }

    /// Packets wait too long, whatever the estimate says. Returns the bitrate to go on with.
    pub fn congested(&mut self, now: Instant) -> u32 {
        self.current = ((f64::from(self.current) * CONGESTED) as u32).max(LOWEST.min(self.highest));
        self.ceiling = self.current;
        self.changed = Some(now);
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_network_down_quickly_and_up_slowly() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(20_000_000);
        assert_eq!(rate.estimate(60_000_000, after(0)), None, "never above the chosen maximum");
        assert_eq!(rate.estimate(23_000_000, after(0)), None, "small changes are not worth a keyframe");
        assert_eq!(rate.estimate(10_000_000, after(10)), Some(8_000_000));
        assert_eq!(rate.estimate(5_000_000, after(100)), None, "one change at a time");
        assert_eq!(rate.estimate(5_000_000, after(600)), Some(4_000_000));
        assert_eq!(rate.estimate(50_000_000, after(2000)), None);
        assert_eq!(rate.estimate(50_000_000, after(5000)), Some(20_000_000));
        assert_eq!(rate.estimate(0, after(9000)), Some(400_000));
    }

    #[test]
    fn congestion_halves_the_bitrate_and_the_way_back_is_careful() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut rate = Rate::new(20_000_000);
        assert_eq!(rate.congested(start), 10_000_000);
        assert_eq!(rate.congested(start), 5_000_000);
        assert_eq!(rate.estimate(50_000_000, after(1)), None, "an estimate from before");
        assert_eq!(rate.estimate(50_000_000, after(4)), Some(7_500_000));
        assert_eq!(rate.estimate(50_000_000, after(8)), Some(11_250_000));
        assert_eq!(rate.estimate(2_000_000, after(9)), Some(1_600_000));
    }

    #[test]
    fn returns_all_the_way_to_the_maximum() {
        let start = Instant::now();
        let mut rate = Rate::new(10_000_000);
        assert_eq!(rate.estimate(10_000_000, start), Some(8_000_000));
        assert_eq!(rate.estimate(13_000_000, start + PAUSE_UP), Some(10_000_000));
    }
}
