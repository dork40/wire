//! Wire: probes on a mobile line. A cell sends in bursts, 5 to 40 ms apart. A probe of five packets in 15 ms arrives as one lump, which says
//! nothing, or on both sides of a pause, which looks like a line that carries a tenth of what it does. The original believes the latter at
//! once. After a short dip the estimate then stayed at a tenth of the line for as long as a share lasted.
use std::time::{Duration, Instant};

use crate::rtp_::{Bitrate, DataSize, TwccClusterId};

/// Longer than the pauses between bursts.
const LONGEST: Duration = Duration::from_millis(100);
/// But never more than this because of it: a call next to a share would have to wait behind it.
const MOST: DataSize = DataSize::bytes(15_000);
/// A result below the estimate counts when another probe within this time says so too.
const AGREE: Duration = Duration::from_secs(10);

/// How long to probe at `bitrate`, and at least for `shortest`.
pub fn duration(bitrate: Bitrate, shortest: Duration) -> Duration {
    (MOST / bitrate).min(LONGEST).max(shortest)
}

/// The last probe that found less than the estimate.
#[derive(Debug, Default)]
pub struct LowProbe(Option<(TwccClusterId, Bitrate, Instant)>);

impl LowProbe {
    /// What to believe of a probe's `result`: more than the estimate at once, less only from two probes, and then the better one.
    /// Whether there is a queue is seen without probes, so nothing is lost by waiting.
    pub fn believe(
        &mut self,
        cluster: TwccClusterId,
        result: Bitrate,
        estimate: Option<Bitrate>,
        now: Instant,
    ) -> Option<Bitrate> {
        if estimate.is_none_or(|estimate| result >= estimate) {
            self.0 = None;
            return Some(result);
        }
        match self.0 {
            // The same one again, with more of its packets.
            Some((known, _, at)) if known == cluster => {
                self.0 = Some((cluster, result, at));
                None
            }
            Some((_, before, at)) if now.saturating_duration_since(at) <= AGREE => {
                self.0 = Some((cluster, result, now));
                Some(result.max(before))
            }
            _ => {
                self.0 = Some((cluster, result, now));
                None
            }
        }
    }
}

#[cfg(test)]
mod wire_test {
    use super::*;

    #[test]
    fn probes_outlast_the_pauses_of_a_cell_but_stay_small() {
        let shortest = Duration::from_millis(15);
        let probe = |kbps| duration(Bitrate::kbps(kbps), shortest).as_millis();
        assert_eq!([probe(300), probe(1_000), probe(2_000), probe(20_000)], [100, 100, 60, 15]);
    }

    #[test]
    fn one_low_probe_is_not_believed_and_two_are() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let (a, b, c) = (TwccClusterId::from(1), TwccClusterId::from(2), TwccClusterId::from(3));
        let estimate = Some(Bitrate::kbps(1500));
        let low = Bitrate::kbps(400);
        let mut probe = LowProbe::default();
        assert_eq!(probe.believe(a, Bitrate::kbps(3000), estimate, start), Some(Bitrate::kbps(3000)));
        assert_eq!(probe.believe(b, low, estimate, start), None);
        assert_eq!(probe.believe(b, low, estimate, start), None, "the same probe, more packets");
        assert_eq!(probe.believe(c, Bitrate::kbps(900), estimate, after(3)), Some(Bitrate::kbps(900)), "the better of two");
        assert_eq!(probe.believe(a, low, estimate, after(20)), None, "long ago");
        assert_eq!(probe.believe(b, Bitrate::kbps(1600), estimate, after(21)), Some(Bitrate::kbps(1600)));
        assert_eq!(probe.believe(c, low, estimate, after(22)), None, "a good one in between");
    }
}
