//! The flip probe (c) (#632; feature `ring-probe`, never release): can scan-out flip between the two framebuffers
//! without touching a running channel's registers (M-4 showed a SAR write faults) and without a per-frame interrupt?
//!
//! Scan-out runs in DW-GDMA list mode over a ring of two items, one in each framebuffer's slack (`dma::LLI_OFF`):
//! item 0 then item 1 then item 0 again, both pointing at FB0 at first (`ring`). The probe, at boot before core 1:
//! - `ring.run`: 1 s with no re-arm. Does the ring keep running at the panel rate, and does the engine leave the
//!   items valid (a write-back that clears `valid` would stall the ring after one lap with an invalid-item error)?
//! - `ring.flip`: `FLIPS` flips, each rewriting both items' source in memory (cached write plus write-back) and
//!   waiting `SETTLE` frames; SAR must then lie in the new buffer. FB1 is painted green, so the owner sees the
//!   pattern and green alternate. FB0 is the source again at the end.
//! - `ring.health`: no underrun, no channel error, the channel still on.
//!
//! Rows are flushed before each step, so a crash still shows how far it got.
use super::display::{self, Board};
use crate::kcheck;
use crate::platform::{self, hw};
use hw::dma::{ScanoutBuf, LLI_OFF};
use hw::dsi::{video, watch};
use lichen_kcore::check::Verdict::{Fail, Info, Pass};

const FLIPS: u32 = 60;
/// Frames to wait after a rewrite: the item being scanned is fetched already, the next one is read after it.
const SETTLE: u32 = 3;
/// A frame takes 16 ms: a wait longer than this is a stalled ring.
const WAIT_US: u64 = 200_000;
/// FB1's colour: lichen-gfx's bar 3, green.
const FB1_BAR: u32 = 3;

/// At boot, from `display::framebuffer`: write the ring (both items on FB0) and paint FB1; the list-mode source.
pub(super) fn ring(fb0: &mut ScanoutBuf, fb1: &mut ScanoutBuf) -> Option<video::Source> {
    if let Some(mut f) = crate::dma::frame_mut(fb1) {
        lichen_gfx::bench_fill(&mut f, lichen_gfx::Fill::Full, FB1_BAR);
        if !f.commit() {
            kcheck!("ring.setup", Fail, "FB1 paint not written back");
            return None;
        }
    }
    if !point(fb0, fb1, false) {
        kcheck!("ring.setup", Fail, "ring items not written back");
        return None;
    }
    kcheck!("ring.setup", Pass, "two items in the framebuffers' slack, both on FB0, list mode");
    Some(video::Source::ring(fb0))
}

/// Point both ring items at FB1 (`to_fb1`) or FB0, written back; false when a write-back failed.
fn point(fb0: &mut ScanoutBuf, fb1: &mut ScanoutBuf, to_fb1: bool) -> bool {
    let (a0, a1) = (fb0.addr(), fb1.addr());
    let src = if to_fb1 { a1 } else { a0 };
    // SAFETY: PSRAM is up (the framebuffers were claimed), and the slack holds only the ring items.
    unsafe {
        fb0.write_lli(src, a1);
        fb1.write_lli(src, a0);
    }
    let len = video::LLI_BYTES;
    crate::dma::fb_writeback(fb0, LLI_OFF, len).is_ok() && crate::dma::fb_writeback(fb1, LLI_OFF, len).is_ok()
}

/// The `valid` bit of both items as the engine left them (uncached reads).
fn valid(fb0: &ScanoutBuf, fb1: &ScanoutBuf) -> [Option<bool>; 2] {
    let off = LLI_OFF + video::LLI_CTL_HI_WORD as u32 * 4;
    // SAFETY: PSRAM is up; reads of the uncached alias inside each region.
    let rd = |fb: &ScanoutBuf| unsafe { fb.uncached_word(off) }.map(|w| w & video::LLI_VALID != 0);
    [rd(fb0), rd(fb1)]
}

