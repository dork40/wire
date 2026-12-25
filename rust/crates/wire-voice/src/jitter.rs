//! Holds packets back just long enough that they can be played evenly, and says what to do about missing ones.
//! The same rules as in the Python client.
use std::collections::{BTreeMap, VecDeque};

use crate::FRAME_MS;
use crate::packet::{END, Packet};

/// Frames.
const LONGEST: usize = 10;
const ROOM: usize = 24;
const MEMORY_MS: f64 = 4000.0;
const MOST_DELAYS: usize = 1000;
/// Opus sends this little when it only describes the background noise, and then mostly nothing.
const NOISE_ONLY: usize = 2;

/// What to play for the next 20 ms.
#[derive(Debug, PartialEq)]
pub enum Play {
    Opus(Vec<u8>),
    /// The frame is missing, but this packet, the one after it, has a coarse copy.
    Repair(Vec<u8>),
    Conceal,
    Silence,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub received: u64,
    pub lost: u64,
    pub late: u64,
    pub repaired: u64,
    pub concealed: u64,
    pub dropped: u64,
}

#[derive(Default)]
pub struct Jitter {
    packets: BTreeMap<i64, Vec<u8>>,
    /// The frame to play next, while playing.
    next: Option<i64>,
    /// Ticks the first packet has waited.
    waited: usize,
    /// Frames missing in a row.
    missing: usize,
    too_deep: usize,
    background: bool,
    ended: bool,
    highest: Option<u16>,
    /// Arrival, and arrival minus time of sending. The clocks differ, so only differences count.
    delays: VecDeque<(f64, f64)>,
    last_delay: Option<f64>,
    jitter: f64,
    target: usize,
    counts: Counts,
}

impl Jitter {
    /// `now` in milliseconds.
    pub fn push(&mut self, packet: Packet, now: f64) {
        let Packet { number, time, flags, opus } = packet;
        let ahead = self.highest.map_or(1, |highest| number.wrapping_sub(highest) as i16);
        match ahead {
            0 => return,
            2.. => self.counts.lost += ahead as u64 - 1,
            // It was taken for lost.
            ..0 => self.counts.lost = self.counts.lost.saturating_sub(1),
            1 => {}
        }
        if ahead > 0 {
            self.highest = Some(number);
        }
        self.counts.received += 1;
        let time = i64::from(time);
        self.measure(time, now);
        self.ended = flags & END != 0;
        if opus.is_empty() {
            return;
        }
        if let Some(next) = self.next {
            if self.background && time != next {
                // The first one after a pause. Our clock has gone on meanwhile; begin anew here.
                self.next = None;
                self.packets.retain(|at, _| *at >= time);
            } else if time < next {
                self.counts.late += 1;
                return;
            }
        }
        self.packets.insert(time, opus);
        while self.packets.len() > ROOM {
            self.packets.pop_first();
            self.counts.dropped += 1;
        }
    }

    fn measure(&mut self, time: i64, now: f64) {
        let delay = now - time as f64 * FRAME_MS;
        if let Some(last) = self.last_delay {
            // RFC 3550.
            self.jitter += ((delay - last).abs() - self.jitter) / 16.0;
        }
        self.last_delay = Some(delay);
        // Only the last seconds: the clocks of two sound cards drift apart.
        self.delays.push_back((now, delay));
        // More than that arrives only from somebody who wants to keep us busy.
        while self.delays.len() > MOST_DELAYS || self.delays.front().is_some_and(|(at, _)| now - at > MEMORY_MS) {
            self.delays.pop_front();
        }
        if self.delays.len() < 5 {
            return;
        }
        let mut sorted: Vec<f64> = self.delays.iter().map(|(_, delay)| *delay).collect();
        sorted.sort_by(f64::total_cmp);
        let spread = sorted[(sorted.len() - 1) * 97 / 100] - sorted[0];
        // A late packet is worse than 20 ms more delay, so an uneven path gets one frame to spare.
        let spare = usize::from(spread > 15.0);
        self.target = (1 + spare + ((spread - 4.0).max(0.0) / FRAME_MS).ceil() as usize).min(LONGEST);
    }

    /// Call it every 20 ms.
    pub fn pop(&mut self) -> Play {
        let Some(mut next) = self.next.or_else(|| self.begin()) else { return Play::Silence };
        // Too much waits: after a stall, or because their clock is faster. One frame less per tick is hardly heard.
        let target = self.target();
        self.too_deep = if self.packets.len() > target { self.too_deep + 1 } else { 0 };
        if (self.packets.len() > target + 4 || self.too_deep >= 25)
            && let Some((oldest, _)) = self.packets.pop_first()
        {
            self.too_deep = 0;
            self.counts.dropped += 1;
            next = next.max(oldest + 1);
        }
        // Their clock has jumped. Nobody waits minutes for the frames in between.
        if let Some((first, _)) = self.packets.first_key_value()
            && *first > next + ROOM as i64
        {
            next = *first;
        }
        self.next = Some(next + 1);
        if let Some(opus) = self.packets.remove(&next) {
            self.missing = 0;
            self.background = opus.len() <= NOISE_ONLY;
            return Play::Opus(opus);
        }
        self.missing += 1;
        if self.packets.is_empty() {
            if self.ended || self.missing > LONGEST {
                self.next = None;
                return Play::Silence;
            }
            if !self.background {
                // Nothing newer is here, so it is late and not lost. Wait for it: from now on there is one frame more.
                self.next = Some(next);
                self.counts.concealed += 1;
            }
            return Play::Conceal;
        }
        if let Some(following) = self.packets.get(&(next + 1)) {
            self.counts.repaired += 1;
            return Play::Repair(following.clone());
        }
        self.counts.concealed += 1;
        Play::Conceal
    }

