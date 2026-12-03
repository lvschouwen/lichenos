//! The scan-out health watch after bring-up (review-684 L9): core 0 samples the engine every `PERIOD_US` from its
//! serve loop. A dead scan-out (channel disabled, a DMA error, or neither the block progress nor the bridge FIFO moved
//! since the last sample) is torn down: display off (0x28), then the full unwind with the panel held in reset. So a
//! failure after boot never leaves the glass on with no video behind it (the M3 risk). An underrun is reported once
//! and not torn down: the image may still be usable.
use super::video::{
    BRG_FIFO_FLOW_STATUS, BRG_INT_CLR, BRG_INT_RAW, BRG_UNDERRUN, CH0_ERRORS, CH0_INT_ST0, CH0_STATUS0, GDMA_CHEN0,
};
use super::{panel, unwind, Hw, Step, DONE_VIDEO_MODE_US};

/// How often the serve loop samples (a frame is 16 ms; two samples at the same block position by chance is about
/// 1 in 129 600, and the FIFO depth must also match).
pub const PERIOD_US: u64 = 500_000;

/// One sample of the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub chen: u32,
    pub dma_st: u32,
    pub underrun: bool,
    pub status: u32,
    pub depth: u32,
}

pub fn sample(hw: &mut impl Hw) -> Sample {
    let s = Sample {
        chen: hw.read(GDMA_CHEN0),
        dma_st: hw.read(CH0_INT_ST0),
        underrun: hw.read(BRG_INT_RAW) & BRG_UNDERRUN != 0,
        status: hw.read(CH0_STATUS0) & 0x3F_FFFF,
        depth: hw.read(BRG_FIFO_FLOW_STATUS) & 0x3FFF,
    };
    if s.underrun {
        hw.write(BRG_INT_CLR, BRG_UNDERRUN); // count each sample period at most once
    }
    s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dead {
    /// The channel's enable bit dropped.
    Disabled,
    /// A decode or slave error, or an invalid shadow register (`ch0 int_st0`).
    DmaError(u32),
    /// Neither the block progress nor the bridge FIFO moved between two samples.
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
    pub underruns: u32,
    pub samples: u32,
}
impl Watch {
    pub const fn new(saved_ldo: (u32, u32)) -> Watch {
        Watch { saved_ldo, last: None, underruns: 0, samples: 0 }
    }
    pub fn judge(&mut self, s: Sample) -> Verdict {
        self.samples += 1;
        let prev = self.last.replace(s);
        if s.chen & 1 == 0 {
            return Verdict::Dead(Dead::Disabled);
        }
        if s.dma_st & CH0_ERRORS != 0 {
            return Verdict::Dead(Dead::DmaError(s.dma_st));
        }
        if prev.is_some_and(|p| p.status == s.status && p.depth == s.depth) {
            return Verdict::Dead(Dead::Stalled);
        }
        if s.underrun {
            self.underruns += 1;
            return Verdict::Underrun { first: self.underruns == 1 };
        }
        Verdict::Ok
    }
}

/// Tear a running display down: display off in video mode (bounded; a failure does not stop the teardown), then the
/// full unwind from the last stage, which holds the panel in reset. True if 0x28 went out.
pub fn teardown(hw: &mut impl Hw, saved_ldo: (u32, u32)) -> bool {
    let off = panel::display_off(hw, DONE_VIDEO_MODE_US).is_ok();
    unwind(hw, Step::Scan, saved_ldo);
    off
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(status: u32, depth: u32) -> Sample {
        Sample { chen: 0x101, dma_st: 0, underrun: false, status, depth }
    }

    #[test]
    fn a_moving_engine_is_ok() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(at(10, 5)), Verdict::Ok);
        assert_eq!(w.judge(at(90_000, 5)), Verdict::Ok);
        assert_eq!(w.judge(at(90_000, 6)), Verdict::Ok); // the FIFO moved
    }

    #[test]
    fn a_still_engine_is_dead_from_the_second_sample() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(at(7, 3)), Verdict::Ok); // nothing to compare with yet
        assert_eq!(w.judge(at(7, 3)), Verdict::Dead(Dead::Stalled));
    }

    #[test]
    fn disabled_and_errors_are_dead_at_once() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(Sample { chen: 0x100, ..at(1, 1) }), Verdict::Dead(Dead::Disabled));
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(Sample { dma_st: 1 << 5, ..at(1, 1) }), Verdict::Dead(Dead::DmaError(1 << 5)));
        // BLOCK_TFR_DONE alone (bit 0) is not an error
        assert_eq!(Watch::new((0, 0)).judge(Sample { dma_st: 1, ..at(1, 1) }), Verdict::Ok);
    }

    #[test]
    fn underruns_are_counted_and_reported_first_once() {
        let mut w = Watch::new((0, 0));
        assert_eq!(w.judge(Sample { underrun: true, ..at(1, 1) }), Verdict::Underrun { first: true });
        assert_eq!(w.judge(Sample { underrun: true, ..at(2, 1) }), Verdict::Underrun { first: false });
        assert_eq!(w.underruns, 2);
    }
}
