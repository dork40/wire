//! Chooses the encoder's bitrate from the network's estimate. Every change costs a keyframe with today's
//! encoders, so small ones are ignored. Down goes at once, up only with what the network has carried for a while.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The pacer lets out what the estimate says, which can be less than any limit set here. An encoder that makes more than that fills the
/// queue again and again, so this is low.
const LOWEST: u32 = 150_000;
/// Nothing is known about the line yet. Too much here fills the queue of a mobile cell with seconds of pictures, and the
/// sender hears about it only after the same seconds. A good line gets more after a moment.
const START: u32 = 1_000_000;
const LOW: u32 = 1_500_000;
/// The rest is for repeated packets, headers and keyframes.
const SHARE_OF_ESTIMATE: f64 = 0.8;
const DOWN: f64 = 0.85;
const UP: f64 = 1.25;
/// Of the bitrate that turned out to be too much. Deep, because a keyframe that is too large again costs another third of a
/// second of standing still, while the way back up takes only a few seconds.
const CONGESTED: f64 = 0.25;
/// Of the estimate, which is still falling at that moment.
const SHARE_WHILE_FALLING: f64 = 0.4;
const PAUSE_DOWN: Duration = Duration::from_millis(500);
const PAUSE_UP: Duration = Duration::from_secs(2);
/// When the network has shown that it carries this many times the present bitrate, a short dip was the reason to go down, not
/// too much on a line that carries little. Then the steps up come this fast, however often the bitrate had to go down.
const FAR_BELOW: f64 = 3.0;
const PAUSE_FAR_BELOW: Duration = Duration::from_secs(1);
/// Until something was too much for the first time.
const FIRST_PAUSE_UP: Duration = Duration::from_millis(700);
const FIRST_STEADY: Duration = Duration::from_millis(300);
/// After going up was a mistake the pause doubles, up to this.
const LONGEST_PAUSE_UP: Duration = Duration::from_secs(6);
/// Going up was a mistake when it has to be taken back within this time.
const MISTAKE: Duration = Duration::from_secs(5);
/// Going up needs an estimate that held for this long.
const STEADY: Duration = Duration::from_millis(1000);
/// After congestion the estimate still falls for a while. What it says then is no reason to go up.
const STILL_FALLING: Duration = Duration::from_millis(2500);
/// What was too much is not tried again for this long, doubling with every further time up to the longest.
const REMEMBER: Duration = Duration::from_secs(6);
const LONGEST_REMEMBER: Duration = Duration::from_secs(12);
/// Of what was too much, safe to use meanwhile.
const BELOW_TOO_MUCH: f64 = 0.65;
/// A probe is so short that queues on the way hide how little gets through. So the bitrate at most doubles per step, and
/// grows only a little when it passes what was too much before.
const STEP_UP: f64 = 2.0;
const STEP_PAST: f64 = 1.6;
const ASK_EVERY: Duration = Duration::from_millis(1500);

pub struct Rate {
    highest: u32,
    current: u32,
    changed: Option<Instant>,
    went_up: Option<Instant>,
    pause_up: Duration,
    recent: VecDeque<(Instant, u64)>,
    congested: Option<Instant>,
    asked: Option<Instant>,
    /// Nothing has been too much so far.
    beginning: bool,
    /// The bitrate that was too much, since when, and for how long that counts.
    too_much: Option<(f64, Instant, Duration)>,
}

impl Rate {
    pub fn new(highest: u32) -> Rate {
        Rate {
            highest,
            current: highest,
            changed: None,
            went_up: None,
            pause_up: PAUSE_UP,
            recent: VecDeque::new(),
            congested: None,
            asked: None,
            beginning: false,
            too_much: None,
        }
    }

