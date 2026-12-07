//! The flip probe (#632, psram-architecture §11 M-4; feature `compositor-bench`, never release): does rewriting the
//! scan-out source address (SAR) while the DW-GDMA runs in RELOAD mode move the next frame to the other framebuffer?
//! The compositor's vblank swap is built on the answer; list mode with a per-frame IRQ re-arm (IDF's way) is the
//! fallback.
//!
//! Load-ram only, at boot after `display::up` and before core 1 starts (a busy loop of ~5 s on core 0):
//! - `flip.live`: one SAR write in the middle of a frame (8 ms after a frame latch). SAR read just before, just after
//!   and 200 us after tells whether the write moved the live pointer (the current frame jumps) or only the reload
//!   value (the next frame starts in the new buffer). INFO: it is the measurement.
//! - `flip.sar`: `FLIPS` flips, one per frame, each written right after a frame latch; a frame later SAR must lie in
//!   the buffer last written. PASS when every flip landed.
//! - `flip.rate`: the frame rate over the flips, from the latch count (61-64 Hz, the bring-up scan's band).
//! - `flip.health`: no bridge underrun, no channel error, the channel still enabled.
//!
//! FB1 is painted a solid colour first, so the owner sees the flips as the first-light pattern alternating with it;
//! FB0 (the pattern) is the source again when the probe ends.
use super::display::{self, Board};
use crate::kcheck;
use crate::platform::{self, hw};
use hw::dsi::{video, watch};
use lichen_kcore::check::Verdict::{Fail, Info, Pass};

/// Flips in `flip.sar` (one per frame: about 4.8 s at 62.45 Hz).
const FLIPS: u32 = 300;
/// A frame is 16.0 ms; a latch that takes longer than this is a stopped engine.
const FRAME_WAIT_US: u64 = 40_000;
/// The mid-frame write in `flip.live` lands this long after a frame latch.
const MID_US: u64 = 8_000;
/// FB1's colour: lichen-gfx's bar 3, green, unlike the first-light pattern's large areas.
const FB1_BAR: u32 = 3;

/// Busy-wait for the next frame latch; the time it took, None after `FRAME_WAIT_US`.
fn wait_frame() -> Option<u64> {
    let t0 = crate::timebase::now_us();
    loop {
        if video::take_frame(&mut Board) {
            return Some(crate::timebase::now_us() - t0);
        }
        if crate::timebase::now_us() - t0 > FRAME_WAIT_US {
            return None;
        }
    }
}

fn spin_us(us: u64) {
    let t0 = crate::timebase::now_us();
    while crate::timebase::now_us() - t0 < us {}
}

/// Where SAR is: `b<i>+<offset>` for buffer i, or `?<addr>` outside both.
struct At(Option<(usize, u32)>, hw::dma::FbAddr);
impl core::fmt::Display for At {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self.0 {
            Some((i, off)) => write!(f, "b{i}+{off:#x}"),
            None => write!(f, "?{:?}", self.1),
        }
    }
}
fn at(src: &[video::Source; 2], a: hw::dma::FbAddr) -> At {
    let hit = (0..2).find_map(|i| src[i].offset_of(a).map(|o| (i, o)));
    At(hit, a)
}

/// Run the probe. Nothing to do when the display is not up.
#[inline(never)] // its symbol is check.sh's marker that the probe stays out of other images
pub(super) fn run() {
    let Some(src) = display::with_pair(|fb| {
        let ok = paint_fb1(&mut fb[1]);
        ok.then(|| [video::Source::from(&fb[0]), video::Source::from(&fb[1])])
    })
    .flatten() else {
        kcheck!("flip.live", Fail, "display not up or FB1 not painted: no probe");
        return;
    };
    let _ = watch::sample_with(&mut Board, true); // clears the bridge's underrun latch: the probe's own reading
    live(&src);
    flips(&src);
    let s = watch::sample_with(&mut Board, true);
    let ok = !s.underrun && s.dma_st & video::CH0_ERRORS == 0 && s.chen & 1 == 1;
    kcheck!(
        "flip.health",
        if ok { Pass } else { Fail },
        "underrun={} dma_st={:#x} chen={:#x}",
        s.underrun as u8,
        s.dma_st,
        s.chen
    );
    platform::flush();
}

