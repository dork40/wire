//! Wire: a limit for what is on its way. The estimate only follows a line that suddenly carries less after half a second and more,
//! and until then everything that is sent too much waits in the network, where a voice call next to it has to wait too. So no
//! more is sent than comes through within the shortest round trip and a little time, whatever the estimate says.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long packets may wait on the way, and for the viewer's next report.
const SLACK: Duration = Duration::from_millis(60);
/// Always allowed: some packets, or little would ever get through.
const ALWAYS: f64 = 4_800.0;
/// What came through is measured over this long, and its best counts for as long as BEST.
const MEASURE: Duration = Duration::from_millis(500);
const BEST: Duration = Duration::from_secs(5);
/// More than came through, so that it can become more.
const MORE: f64 = 1.15;
/// How long the shortest round trip counts. The way may have changed.
const SHORTEST: Duration = Duration::from_secs(20);
/// One packet goes out this often all the same: it brings the next report.
const ASK: Duration = Duration::from_millis(200);
/// A round trip longer than the shortest by this much means a queue, and by less than half of it that it is gone.
const BEHIND: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(crate) struct FlightLimit {
    /// Reports: when, and how many bytes they said were through.
    through: VecDeque<(Instant, usize)>,
    /// Falling bytes per second.
    best: VecDeque<(Instant, f64)>,
    /// Rising round trips.
    shortest: VecDeque<(Instant, Duration)>,
    sent: Option<Instant>,
    /// The last round trip is so much longer than the shortest that a queue has formed. It has to empty first.
    behind: bool,
}

impl FlightLimit {
    pub fn report(&mut self, now: Instant, bytes: usize, round_trip: Option<Duration>) {
        self.through.push_back((now, bytes));
        let old = |at: Instant, limit| now.saturating_duration_since(at) > limit;
        while self.through.front().is_some_and(|(at, _)| old(*at, MEASURE)) {
            self.through.pop_front();
        }
        let sum: usize = self.through.iter().map(|(_, bytes)| bytes).sum();
        let rate = sum as f64 / MEASURE.as_secs_f64();
        while self.best.back().is_some_and(|(_, known)| *known <= rate) {
            self.best.pop_back();
        }
        self.best.push_back((now, rate));
        while self.best.front().is_some_and(|(at, _)| old(*at, BEST)) {
            self.best.pop_front();
        }
        if let Some(time) = round_trip {
            while self.shortest.back().is_some_and(|(_, known)| *known >= time) {
                self.shortest.pop_back();
            }
            self.shortest.push_back((now, time));
            let queue = time.saturating_sub(self.shortest[0].1);
            let behind = queue > if self.behind { BEHIND / 2 } else { BEHIND };
            if behind && !self.behind {
                // What the line carried before says nothing any more.
                self.best.clear();
                self.best.push_back((now, rate));
            }
            self.behind = behind;
        }
        while self.shortest.len() > 1 && self.shortest.front().is_some_and(|(at, _)| old(*at, SHORTEST)) {
            self.shortest.pop_front();
        }
    }

    pub fn sent(&mut self, now: Instant) {
        self.sent = Some(now);
    }

    /// Bytes. Without reports of the viewer there is none.
    fn limit(&self, estimate: f64) -> Option<f64> {
        let (best, shortest) = (self.best.front()?.1, self.shortest.front()?.1);
        if self.behind {
            return Some(0.0);
        }
        Some((best * MORE).min(estimate / 8.0) * (shortest + SLACK).as_secs_f64() + ALWAYS)
    }

    /// Whether it does anything. Counting what is on its way is only worth it then.
    pub fn known(&self) -> bool {
        !self.best.is_empty() && !self.shortest.is_empty()
    }

    pub fn full(&self, in_flight: usize, estimate: f64) -> bool {
        self.limit(estimate).is_some_and(|limit| in_flight as f64 > limit)
    }

    /// Whether to wait now. `estimate` in bits per second.
    pub fn hold(&self, now: Instant, in_flight: usize, estimate: f64) -> bool {
        let asked = self.sent.is_some_and(|at| now.saturating_duration_since(at) < ASK);
        asked && self.full(in_flight, estimate)
    }
}

#[cfg(test)]
mod wire_test {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// A line that carries `rate(ms)` bytes per ms with an endless queue, and a sender that has always something to send at `send`
    /// bytes per ms, as the estimate says. Returns the longest time a packet waited, in ms, for how many ms the queue was
    /// longer than 400 ms, and what got through after `from`.
    fn run(limited: bool, send: usize, rate: impl Fn(u64) -> usize, from: u64) -> (u64, u64, usize) {
        let start = Instant::now();
        let mut limit = FlightLimit::default();
        let (mut queue, mut in_flight) = (VecDeque::new(), 0);
        let (mut on_the_way, mut room) = (VecDeque::new(), 0);
        let (mut longest, mut through, mut debt, mut late) = (0, 0, 0, 0);
        for ms in 0..20_000u64 {
            let now = start + MS * ms as u32;
            debt += send;
            while debt >= 1200 {
                debt -= 1200;
                if limited && limit.hold(now, in_flight, send as f64 * 8000.0) {
                    continue;
                }
                limit.sent(now);
                queue.push_back(ms);
                in_flight += 1200;
            }
            // What a voice packet would find now.
            late += u64::from(queue.front().is_some_and(|sent| ms - sent > 400));
            room = (room + rate(ms)).min(1200 + rate(ms));
            while room >= 1200 && let Some(sent) = queue.pop_front() {
                room -= 1200;
                longest = longest.max(ms - sent);
                through += if ms >= from { 1200 } else { 0 };
                on_the_way.push_back((ms + 60, sent));
            }
            if ms % 50 == 0 {
                let mut last = None;
                let mut bytes = 0;
                while on_the_way.front().is_some_and(|(at, _)| *at <= ms) {
                    last = on_the_way.pop_front();
                    bytes += 1200;
                }
                if let Some((_, sent)) = last {
                    in_flight -= bytes;
                    limit.report(now, bytes, Some(MS * (ms - sent) as u32));
                }
            }
        }
        (longest, late, through)
    }

    #[test]
    fn a_line_that_suddenly_carries_little_gets_no_queue_of_seconds() {
        // From 5 to 0.4 Mbit/s, while the estimate still says 3.
        let line = |ms| if ms < 5000 { 625 } else { 50 };
        assert!(run(false, 375, line, 0).0 > 10_000);
        let (longest, late, through) = run(true, 375, line, 10_000);
        assert!(longest < 1800 && late < 3000, "{longest} {late}");
        assert!(through > 450_000, "the line is still used: {through}");
    }

    #[test]
    fn a_good_line_is_hardly_held_back() {
        // Only at the very beginning, until something is known about it.
        let (all, limited) = (run(false, 2500, |_| 4000, 0).2, run(true, 2500, |_| 4000, 0).2);
        assert!(limited * 100 > all * 98, "{limited} of {all}");
        assert_eq!(run(true, 2500, |_| 4000, 1000).2, run(false, 2500, |_| 4000, 1000).2);
    }

    #[test]
    fn a_viewer_without_reports_is_never_held_back() {
        let limit = FlightLimit { sent: Some(Instant::now()), ..FlightLimit::default() };
        assert!(!limit.hold(Instant::now(), 10_000_000, 1e6));
    }
}
