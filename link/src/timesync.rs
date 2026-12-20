//! P4 <-> C6 clock correlation (#779): an NTP-style exchange on the control channel, integer arithmetic only.
//!
//! The P4 sends `TIME_REQ { t1 }` (its microsecond clock, `t1`), the C6 answers `TIME { t1, t2, gen }` (the echo, its
//! own microsecond clock when it answered, and its boot generation), and the P4 notes its clock `t3` on receipt. With
//! the path delay assumed symmetric the C6 clock is ahead of the P4's by `offset = t2 - (t1 + (t3 - t1) / 2)`, and
//! the answer is only good to `uncertainty = (t3 - t1) / 2` either way. [`TimeSync`] keeps the few best samples of
//! the current C6 generation, schedules the probes and maps a C6 timestamp to P4 time with its uncertainty. A new
//! generation (the C6 restarted: its clock started again from 0) drops every sample, so a line from the old
//! generation is never mapped with the new offset.
//!
//! Clocks are microseconds since each chip's own reset; both fit i64 for any run of the badge, and a sample whose
//! values do not (or whose `t3` is before `t1`) is refused rather than wrapped.

/// Samples kept per generation; the one with the smallest uncertainty wins.
pub const KEEP: usize = 4;
/// Idle gap between probes once a sample exists (µs): the issue's "low rate, e.g. 10 s".
pub const PERIOD_US: u64 = 10_000_000;
/// Gap between probes while no sample exists yet (link-up, after a C6 restart), and the longest an answer is awaited.
pub const RETRY_US: u64 = 1_000_000;

/// One completed exchange.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sample {
    /// C6 clock minus P4 clock at the same instant, in µs (positive: the C6 has been up longer).
    pub offset_us: i64,
    /// Half the round trip: the offset is exact to within this much.
    pub uncertainty_us: u64,
    /// When it was taken (the P4's `t3`), for ageing.
    pub at_us: u64,
}

/// Why an exchange gave no sample.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    /// No request is outstanding, or the echoed `t1` is not the outstanding one (a late answer to an older probe).
    Stale,
    /// `t3` is before `t1` (the P4's clock stepped back), or a value does not fit a signed 64-bit offset.
    BadTimes,
    /// Generation 0 is never a live generation.
    BadGeneration,
}

/// The offset and uncertainty of one exchange; `None` when `t3 < t1` or a value is beyond i64.
pub fn estimate(t1: u64, t2: u64, t3: u64) -> Option<(i64, u64)> {
    let rtt = t3.checked_sub(t1)?;
    let mid = t1.checked_add(rtt / 2)?;
    let (a, b) = (i64::try_from(t2).ok()?, i64::try_from(mid).ok()?);
    Some((a.checked_sub(b)?, rtt / 2))
}

/// Probe scheduling, the answers and the best-sample choice for one link.
#[derive(Clone, Copy, Debug)]
pub struct TimeSync {
    gen_no: u32,
    samples: [Option<Sample>; KEEP],
    next: usize,
    /// The `t1` of the request awaiting an answer, and when it was sent.
    pending: Option<u64>,
    /// When the last probe went out (any outcome); None before the first.
    last_probe: Option<u64>,
}

impl Default for TimeSync {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeSync {
    pub const fn new() -> Self {
        Self { gen_no: 0, samples: [None; KEEP], next: 0, pending: None, last_probe: None }
    }

    /// The link came up (or came back): forget everything, probe at once.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// The C6 generation the held samples belong to (0 before the first answer).
    pub const fn generation(&self) -> u32 {
        self.gen_no
    }

    /// Whether a request should go out at `now_us` (the P4's clock). A probe that got no answer is repeated after
    /// `RETRY_US`; once a sample exists the rate drops to `PERIOD_US`.
    pub fn due(&self, now_us: u64) -> bool {
        let gap = if self.best().is_some() && self.pending.is_none() { PERIOD_US } else { RETRY_US };
        match self.last_probe {
            None => true,
            Some(at) => now_us.saturating_sub(at) >= gap,
        }
    }