    /// For a line nobody knows yet.
    pub fn careful(highest: u32) -> Rate {
        Rate { current: highest.min(START), beginning: true, ..Rate::new(highest) }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    pub fn highest(&self) -> u32 {
        self.highest
    }

    /// Less is not possible.
    pub fn lowest(&self) -> bool {
        self.current <= LOWEST
    }

    pub fn low(&self) -> bool {
        self.current <= LOW
    }

    /// The new bitrate, if it is worth a change. Wants every estimate as it is, not averaged.
    pub fn estimate(&mut self, estimate: u64, now: Instant) -> Option<u32> {
        self.recent.push_back((now, estimate));
        self.decide(now)
    }

    /// The same without a new estimate: the last one may have held for long enough now.
    pub fn decide(&mut self, now: Instant) -> Option<u32> {
        let latest = self.recent.back()?.1;
        // The last one before the window still held when it began.
        let (steady_for, pause_up) =
            if self.beginning { (FIRST_STEADY, FIRST_PAUSE_UP) } else { (STEADY, self.pause_up) };
        while self.recent.get(1).is_some_and(|(at, _)| now.saturating_duration_since(*at) >= steady_for) {
            self.recent.pop_front();
        }
        let held = now.saturating_duration_since(self.recent.front()?.0) >= steady_for;
        let steady = self.recent.iter().map(|(_, estimate)| *estimate).min()?;
        let believe = self.congested.is_none_or(|at| now.saturating_duration_since(at) >= STILL_FALLING);

        let wanted = |estimate: u64| {
            (estimate as f64 * SHARE_OF_ESTIMATE).min(self.highest.into()).max(LOWEST.min(self.highest).into())
        };
        let since = self.changed.map_or(Duration::MAX, |at| now.saturating_duration_since(at));
        let current = f64::from(self.current);
        if wanted(latest) < current * DOWN && since >= PAUSE_DOWN {
            let bitrate = wanted(latest) as u32;
            self.down(bitrate, now);
            return Some(bitrate);
        }
        let far_below = wanted(steady) >= current * FAR_BELOW;
        let pause_up = if far_below { pause_up.min(PAUSE_FAR_BELOW) } else { pause_up };
        let better = wanted(steady).min(self.next_step(now));
        let worth_it = better > current * UP || better >= f64::from(self.highest) && self.current < self.highest;
        if !(worth_it && held && believe && since >= pause_up) {
            return None;
        }
        self.current = better as u32;
        (self.changed, self.went_up) = (Some(now), Some(now));
        Some(self.current)
    }

    /// The most that may come next on the way up.
    fn next_step(&self, now: Instant) -> f64 {
        let current = f64::from(self.current);
        match self.too_much {
            Some((limit, at, remember)) if now.saturating_duration_since(at) < remember => {
                (current * STEP_UP).min((limit * BELOW_TOO_MUCH).max(current))
            }
            // Passing it carefully; far above it, it no longer means anything.
            Some((limit, ..)) if current < limit * 2.0 && current * STEP_UP > limit * BELOW_TOO_MUCH => {
                current * STEP_PAST
            }
            _ => current * STEP_UP,
        }
    }

    fn down(&mut self, bitrate: u32, now: Instant) {
        self.beginning = false;
        self.pause_up = match self.went_up.take() {
            Some(at) if now.saturating_duration_since(at) < MISTAKE => (self.pause_up * 2).min(LONGEST_PAUSE_UP),
            Some(_) => PAUSE_UP,
            None => self.pause_up,
        };
        self.current = bitrate;
        self.changed = Some(now);
    }

    /// Packets wait too long, whatever the estimate says. Returns the bitrate to go on with.
    pub fn congested(&mut self, now: Instant) -> u32 {
        let less = f64::from(self.current) * CONGESTED;
        // Several times in a row are one congestion, and only the first says how much was too much.
        if self.congested.is_none_or(|at| now.saturating_duration_since(at) >= STILL_FALLING) {
            let remember = match self.too_much {
                Some((limit, at, remember)) if f64::from(self.current) < limit * 2.0 => {
                    if now.saturating_duration_since(at) < remember * 3 {
                        (remember * 2).min(LONGEST_REMEMBER)
                    } else {
                        REMEMBER
                    }
                }
                _ => REMEMBER,
            };
            self.too_much = Some((f64::from(self.current), now, remember));
        }
        let carried = self.recent.back().map_or(f64::MAX, |(_, estimate)| *estimate as f64 * SHARE_WHILE_FALLING);
        self.down((less.min(carried) as u32).max(LOWEST.min(self.highest)), now);
        self.congested = Some(now);
        self.current
    }

    /// Whether to find out now if the network carries more. Without that the estimate stays where it is, because it only
    /// grows with what is sent.
    pub fn ask_for_more(&mut self, now: Instant) -> bool {
        let every = if self.beginning { FIRST_PAUSE_UP } else { ASK_EVERY };
        let pause = if self.beginning { every } else { every.max(self.pause_up / 2) };
        let recently = |at: Option<Instant>, pause| at.is_some_and(|at| now.saturating_duration_since(at) < pause);
        if self.current >= self.highest || recently(self.changed, every) || recently(self.asked, pause) {
            return false;
        }
        self.asked = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 1_000_000;

    #[test]
    fn follows_the_network_down_at_once_and_up_when_it_holds() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(20_000_000);
        assert_eq!(rate.estimate(60 * M, after(0)), None, "never above the chosen maximum");
        assert_eq!(rate.estimate(23 * M, after(0)), None, "small changes are not worth a keyframe");
        assert_eq!(rate.estimate(10 * M, after(10)), Some(8_000_000));
        assert_eq!(rate.estimate(5 * M, after(100)), None, "one change at a time");
        assert_eq!(rate.estimate(5 * M, after(600)), Some(4_000_000));
        assert_eq!(rate.estimate(50 * M, after(2500)), None, "not held yet");
        assert_eq!(rate.decide(after(3400)), None);
        assert_eq!(rate.decide(after(3500)), Some(8_000_000), "held, without another estimate");
        assert_eq!(rate.decide(after(5500)), Some(16_000_000), "at most twice as much at a time");
        assert_eq!(rate.estimate(0, after(9000)), Some(150_000));
    }

    #[test]
    fn congestion_cuts_deep_and_an_estimate_that_still_falls_is_no_reason_to_go_up() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(20_000_000);
        rate.estimate(30 * M, start);
        assert_eq!(rate.congested(start), 5_000_000);
        assert_eq!(rate.decide(after(2100)), None, "an estimate from before");
        rate.estimate(3 * M, after(2200));
        assert_eq!(rate.congested(after(2300)), 600_000);
        assert_eq!(rate.decide(after(4700)), None);
        assert_eq!(rate.decide(after(4800)), Some(1_200_000), "far above what is sent, but it has held");
    }

