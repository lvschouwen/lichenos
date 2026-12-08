//! The scan-out health watch after bring-up (review-684 L9): core 0 samples the engine every `PERIOD_US` from its serve
//! loop. A dead scan-out (channel disabled, a DMA error, or a stall: see below) is torn down: display off (0x28), then
//! the full unwind with the panel held in reset. So a failure after boot never leaves the glass on with no video behind
//! it (the M3 risk). An underrun is reported once and not torn down: the image may still be usable.
//!
//! A stall needs care (review-684 H1): in vertical blanking the reload DMA fills the bridge FIFO and waits, so the
//! block progress and the FIFO depth read the same at every frame's blank (about 5.8 % of the time). Two samples
//! 500 ms apart both landing there is about 1 in 300, so a plain compare would tear a healthy display down every few
//! minutes. The first proof of life is the channel's BLOCK_TFR_DONE latch (set once per frame block with
//! `ioc_blktfr`, cleared at every sample): latched since the last sample means at least one frame went out. Without
//! it, a sample equal to the previous one is only a suspect: `still` re-reads for up to `CONFIRM_US` (more than a
//! 16 ms frame), and a stall is only one that held through that window in `STALLS_TO_DEAD` consecutive polls.
use super::video::{Stop, StopVia};
use super::video::{
    BLOCK_DONE, BRG_FIFO_FLOW_STATUS, BRG_INT_CLR, BRG_INT_RAW, BRG_UNDERRUN, CH0_ERRORS, CH0_INT_CLR0, CH0_INT_ST0,
    CH0_STATUS0, GDMA_CHEN0,
};
use super::{panel, poll, unwind, Hw, Step, DONE_VIDEO_MODE_US};

/// How often the serve loop samples (a frame is 16 ms; two samples at the same block position by chance is about
/// 1 in 129 600, and the FIFO depth must also match).
pub const PERIOD_US: u64 = 500_000;

/// How long a suspect sample is re-read in the same poll: longer than one frame (16.0 ms), so blanking always ends
/// inside it on a live engine. The worst-case cost of a poll: this busy-wait, only when a sample is a suspect.
pub const CONFIRM_US: u64 = 20_000;
/// Consecutive polls whose stall held through the whole `CONFIRM_US` window before the engine counts as dead.
pub const STALLS_TO_DEAD: u32 = 2;

/// One sample of the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub chen: u32,
    pub dma_st: u32,
    pub underrun: bool,
    pub status: u32,
    pub depth: u32,
    /// BLOCK_TFR_DONE was latched: a frame block completed since the last sample (cleared here).
    pub done: bool,
}

pub fn sample(hw: &mut impl Hw) -> Sample {
    let done = hw.read(CH0_INT_ST0) & BLOCK_DONE != 0;
    if done {
        hw.write(CH0_INT_CLR0, BLOCK_DONE);
    }
    sample_with(hw, done)
}

/// A sample whose `done` comes from the caller (#632): the kernel's frame counter owns the BLOCK_TFR_DONE latch
/// (`video::take_frame`) once the flip runs, and passes "a frame completed since the last sample" here. This one never
/// touches the latch.
pub fn sample_with(hw: &mut impl Hw, done: bool) -> Sample {
    let s = Sample {
        chen: hw.read(GDMA_CHEN0),
        dma_st: hw.read(CH0_INT_ST0),
        done,
        underrun: hw.read(BRG_INT_RAW) & BRG_UNDERRUN != 0,
        status: hw.read(CH0_STATUS0) & 0x3F_FFFF,
        depth: hw.read(BRG_FIFO_FLOW_STATUS) & 0x3FFF,
    };
    if s.underrun {
        hw.write(BRG_INT_CLR, BRG_UNDERRUN); // count each sample period at most once
    }
    s
}

/// Re-read the block-done latch, the block progress and the FIFO depth for up to `CONFIRM_US`, bounded like every wait
/// (`poll`): true only if none moved from `s` over the whole window. A clock that stops or stops answering is not a
/// stall of the engine: false, nothing is torn down on the watch's own timing failure.
pub fn still(hw: &mut impl Hw, s: &Sample) -> bool {
    let moved = poll(hw, CONFIRM_US, |hw| {
        hw.read(CH0_INT_ST0) & BLOCK_DONE != 0
            || hw.read(CH0_STATUS0) & 0x3F_FFFF != s.status
            || hw.read(BRG_FIFO_FLOW_STATUS) & 0x3FFF != s.depth
    });
    matches!(moved, Err(dt) if dt > CONFIRM_US)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dead {
    /// The channel's enable bit dropped.
    Disabled,
    /// A decode or slave error, or an invalid shadow register (`ch0 int_st0`).
    DmaError(u32),
    /// Neither the block progress nor the bridge FIFO moved through a full `CONFIRM_US` window, in
    /// `STALLS_TO_DEAD` consecutive polls.
    Stalled,
}

/// What one sample means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// An underrun latched since the last sample; `first` only the first time this boot.
    Underrun {
        first: bool,
    },
    Dead(Dead),
}