/// FB1 filled with bar `FB1_BAR` and written back (the whole frame, through the `FrameMut` guard).
fn paint_fb1(fb1: &mut hw::dma::ScanoutBuf) -> bool {
    let Some(mut f) = crate::dma::frame_mut(fb1) else { return false };
    lichen_gfx::bench_fill(&mut f, lichen_gfx::Fill::Full, FB1_BAR);
    f.commit()
}

/// `flip.live`: one write in mid-frame, from FB0 to FB1, then back to FB0 at the next frame.
fn live(src: &[video::Source; 2]) {
    if wait_frame().is_none() {
        kcheck!("flip.live", Fail, "no frame latch within {FRAME_WAIT_US} us");
        return;
    }
    spin_us(MID_US);
    let before = video::sar(&mut Board);
    let back = video::retarget(&mut Board, src[1]);
    spin_us(200);
    let after = video::sar(&mut Board);
    let next = wait_frame();
    spin_us(1_000);
    let reloaded = video::sar(&mut Board);
    let _ = video::retarget(&mut Board, src[0]);
    // The live pointer moved if SAR, 200 us after the write, is inside FB1 at an offset past where FB0's read had got.
    let moved = matches!((at(src, before).0, at(src, after).0), (Some((0, _)), Some((1, _))));
    let took = matches!(at(src, reloaded).0, Some((1, _)));
    kcheck!(
        "flip.live",
        Info,
        "mid-frame write: before={} readback={} +200us={} next frame (+{:?} us) +1ms={}: live pointer {}, next frame {}",
        at(src, before),
        at(src, back),
        at(src, after),
        next,
        at(src, reloaded),
        if moved { "MOVED" } else { "kept" },
        if took { "from FB1 (reload took the write)" } else { "NOT from FB1" }
    );
    let _ = wait_frame();
}

/// `flip.sar` and `flip.rate`: one flip per frame, each checked a frame later.
fn flips(src: &[video::Source; 2]) {
    let (mut ok, mut miss, mut lost) = (0u32, 0u32, 0u32);
    let mut first_bad: Option<(u32, At)> = None;
    let mut want = 0usize; // FB0 is the source after `live`
    let _ = wait_frame();
    let t0 = crate::timebase::now_us();
    let mut frames = 0u32;
    for i in 0..FLIPS {
        want ^= 1;
        let _ = video::retarget(&mut Board, src[want]);
        if wait_frame().is_none() {
            lost += 1;
            continue;
        }
        frames += 1;
        spin_us(500);
        let a = video::sar(&mut Board);
        match at(src, a).0 {
            Some((b, _)) if b == want => ok += 1,
            _ => {
                miss += 1;
                first_bad.get_or_insert((i, at(src, a)));
            }
        }
    }
    let us = crate::timebase::now_us() - t0;
    // Leave FB0 (the pattern) as the source.
    if want != 0 {
        let _ = video::retarget(&mut Board, src[0]);
        let _ = wait_frame();
    }
    let v = if ok == FLIPS { Pass } else { Fail };
    match first_bad {
        Some((i, a)) => {
            kcheck!("flip.sar", v, "{ok}/{FLIPS} flips landed, {miss} missed, {lost} lost; first miss #{i} at {a}")
        }
        None => kcheck!("flip.sar", v, "{ok}/{FLIPS} flips landed, {miss} missed, {lost} lost"),
    }
    let fps = (frames as u64 * 100_000_000).checked_div(us).unwrap_or(0);
    let v = if (6_100..=6_400).contains(&fps) && lost == 0 { Pass } else { Fail };
    kcheck!("flip.rate", v, "{}.{:02} Hz over {frames} frames in {us} us", fps / 100, fps % 100);
}
