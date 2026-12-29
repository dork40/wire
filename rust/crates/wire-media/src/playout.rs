//! Decides when a picture is shown. The network delivers pictures in clumps, above all after a lost packet was
//! repeated. Shown at once, several fall into one screen refresh and only the last is seen, after a pause.
//! So each one is held until most pictures of the last seconds would have made it.
use std::collections::VecDeque;

const MEMORY: i64 = 2_000_000;
/// Share of pictures that should arrive in time, in percent. The rest is shown as soon as it is there.
const IN_TIME: usize = 95;
/// More delay than this disturbs more than a stutter.
const LONGEST_WAIT: i64 = 60_000;
/// A picture this much behind its time is still better than none.
const LATE: i64 = 12_000;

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

/// Pictures waiting for their time.
pub struct Queue<T> {
    playout: Playout,
    /// When to show it, its number, the picture.
    waiting: VecDeque<(i64, u64, T)>,
    /// Not before this time, whatever is due.
    next_at: i64,
    count: u64,
    replaced: usize,
}

impl<T> Default for Queue<T> {
    fn default() -> Queue<T> {
        Queue { playout: Playout::default(), waiting: VecDeque::new(), next_at: 0, count: 0, replaced: 0 }
    }
}

impl<T> Queue<T> {
    /// The number the next picture gets.
    pub fn next_number(&self) -> u64 {
        self.count
    }

    pub fn add(&mut self, taken: i64, now: i64, picture: T) {
        self.waiting.push_back((self.playout.due(taken, now), self.count, picture));
        self.count += 1;
    }

    /// The picture to show now. `refresh` is the time between two refreshes of the monitor: two pictures within
    /// one would cost one of them. Waiting for the compositor to be ready is no use here: it reports that only
    /// after the GPU has finished the last picture, and falls behind.
    pub fn take(&mut self, now: i64, refresh: i64) -> Option<(u64, T)> {
        // Of several that are due only the newest is worth showing, unless the monitor is so fast that the next one can
        // follow and still is hardly late.
        while self.waiting.get(1).is_some_and(|(due, ..)| *due <= now && now + refresh - *due > LATE) {
            self.waiting.pop_front();
            self.replaced += 1;
        }
        if self.next_at.max(self.waiting.front()?.0) > now {
            return None;
        }
        self.next_at = now + refresh;
        self.waiting.pop_front().map(|(_, number, picture)| (number, picture))
    }

    /// Pictures that were left out because a newer one was due as well.
    pub fn replaced(&self) -> usize {
        self.replaced
    }

    /// Microseconds until `take` has something.
    pub fn due(&self, now: i64) -> Option<i64> {
        Some((self.waiting.front()?.0.max(self.next_at) - now).max(0))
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
    fn of_several_due_pictures_the_newest_is_shown_and_not_two_per_refresh() {
        let mut queue = Queue::default();
        assert_eq!((queue.take(0, 10), queue.due(0)), (None, None));
        queue.add(1000, 2000, "a");
        queue.add(1100, 2100, "b");
        assert_eq!((queue.take(2100, 16_000), queue.replaced()), (Some((1, "b")), 1));
        queue.add(1200, 2200, "c");
        assert_eq!((queue.take(2200, 16_000), queue.due(2200)), (None, Some(15_900)));
        assert_eq!(queue.take(18_100, 16_000), Some((2, "c")));
    }

    #[test]
    fn a_fast_monitor_shows_late_pictures_one_after_the_other() {
        // Two due pictures, the newer one since 3 ms.
        let shown = |refresh| {
            let mut queue = Queue::default();
            queue.add(0, 0, "a");
            queue.add(0, 0, "b");
            queue.waiting[0].0 = 1000;
            queue.waiting[1].0 = 17_000;
            let first = queue.take(20_000, refresh).map(|(_, picture)| picture);
            (first, queue.take(20_000 + refresh, refresh).map(|(_, picture)| picture))
        };
        assert_eq!(shown(6060), (Some("a"), Some("b")), "165 Hz has room for both");
        assert_eq!(shown(16_667), (Some("b"), None), "60 Hz would stay behind");
        let mut queue = Queue::default();
        (0..10).for_each(|number| queue.add(0, 0, number));
        assert_eq!(queue.take(50_000, 6060), Some((9, 9)), "after a real interruption only the newest");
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
