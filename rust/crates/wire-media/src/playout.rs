//! Decides when a picture is shown. The network delivers pictures in clumps, above all after a lost packet was
//! repeated. Shown at once, several fall into one screen refresh and only the last is seen, after a pause.
//! So each one is held until most pictures of the last seconds would have made it.
use std::collections::VecDeque;

const MEMORY: i64 = 2_000_000;
/// Share of pictures that should arrive in time, in percent. The rest is shown as soon as it is there.
const IN_TIME: usize = 95;
/// More delay than this disturbs more than a stutter.
const LONGEST_WAIT: i64 = 60_000;

#[derive(Default)]
pub struct Playout {
    /// When it arrived, and how long after it was taken. The clocks differ, so only differences count.
    delays: VecDeque<(i64, i64)>,
}

impl Playout {
    /// When to show a picture that was taken at `taken` and is ready at `now`. All in microseconds.
    pub fn due(&mut self, taken: i64, now: i64) -> i64 {
        let delay = now - taken;
        self.delays.push_back((now, delay));
        while self.delays.front().is_some_and(|(at, _)| *at < now - MEMORY) {
            self.delays.pop_front();
        }
        let mut sorted: Vec<i64> = self.delays.iter().map(|(_, delay)| *delay).collect();
        sorted.sort_unstable();
        let wanted = sorted[(sorted.len() - 1) * IN_TIME / 100].min(sorted[0] + LONGEST_WAIT);
        (taken + wanted).max(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: i64 = 16_667;

    #[test]
    fn steady_pictures_are_not_held_back() {
        let mut playout = Playout::default();
        for i in 0..200 {
            let now = 1_000_000 + i * FRAME;
            assert_eq!(playout.due(i * FRAME, now), now);
        }
    }

    #[test]
    fn clumps_are_spread_out_again() {
        let mut playout = Playout::default();
        let mut shown = Vec::new();
        for i in 0..300 {
            // Every tenth picture is 40 ms late and holds up the next two.
            let late = match i % 10 {
                0 => 40_000,
                1 => 40_000 - FRAME,
                2 => 40_000 - 2 * FRAME,
                _ => 0,
            };
            shown.push(playout.due(i * FRAME, i * FRAME + late));
        }
        let gaps = shown[150..].windows(2).map(|pair| pair[1] - pair[0]);
        assert!(gaps.clone().all(|gap| gap == FRAME), "{:?}", gaps.collect::<Vec<_>>());
    }

    #[test]
    fn a_long_interruption_does_not_become_a_long_delay() {
        let mut playout = Playout::default();
        for i in 0..100 {
            playout.due(i * FRAME, i * FRAME);
        }
        for i in 100..130 {
            playout.due(i * FRAME, i * FRAME + 500_000);
        }
        let now = 130 * FRAME;
        assert!(playout.due(130 * FRAME, now) <= now + LONGEST_WAIT);
    }
}