    /// Starts when enough is there, or when the first one has waited as long: a single word is played as well.
    fn begin(&mut self) -> Option<i64> {
        let (Some((first, _)), Some((last, _))) = (self.packets.first_key_value(), self.packets.last_key_value())
        else {
            self.waited = 0;
            return None;
        };
        let first = *first;
        self.waited += 1;
        if ((last - first) as usize).saturating_add(self.waited) < self.target() {
            return None;
        }
        (self.waited, self.missing) = (0, 0);
        self.next = Some(first);
        self.next
    }

    pub fn target(&self) -> usize {
        self.target.max(1)
    }

    pub fn jitter_ms(&self) -> f64 {
        self.jitter
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    pub fn loss_percent(&self) -> f64 {
        let expected = self.counts.received + self.counts.lost;
        if expected == 0 { 0.0 } else { 100.0 * self.counts.lost as f64 / expected as f64 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::SPEECH;

    fn packet(number: u32) -> Packet {
        Packet { number: number as u16, time: number, flags: SPEECH, opus: number.to_be_bytes().to_vec() }
    }

    /// Sends 20 ms packets with these delays (`None` is lost) and plays every 20 ms. Returns what was played.
    fn run(count: u32, delay: impl Fn(u32) -> Option<f64>) -> (Vec<Play>, Jitter) {
        let mut arrivals: Vec<(f64, u32)> =
            (0..count).filter_map(|n| Some((f64::from(n) * 20.0 + delay(n)?, n))).collect();
        arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut jitter, mut played, mut arrivals) = (Jitter::default(), Vec::new(), arrivals.into_iter().peekable());
        for tick in 0..count + 30 {
            let now = f64::from(tick) * 20.0 + 10.0;
            while let Some((at, number)) = arrivals.next_if(|(at, _)| *at <= now) {
                jitter.push(packet(number), at);
            }
            played.push(jitter.pop());
        }
        (played, jitter)
    }

    fn opus(played: &[Play]) -> Vec<u32> {
        let number = |play: &Play| match play {
            Play::Opus(data) => Some(u32::from_be_bytes(data[..].try_into().unwrap())),
            _ => None,
        };
        played.iter().filter_map(number).collect()
    }

    #[test]
    fn an_even_path_plays_everything_with_one_frame_of_delay() {
        let (played, jitter) = run(200, |_| Some(3.0));
        assert_eq!(opus(&played), (0..200).collect::<Vec<_>>());
        assert!(played[..200].iter().all(|play| matches!(play, Play::Opus(_))), "no gap before the end");
        assert_eq!(jitter.target(), 1);
    }

    #[test]
    fn an_uneven_path_gets_more_delay_and_then_no_gaps() {
        let (played, jitter) = run(500, |n| Some(5.0 + f64::from(n * 7919 % 61)));
        assert!((3..=6).contains(&jitter.target()), "{}", jitter.target());
        let later = &played[250..490];
        let gaps = later.iter().filter(|play| !matches!(play, Play::Opus(_))).count();
        assert!(gaps <= 2, "{gaps} gaps, {:?}", jitter.counts());
    }

    #[test]
    fn a_lost_packet_is_repaired_from_the_next_one() {
        let (played, jitter) = run(200, |n| (n % 20 != 7).then(|| 5.0 + f64::from(n * 31 % 40)));
        assert!(jitter.counts().repaired >= 7, "{:?}", jitter.counts());
        assert!((4.0..6.0).contains(&jitter.loss_percent()), "{}", jitter.loss_percent());
        let order = opus(&played);
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "in order and never twice");
    }

    #[test]
    fn after_a_stall_the_delay_comes_back_down() {
        // Half a second of nothing, then all at once.
        let (_, mut jitter) = run(500, |n| Some(if (100..125).contains(&n) { f64::from(125 - n) * 20.0 } else { 5.0 }));
        assert!(jitter.counts().dropped > 0);
        assert_eq!(jitter.target(), 1);
        assert_eq!(jitter.pop(), Play::Silence);
    }

    #[test]
    fn a_pause_is_silence_and_not_loss() {
        let mut jitter = Jitter::default();
        for number in 0..10 {
            jitter.push(packet(number), f64::from(number) * 20.0);
            jitter.pop();
        }
        jitter.push(Packet { number: 10, time: 10, flags: END, opus: Vec::new() }, 200.0);
        assert!((0..100).all(|_| jitter.pop() == Play::Silence));
        // They speak again two seconds later.
        jitter.push(Packet { number: 11, ..packet(110) }, 2200.0);
        assert_eq!(opus(&[jitter.pop()]), [110]);
        assert_eq!((jitter.counts().lost, jitter.counts().concealed), (0, 0));
    }

    #[test]
    fn duplicates_and_hostile_numbers_do_no_harm() {
        let mut jitter = Jitter::default();
        jitter.push(packet(1), 0.0);
        jitter.push(packet(1), 0.0);
        assert_eq!(jitter.counts().received, 1);
        for number in 2..2000_u32 {
            let time = number.wrapping_mul(2_654_435_761);
            jitter.push(Packet { number: time as u16, time, flags: 0xff, opus: vec![0; 5] }, 0.0);
            jitter.pop();
            assert!(jitter.packets.len() <= ROOM);
        }
        // The numbers of a real call follow after that.
        let mut heard = 0;
        for number in 70_000..70_200_u32 {
            jitter.push(packet(number), f64::from(number) * 20.0);
            heard += usize::from(matches!(jitter.pop(), Play::Opus(_)));
        }
        assert!(heard > 150, "{heard}");
    }
}