/// Busy-wait until `n` more frames have been counted; false after `WAIT_US` per frame.
fn frames(n: u32) -> bool {
    let start = display::frames();
    let t0 = crate::timebase::now_us();
    while display::frames().wrapping_sub(start) < n {
        if crate::timebase::now_us() - t0 > WAIT_US * n as u64 {
            return false;
        }
    }
    true
}

/// Run the probe. Nothing to do when the display is not up.
#[inline(never)] // its symbol is check.sh's marker that the probe stays out of other images
pub(super) fn run() {
    let ran = display::with_both(|fb0, fb1| {
        let ok = run_ring(fb0, fb1);
        if ok {
            flips(fb0, fb1);
        }
    });
    if ran.is_none() {
        kcheck!("ring.run", Fail, "display not up: no probe");
        return;
    }
    let s = watch::sample_with(&mut Board, true);
    let ok = !s.underrun && s.dma_st & video::CH0_ERRORS == 0 && s.chen & 1 == 1;
    kcheck!(
        "ring.health",
        if ok { Pass } else { Fail },
        "underrun={} dma_st={:#x} chen={:#x}",
        s.underrun as u8,
        s.dma_st,
        s.chen
    );
    platform::flush();
}

/// `ring.run`: one second untouched.
fn run_ring(fb0: &mut ScanoutBuf, fb1: &mut ScanoutBuf) -> bool {
    kcheck!("ring.start", Info, "1 s of list-mode scan-out without a re-arm");
    platform::flush();
    let _ = watch::sample_with(&mut Board, true); // the probe's own underrun reading
    let (f0, t0) = (display::frames(), crate::timebase::now_us());
    while crate::timebase::now_us() - t0 < 1_000_000 {
        let _ = display::frames();
    }
    let (n, us) = (display::frames().wrapping_sub(f0), crate::timebase::now_us() - t0);
    let fps = (n as u64 * 100_000_000) / us;
    let s = watch::sample_with(&mut Board, n > 0);
    let v = valid(fb0, fb1);
    let ok = (6_100..=6_400).contains(&fps) && s.dma_st & video::CH0_ERRORS == 0 && s.chen & 1 == 1;
    let src0 = video::Source::from(&*fb0);
    kcheck!(
        "ring.run",
        if ok { Pass } else { Fail },
        "{}.{:02} Hz ({n} frames in {us} us), items valid after: {:?}, dma_st={:#x} chen={:#x} underrun={} sar in fb0={:?}",
        fps / 100,
        fps % 100,
        v,
        s.dma_st,
        s.chen,
        s.underrun as u8,
        src0.offset_of(video::sar(&mut Board))
    );
    platform::flush();
    ok
}

/// `ring.flip`: rewrite both items, wait, check SAR is in the new buffer.
fn flips(fb0: &mut ScanoutBuf, fb1: &mut ScanoutBuf) {
    let src = [video::Source::from(&*fb0), video::Source::from(&*fb1)];
    let (mut ok, mut stalls, mut first_miss) = (0u32, 0u32, None);
    for i in 0..FLIPS {
        let to = (i % 2 == 0) as usize;
        if !point(fb0, fb1, to == 1) {
            kcheck!("ring.flip", Fail, "flip {i}: write-back failed");
            return;
        }
        if !frames(SETTLE) {
            stalls += 1;
            break;
        }
        let a = video::sar(&mut Board);
        match (src[to].offset_of(a), src[to ^ 1].offset_of(a)) {
            (Some(_), _) => ok += 1,
            (None, other) => {
                first_miss.get_or_insert((i, to, other));
            }
        }
    }
    let _ = point(fb0, fb1, false);
    let _ = frames(SETTLE);
    let v = valid(fb0, fb1);
    kcheck!(
        "ring.flip",
        if ok == FLIPS { Pass } else { Fail },
        "{ok}/{FLIPS} flips landed within {SETTLE} frames, {stalls} stalls, first miss (flip, want fb, offset in other fb) {first_miss:?}, items valid {v:?}"
    );
    platform::flush();
}