    #[test]
    fn going_up_in_vain_is_tried_less_and_less_often() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(20_000_000);
        rate.estimate(5 * M, start);
        rate.estimate(10 * M, after(100));
        assert_eq!(rate.decide(after(2000)), Some(8_000_000));
        assert_eq!(rate.estimate(5 * M, after(3000)), Some(4_000_000));
        rate.estimate(10 * M, after(3100));
        assert_eq!(rate.decide(after(6900)), None);
        assert_eq!(rate.decide(after(7000)), Some(8_000_000));
    }

    #[test]
    fn after_a_short_dip_the_way_up_is_quick_even_when_going_up_was_a_mistake_before() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(20_000_000);
        rate.estimate(5 * M, start);
        rate.estimate(10 * M, after(100));
        assert_eq!(rate.decide(after(2000)), Some(8_000_000));
        assert_eq!(rate.estimate(M / 2, after(3000)), Some(400_000), "the pause is 4 s now");
        rate.estimate(7 * M, after(4500));
        let up: Vec<_> = (45..120).filter_map(|n| Some((n, rate.decide(after(n * 100))?))).collect();
        assert_eq!(
            up,
            [(55, 800_000), (65, 1_600_000), (75, 3_200_000), (115, 5_600_000)],
            "slower once it comes near"
        );
    }

    #[test]
    fn begins_low_and_climbs_quickly_until_something_was_too_much() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::careful(20_000_000);
        assert_eq!(rate.current(), 1_000_000);
        rate.estimate(40 * M, start);
        let up: Vec<_> = (0..60).filter_map(|n| rate.decide(after(n * 100))).collect();
        assert_eq!(up, [2_000_000, 4_000_000, 8_000_000, 16_000_000, 20_000_000]);
        let mut rate = Rate::careful(20_000_000);
        rate.congested(start);
        rate.estimate(40 * M, start);
        assert_eq!(rate.decide(after(2400)), None);
        assert_eq!(Rate::careful(600_000).current(), 600_000, "never above what was chosen");
    }

    #[test]
    fn asks_for_more_only_while_held_back() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(10_000_000);
        assert!(!rate.ask_for_more(start), "nothing to gain");
        rate.estimate(5 * M, start);
        assert!(!rate.ask_for_more(after(1000)));
        assert!(rate.ask_for_more(after(1500)));
        assert!(!rate.ask_for_more(after(2900)));
        assert!(rate.ask_for_more(after(3000)));
        assert_eq!(rate.estimate(13 * M, after(3100)), None);
        assert_eq!(rate.decide(after(4100)), Some(8_000_000));
        assert_eq!(rate.decide(after(6200)), Some(10_000_000), "all the way to the maximum");
        assert!(!rate.ask_for_more(after(9000)));
    }

    #[test]
    fn what_was_too_much_is_avoided_for_a_while_and_then_passed_in_small_steps() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut rate = Rate::new(3_000_000);
        rate.estimate(50 * M, start);
        assert_eq!(rate.congested(start), 750_000);
        rate.estimate(50 * M, after(100));
        assert_eq!(rate.decide(after(2500)), Some(1_500_000));
        assert_eq!(rate.decide(after(4500)), Some(1_950_000), "65 % of what was too much");
        assert_eq!(rate.decide(after(5900)), None);
        assert_eq!(rate.decide(after(6500)), Some(3_000_000));
        // The second time it counts for longer.
        rate.congested(after(9000));
        let up: Vec<u32> = (100..190).filter_map(|n| rate.decide(after(n * 100))).collect();
        assert_eq!(up, [1_500_000, 1_950_000]);
    }
}