    /// A request carrying `t1` (= `now_us`) is being sent: remember it for the echo check.
    pub fn sent(&mut self, t1: u64) {
        self.pending = Some(t1);
        self.last_probe = Some(t1);
    }

    /// The answer arrived at `t3`. A generation that differs from the held one starts over: the old samples are
    /// dropped before this one is kept.
    pub fn on_time(&mut self, t1: u64, t2: u64, gen_no: u32, t3: u64) -> Result<Sample, Reject> {
        if gen_no == 0 {
            return Err(Reject::BadGeneration);
        }
        if self.pending != Some(t1) {
            return Err(Reject::Stale);
        }
        let (offset_us, uncertainty_us) = estimate(t1, t2, t3).ok_or(Reject::BadTimes)?;
        self.pending = None;
        if gen_no != self.gen_no {
            self.samples = [None; KEEP];
            self.next = 0;
            self.gen_no = gen_no;
        }
        let s = Sample { offset_us, uncertainty_us, at_us: t3 };
        if let Some(slot) = self.samples.get_mut(self.next) {
            *slot = Some(s);
        }
        self.next = self.next.wrapping_add(1) % KEEP;
        Ok(s)
    }

    /// The sample with the smallest uncertainty (the newest of equals).
    pub fn best(&self) -> Option<Sample> {
        let mut best: Option<Sample> = None;
        for s in self.samples.iter().flatten() {
            let better = match best {
                None => true,
                Some(b) => {
                    s.uncertainty_us < b.uncertainty_us || (s.uncertainty_us == b.uncertainty_us && s.at_us >= b.at_us)
                }
            };
            if better {
                best = Some(*s);
            }
        }
        best
    }