/// The watch's state between samples (pure: host-tested).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watch {
    pub saved_ldo: (u32, u32),
    last: Option<Sample>,
    /// Consecutive polls with a confirmed stall.
    pub stalls: u32,
    /// Polls whose sample was a suspect (equal to the previous one), confirmed or not: the `CONFIRM_US` busy-waits.
    pub suspects: u32,
    pub underruns: u32,
    pub samples: u32,
}
impl Watch {
    pub const fn new(saved_ldo: (u32, u32)) -> Watch {
        Watch { saved_ldo, last: None, stalls: 0, suspects: 0, underruns: 0, samples: 0 }
    }
    /// Judge one sample. `still` (normally `watch::still` on the hardware) runs only for a suspect: a sample whose
    /// block progress and FIFO depth both equal the previous sample's.
    pub fn judge(&mut self, s: Sample, still: impl FnOnce() -> bool) -> Verdict {
        self.samples += 1;
        let prev = self.last.replace(s);
        if s.chen & 1 == 0 {
            return Verdict::Dead(Dead::Disabled);
        }
        if s.dma_st & CH0_ERRORS != 0 {
            return Verdict::Dead(Dead::DmaError(s.dma_st));
        }
        let suspect = !s.done && prev.is_some_and(|p| p.status == s.status && p.depth == s.depth);
        self.suspects += suspect as u32;
        self.stalls = if suspect && still() { self.stalls + 1 } else { 0 };
        if self.stalls >= STALLS_TO_DEAD {
            return Verdict::Dead(Dead::Stalled);
        }
        if s.underrun {
            self.underruns += 1;
            return Verdict::Underrun { first: self.underruns == 1 };
        }
        Verdict::Ok
    }
}

/// What a teardown did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Teardown {
    /// Display off (0x28) went out.
    pub off_sent: bool,
    /// The channel stop and its steps; `StopVia::Stuck` means DW-GDMA and the video path were left as they were
    /// (#689 L1).
    pub stop: Stop,
}

