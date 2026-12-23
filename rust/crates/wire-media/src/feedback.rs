//! What the sender can tell about the other end from what comes back anyway: requests for keyframes and the round trip time. On
//! a weak mobile line pictures leave here in time and then wait for seconds in a queue of the network, where nobody sees it.
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Requests further apart belong to different troubles.
const SAME: Duration = Duration::from_secs(1);
/// A viewer who goes on asking for so long did not get the keyframe that was sent.
const IN_VAIN: Duration = Duration::from_millis(800);
const TIMES: u32 = 4;
/// Longer than the best round trip by this much: the difference is a queue.
const QUEUE: Duration = Duration::from_millis(600);
/// A lower bitrate needs a moment to show, on top of a round trip.
const PAUSE: Duration = Duration::from_millis(800);

/// For people, since the viewer was connected.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Far {
    /// How often the picture stood still there until a new keyframe arrived, and the longest time.
    pub waits: u32,
    pub longest_wait: Duration,
    /// How much later than usual pictures arrive now, and at worst.
    pub late: Duration,
    pub latest: Duration,
}

struct Asking {
    first: Instant,
    last: Instant,
    times: u32,
    /// Waiting for the very first picture is no standstill.
    beginning: bool,
}

#[derive(Default)]
pub struct Feedback {
    asking: Option<Asking>,
    connected: Option<Instant>,
    best: Option<Duration>,
    /// The last one, and when it came.
    round_trip: Option<(Duration, Instant)>,
    slowed: Option<Instant>,
    far: Arc<Mutex<Far>>,
}

impl Feedback {
    pub fn far(&self) -> Arc<Mutex<Far>> {
        self.far.clone()
    }

    pub fn connected(&mut self, now: Instant) {
        self.connected = Some(now);
    }

    fn tell(&self, change: impl FnOnce(&mut Far)) {
        change(&mut self.far.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// The viewer asked for a keyframe.
    pub fn asked(&mut self, now: Instant) {
        let new = self.asking.as_ref().is_none_or(|asking| now.saturating_duration_since(asking.last) > SAME);
        if new {
            let beginning = self.connected.is_none_or(|at| now.saturating_duration_since(at) < SAME);
            self.asking = Some(Asking { first: now, last: now, times: 0, beginning });
        }
        let Some(asking) = &mut self.asking else { return };
        (asking.last, asking.times) = (now, asking.times + 1);
        let (times, waited) = (asking.times, now.saturating_duration_since(asking.first));
        if !asking.beginning && times > 1 {
            self.tell(|far| {
                far.waits += u32::from(times == 2);
                far.longest_wait = far.longest_wait.max(waited);
            });
        }
    }

    pub fn round_trip(&mut self, time: Duration, now: Instant) {
        if self.round_trip.is_some_and(|(old, _)| old == time) {
            return; // No news.
        }
        self.round_trip = Some((time, now));
        let best = *self.best.insert(self.best.map_or(time, |best| best.min(time)));
        self.tell(|far| {
            far.late = time - best;
            far.latest = far.latest.max(far.late);
        });
    }

    /// Less has to be sent, whatever the estimate says. True once, then not until that can have had an effect.
    pub fn jammed(&mut self, now: Instant) -> bool {
        let since = |at: Instant| now.saturating_duration_since(at);
        let (time, measured) = self.round_trip.unwrap_or((Duration::ZERO, now));
        let effect = PAUSE + time.min(Duration::from_secs(3));
        if self.slowed.is_some_and(|at| since(at) < effect) {
            return false;
        }
        let in_vain = self.asking.as_ref().is_some_and(|asking| {
            let began = self.slowed.map_or(asking.first, |at| asking.first.max(at));
            asking.times >= TIMES && since(asking.last) < SAME / 2 && since(began) >= IN_VAIN
        });
        // Measured after the last change.
        let news = self.slowed.is_none_or(|at| measured > at + time);
        let queue = news && self.best.is_some_and(|best| time.saturating_sub(best) >= QUEUE);
        if in_vain || queue {
            self.slowed = Some(now);
        }
        in_vain || queue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn a_lost_picture_is_no_jam_but_asking_in_vain_is() {
        let start = Instant::now();
        let mut feedback = Feedback::default();
        feedback.connected(start);
        // Two or three requests until the keyframe is there: seen every few seconds on a line with loss.
        for second in 2..20 {
            for request in 0..3 {
                let now = start + ms(second * 2000 + request * 140);
                feedback.asked(now);
                assert!(!feedback.jammed(now));
            }
        }
        let far = *feedback.far().lock().unwrap();
        assert_eq!((far.waits, far.longest_wait), (18, ms(280)));
        let jams: Vec<u64> = (0..24)
            .map(|n| n * 140)
            .filter(|at| {
                let now = start + ms(60_000 + at);
                feedback.asked(now);
                feedback.jammed(now)
            })
            .collect();
        assert_eq!(jams, [840, 1680, 2520], "again only when the first time was not enough");
        assert_eq!(feedback.far().lock().unwrap().longest_wait, ms(23 * 140));
    }

    #[test]
    fn a_queue_in_the_network_shows_in_the_round_trip() {
        let start = Instant::now();
        let mut feedback = Feedback::default();
        feedback.connected(start);
        for (at, time, jam) in [
            (0, 90, false),
            (200, 120, false),
            (400, 500, false),
            (600, 800, true),
            (800, 1200, false),
            (1000, 1500, false),
            // Measured while the change was still on its way.
            (2000, 1600, false),
            (4500, 1400, true),
            (9000, 300, false),
        ] {
            let now = start + ms(at);
            feedback.round_trip(ms(time), now);
            assert_eq!(feedback.jammed(now), jam, "{at} ms: {time}");
        }
        let far = *feedback.far().lock().unwrap();
        assert_eq!((far.late, far.latest, far.waits), (ms(210), ms(1510), 0));
    }

    #[test]
    fn a_slow_beginning_is_a_jam_and_no_standstill() {
        let start = Instant::now();
        let mut feedback = Feedback::default();
        feedback.connected(start);
        let jam = (0..10).map(|n| start + ms(100 + n * 140)).find(|now| {
            feedback.asked(*now);
            feedback.jammed(*now)
        });
        assert_eq!(jam, Some(start + ms(940)));
        assert_eq!(feedback.far().lock().unwrap().waits, 0);
    }

    #[test]
    fn far_away_is_not_jammed() {
        let start = Instant::now();
        let mut feedback = Feedback::default();
        for n in 0..50 {
            feedback.round_trip(ms(700 + n % 7 * 20), start + ms(n * 200));
            assert!(!feedback.jammed(start + ms(n * 200)));
        }
    }
}