    /// A C6 timestamp of generation `gen` as P4 time, with the uncertainty; `None` when not synchronised (no sample
    /// yet, a different generation, or a time before the P4's own zero).
    pub fn to_p4(&self, c6_us: u64, gen_no: u32) -> Option<(u64, u64)> {
        if gen_no != self.gen_no {
            return None;
        }
        let s = self.best()?;
        let t = i64::try_from(c6_us).ok()?.checked_sub(s.offset_us)?;
        Some((u64::try_from(t).ok()?, s.uncertainty_us))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A C6 clock `skew` ahead of the P4's, a path of `fwd` µs out and `back` µs home, a request sent at `t1`.
    fn exchange(t1: u64, skew: i64, fwd: u64, back: u64) -> (u64, u64, u64) {
        let t2 = u64::try_from(i64::try_from(t1 + fwd).unwrap() + skew).unwrap();
        (t1, t2, t1 + fwd + back)
    }

    #[test]
    fn symmetric_delay_is_exact() {
        let (t1, t2, t3) = exchange(1_000, 5_000, 100, 100);
        assert_eq!(estimate(t1, t2, t3), Some((5_000, 100)));
    }

    #[test]
    fn asymmetric_delay_errs_by_less_than_the_uncertainty() {
        let (t1, t2, t3) = exchange(1_000, 5_000, 50, 250);
        let (off, unc) = estimate(t1, t2, t3).unwrap();
        assert_eq!(unc, 150);
        assert!(off.abs_diff(5_000) <= unc, "{off}");
        assert_eq!(off, 4_900);
    }

    #[test]
    fn a_c6_behind_the_p4_has_a_negative_offset() {
        let (t1, t2, t3) = exchange(9_000_000, -4_000_000, 300, 300);
        assert_eq!(estimate(t1, t2, t3), Some((-4_000_000, 300)));
    }

    #[test]
    fn impossible_times_are_refused_not_wrapped() {
        assert_eq!(estimate(100, 50, 99), None, "t3 before t1");
        assert_eq!(estimate(0, u64::MAX, 10), None, "t2 beyond i64");
        assert_eq!(estimate(0, 0, 0), Some((0, 0)));
    }

    fn probe(ts: &mut TimeSync, t1: u64, skew: i64, fwd: u64, back: u64, gen_no: u32) -> Result<Sample, Reject> {
        ts.sent(t1);
        let (t1, t2, t3) = exchange(t1, skew, fwd, back);
        ts.on_time(t1, t2, gen_no, t3)
    }

    #[test]
    fn the_best_of_the_last_samples_wins_and_the_newest_of_equals() {
        let mut ts = TimeSync::new();
        probe(&mut ts, 1_000_000, 700, 400, 400, 7).unwrap();
        probe(&mut ts, 2_000_000, 700, 30, 30, 7).unwrap();
        probe(&mut ts, 3_000_000, 700, 500, 500, 7).unwrap();
        let best = ts.best().unwrap();
        assert_eq!((best.uncertainty_us, best.offset_us), (30, 700));
        probe(&mut ts, 4_000_000, 701, 30, 30, 7).unwrap();
        assert_eq!(ts.best().unwrap().offset_us, 701, "equal uncertainty: the newer sample");
    }

    #[test]
    fn only_the_last_few_samples_are_kept() {
        let mut ts = TimeSync::new();
        probe(&mut ts, 1_000_000, 0, 5, 5, 1).unwrap(); // the tightest, but it ages out
        for i in 0..KEEP as u64 {
            probe(&mut ts, 2_000_000 + i * 1_000_000, 0, 100, 100, 1).unwrap();
        }
        assert_eq!(ts.best().unwrap().uncertainty_us, 100);
    }

    #[test]
    fn a_new_generation_drops_every_sample() {
        let mut ts = TimeSync::new();
        probe(&mut ts, 1_000_000, 5_000_000, 10, 10, 3).unwrap();
        assert_eq!(ts.to_p4(6_000_000, 3), Some((1_000_000, 10)));
        // the C6 restarted: its clock starts again, the generation changes
        probe(&mut ts, 20_000_000, -19_000_000, 400, 400, 4).unwrap();
        assert_eq!(ts.generation(), 4);
        let best = ts.best().unwrap();
        assert_eq!((best.offset_us, best.uncertainty_us), (-19_000_000, 400), "not the old, tighter sample");
        assert_eq!(ts.to_p4(6_000_000, 3), None, "a line of the old generation is not mapped with the new offset");
        assert_eq!(ts.to_p4(1_000_000, 4), Some((20_000_000, 400)));
    }

    #[test]
    fn unsynchronised_until_an_answer_and_after_reset() {
        let mut ts = TimeSync::new();
        assert_eq!(ts.to_p4(5, 1), None);
        probe(&mut ts, 1_000, 0, 1, 1, 1).unwrap();
        assert!(ts.to_p4(5, 1).is_some());
        ts.reset();
        assert_eq!((ts.to_p4(5, 1), ts.generation()), (None, 0));
        assert!(ts.due(0), "a fresh link probes at once");
    }

    #[test]
    fn a_stale_or_foreign_answer_is_refused() {
        let mut ts = TimeSync::new();
        assert_eq!(ts.on_time(1, 2, 1, 3), Err(Reject::Stale), "nothing outstanding");
        ts.sent(1_000);
        assert_eq!(ts.on_time(999, 2_000, 1, 1_100), Err(Reject::Stale), "an echo of another request");
        assert_eq!(ts.on_time(1_000, 2_000, 0, 1_100), Err(Reject::BadGeneration));
        assert_eq!(ts.on_time(1_000, 2_000, 1, 900), Err(Reject::BadTimes), "t3 before t1");
        assert!(ts.on_time(1_000, 2_000, 1, 1_100).is_ok(), "the refusals did not consume the request");
        assert_eq!(ts.on_time(1_000, 2_000, 1, 1_100), Err(Reject::Stale), "an answer counts once");
    }

    #[test]
    fn probes_go_out_at_link_up_then_slowly() {
        let mut ts = TimeSync::new();
        assert!(ts.due(0));
        ts.sent(0);
        assert!(!ts.due(RETRY_US - 1), "an answer is awaited");
        assert!(ts.due(RETRY_US), "no answer: try again");
        ts.sent(RETRY_US);
        ts.on_time(RETRY_US, 5, 1, RETRY_US + 20).unwrap();
        assert!(!ts.due(RETRY_US + PERIOD_US - 1));
        assert!(ts.due(RETRY_US + PERIOD_US));
    }
}