/// Tear a running display down: display off in video mode (bounded; a failure does not stop the teardown), then the
/// full unwind from the last stage, which holds the panel in reset.
pub fn teardown(hw: &mut impl Hw, saved_ldo: (u32, u32)) -> Teardown {
    let off_sent = panel::display_off(hw, DONE_VIDEO_MODE_US).is_ok();
    // Step::Scan is past Step::Video: the unwind always stops the channel and reports it.
    let stop = unwind(hw, Step::Scan, saved_ldo).unwrap_or(Stop {
        via: StopVia::Disabled,
        chen: 0,
        disable_us: 0,
        suspend_us: None,
        suspend_acked: false,
        abort_us: None,
    });
    Teardown { off_sent, stop }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(status: u32, depth: u32) -> Sample {
        Sample { chen: 0x101, dma_st: 0, underrun: false, status, depth, done: false }
    }
    const MOVED: fn() -> bool = || false;
    const STILL: fn() -> bool = || true;

    #[test]
    fn a_moving_engine_is_ok() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(at(10, 5), STILL), Verdict::Ok);
        assert_eq!(w.judge(at(90_000, 5), STILL), Verdict::Ok);
        assert_eq!(w.judge(at(90_000, 6), STILL), Verdict::Ok); // the FIFO moved
        assert_eq!(w.suspects, 0); // `still` never ran
    }

    #[test]
    fn an_equal_sample_is_only_a_suspect_until_confirmed_twice() {
        // review-684 H1: two samples in vertical blanking read the same; the re-read sees the next frame start.
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(at(7, 3), STILL), Verdict::Ok); // nothing to compare with yet
        for _ in 0..1000 {
            assert_eq!(w.judge(at(7, 3), MOVED), Verdict::Ok);
        }
        assert_eq!((w.stalls, w.suspects), (0, 1000));
        // a real stall: confirmed in two consecutive polls
        assert_eq!(w.judge(at(7, 3), STILL), Verdict::Ok);
        assert_eq!(w.judge(at(7, 3), STILL), Verdict::Dead(Dead::Stalled));
        // one unconfirmed poll in between resets the count
        let mut w = Watch::new((0, 0));
        let _ = w.judge(at(1, 1), STILL);
        assert_eq!(w.judge(at(1, 1), STILL), Verdict::Ok);
        assert_eq!(w.judge(at(1, 1), MOVED), Verdict::Ok);
        assert_eq!(w.judge(at(1, 1), STILL), Verdict::Ok);
    }

    #[test]
    fn a_block_done_latch_is_life_even_with_still_counters() {
        // bench 2026-12-03: in reload mode cmpltd_blk_tfr_size reads a constant; the latch is the frame proof
        let mut w = Watch::new((0, 0));
        for _ in 0..100 {
            assert_eq!(w.judge(Sample { done: true, ..at(129_599, 3) }, STILL), Verdict::Ok);
        }
        assert_eq!((w.suspects, w.stalls), (0, 0));
    }

    #[test]
    fn disabled_and_errors_are_dead_at_once() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(Sample { chen: 0x100, ..at(1, 1) }, STILL), Verdict::Dead(Dead::Disabled));
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(Sample { dma_st: 1 << 5, ..at(1, 1) }, STILL), Verdict::Dead(Dead::DmaError(1 << 5)));
        // BLOCK_TFR_DONE alone (bit 0) is not an error
        assert_eq!(Watch::new((0, 0)).judge(Sample { dma_st: 1, ..at(1, 1) }, STILL), Verdict::Ok);
    }

    #[test]
    fn underruns_are_counted_and_reported_first_once() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(Sample { underrun: true, ..at(1, 1) }, STILL), Verdict::Underrun { first: true });
        assert_eq!(w.judge(Sample { underrun: true, ..at(2, 1) }, STILL), Verdict::Underrun { first: false });
        assert_eq!(w.underruns, 2);
    }

    /// A live reload engine at 62.45 Hz: 16 013 us frames, the last 1 000 us blanking, where the block progress and
    /// the FIFO depth hold one value. `frozen`: the engine stopped, everything constant. 5 us per clock read.
    struct Scan {
        now: u64,
        frozen: bool,
    }
    const FRAME_US: u64 = 16_013;
    const BLANK_FROM: u64 = 15_013;
    impl Hw for Scan {
        fn read(&mut self, a: usize) -> u32 {
            let phase = self.now % FRAME_US;
            let blank = self.frozen || phase >= BLANK_FROM;
            match a {
                GDMA_CHEN0 => 0x101,
                CH0_STATUS0 => {
                    if blank {
                        129_000
                    } else {
                        (phase * 8) as u32
                    }
                }
                BRG_FIFO_FLOW_STATUS => {
                    if blank {
                        1024
                    } else {
                        (phase % 700) as u32
                    }
                }
                _ => 0,
            }
        }
        fn write(&mut self, _: usize, _: u32) {}
        fn now_us(&mut self) -> Option<u64> {
            self.now += 5;
            Some(self.now)
        }
        fn gpio_out(&mut self, _: u32, _: bool) {}
        fn gpio_in(&mut self, _: u32) -> bool {
            false
        }
    }

    /// Sample at the start of a blanking, every poll: the worst case for a plain compare.
    fn sample_in_blank(h: &mut Scan, w: &mut Watch) -> Verdict {
        h.now = (h.now / FRAME_US + 31) * FRAME_US + BLANK_FROM + 10; // ~500 ms on, inside the blank
        let s = sample(h);
        w.judge(s, || still(h, &s))
    }

    #[test]
    fn a_live_engine_sampled_in_blanking_every_time_stays_ok() {
        let (mut h, mut w) = (Scan { now: 0, frozen: false }, Watch::new((0, 0)));
        for _ in 0..500 {
            assert_eq!(sample_in_blank(&mut h, &mut w), Verdict::Ok);
        }
        assert_eq!((w.suspects, w.stalls), (499, 0)); // every poll after the first was a suspect, none confirmed
    }

    #[test]
    fn a_frozen_engine_is_dead_after_two_confirmed_polls() {
        let (mut h, mut w) = (Scan { now: 0, frozen: true }, Watch::new((0, 0)));
        assert_eq!(sample_in_blank(&mut h, &mut w), Verdict::Ok); // first sample
        assert_eq!(sample_in_blank(&mut h, &mut w), Verdict::Ok); // stall 1
        assert_eq!(sample_in_blank(&mut h, &mut w), Verdict::Dead(Dead::Stalled));
        // stall 2
    }

    #[test]
    fn the_confirm_window_is_bounded_and_a_stopped_clock_is_not_a_stall() {
        let mut h = Scan { now: 0, frozen: true };
        let s = sample(&mut h);
        let t0 = h.now;
        assert!(still(&mut h, &s));
        assert!(h.now - t0 <= CONFIRM_US + 20); // the busy-wait ends at the window
        struct Stopped;
        impl Hw for Stopped {
            fn read(&mut self, _: usize) -> u32 {
                0
            }
            fn write(&mut self, _: usize, _: u32) {}
            fn now_us(&mut self) -> Option<u64> {
                Some(1)
            }
            fn gpio_out(&mut self, _: u32, _: bool) {}
            fn gpio_in(&mut self, _: u32) -> bool {
                false
            }
        }
        assert!(!still(&mut Stopped, &Sample { status: 0, depth: 0, ..at(0, 0) }));
    }
}
