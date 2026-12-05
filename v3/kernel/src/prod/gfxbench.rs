//! The graphics bench (#689; feature `gfx-bench`, prod plus this, never release): the #689 metrics measured on the
//! live display, printed as PERF lines (`v3/perf/targets.toml`) and CHECK rows.
//!
//! - PSRAM bandwidth (`bw`): #648's loops (4 MB sequential read, write with its write-back, copy) over a kernel-owned
//!   8 MB data block, at three points: `idle` (before the display: no scan-out, core 1 not started), `scan` (scan-out
//!   running, core 1 not started) and `apps` (scan-out plus prod's resident apps on core 1, from the serve loop).
//!   The resident workers spin on a small canary block (cache-resident, little PSRAM traffic), so `apps` is not "under
//!   app load"; the PSRAM-heavy core 1 load review-689 L6 asked for is `gfxhammer`'s pass (#701 A).
//! - Rendering (`poll`, from core 0's serve loop in place of the status screen until it is done): `N` frames of each
//!   test, one frame per serve round, each timed as draw then write-back (`FrameMut::commit`). Rendered FPS is
//!   1 / median frame time, counted apart from the panel's refresh (the bring-up scan's rate).
//! - Core 0's busy share over an idle window (the serve loop's time outside `wfi`, `idle_us`).
//! - Integrity: the bench's status screen drawn and written back (`FrameMut`), then read through the uncached alias (what the DMA sees)
//!   and its CRC compared with the host-pinned `BENCH_CRC` after the render tests. The stress pass under it is the
//!   hammer's (`gfxhammer`, #701 A: core 1 writing and verifying 4 MB, core 0 bandwidth passes between CRC reads, at
//!   boot with scan-out on); it replaced #689's three `bw` passes under the resident apps, which load no PSRAM.
//! - Underruns: the display watch's count; the bench never reads or clears the scan-out latches itself.
//!
//! Not measured here: core 1's busy share (needs an idle hook in the scheduler, a risk area) and input-to-display
//! latency (v3 has no input driver yet); `gfx.cell` is the kernel's share of the latter.
use crate::global::Global;
use crate::platform::hw;
use crate::{kcheck, kprintln};
use core::ptr::{read_volatile, write_volatile};
use hw::psram::map;
use lichen_gfx::{Fill, FIELDS};
use lichen_kcore::check::Verdict::{Fail, Pass};
use lichen_kcore::palloc::{Kind, CACHED_BASE, OWNERS};
use lichen_kcore::perf::{fps_x100, mb_s_x100, median_p95, pct_x100, Us100};

/// The palloc owner of the scratch block: past every app (procmgr's owners count up from 0).
const OWNER: usize = OWNERS - 1;
/// #648's sequential size: 16 times the 256 KB L2, so the cache cannot hold it.
pub(super) const SEQ: usize = 4 << 20;
/// Frames per render test.
const N: usize = 32;
/// After the first poll: the scan-out runs a few watch samples before the bench starts.
const START_MS: u64 = 3_000;
/// The idle window for core 0's busy share.
const IDLE_US: u64 = 2_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Test {
    Fill(Fill),
    /// The whole status screen (fill plus text): a realistic full UI redraw.
    Screen,
    /// One status cell redrawn (the partial update an input event would cause).
    Cell,
}
const TESTS: [(Test, &str); 5] = [
    (Test::Fill(Fill::Full), "gfx.fill_full"),
    (Test::Fill(Fill::BandV), "gfx.band_v"),
    (Test::Fill(Fill::BandH), "gfx.band_h"),
    (Test::Screen, "gfx.fps"),
    (Test::Cell, "gfx.cell"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    Wait(u64),
    Idle { t0: u64, idle0: u64 },
    Apps,
    Run { t: usize, i: usize },
    Crc,
    Done,
}

pub(super) struct State {
    phase: Phase,
    draw: [u32; N],
    total: [u32; N],
    /// Every CRC so far, and the hammer pass (`gfxhammer`), clean: the `gfx.bench` row's verdict.
    pub(super) crc_ok: bool,
    underruns0: u32,
}
static STATE: Global<State> =
    Global::new(State { phase: Phase::Start, draw: [0; N], total: [0; N], crc_ok: true, underruns0: 0 });
/// Core 0's time in `wfi` since boot, in us (serve loop, `idle_us`).
static IDLE: Global<u64> = Global::new(0);

pub(super) fn state() -> &'static mut State {
    // SAFETY: core 0's thread context only (boot, then the serve loop), never from a trap; no caller keeps the
    // reference across a call into this file.
    unsafe { STATE.get() }
}

/// From the serve loop: `us` spent in one `wfi`.
pub(super) fn idle_us(us: u64) {
    // SAFETY: as `state`.
    unsafe { *IDLE.get() += us };
}

fn idle_total() -> u64 {
    // SAFETY: as `state`.
    unsafe { *IDLE.get() }
}

/// The scratch blocks' cached addresses, allocated once (palloc zeroes them): `bw`'s 8 MB and the hammer's 4 MB
/// (`gfxhammer`, #701 A), one owner, so one release gives both back.
/// Its own static, not `State`: `poll` holds `&mut State` while it calls `bw`.
pub(super) fn scratch() -> Option<(usize, usize)> {
    // SAFETY: as `state`; the only reference to SCRATCH, dropped on return.
    let s = unsafe { SCRATCH.get() };
    if s.is_none() && crate::psram::is_up() {
        let alloc = |len| crate::psram::alloc(OWNER, Kind::Data, len).map(|(_, b)| CACHED_BASE + b.off);
        let got = crate::psram::set_quota(OWNER, 3 * SEQ).and_then(|_| Ok((alloc(2 * SEQ)?, alloc(SEQ)?)));
        match got {
            Ok(b) => *s = Some(b),
            Err(e) => kprintln!("gfx-bench: no scratch block ({e:?})"),
        }
    }
    *s
}
static SCRATCH: Global<Option<(usize, usize)>> = Global::new(None);

/// Give the scratch block back once the bench is done (review-689 L4): the status screen's app-memory line and the
/// console's `mem` then count the apps only. While the bench runs, `mem` includes it (owner 15).
fn release_scratch() {
    // SAFETY: as `state`.
    let s = unsafe { SCRATCH.get() };
    if s.take().is_none() {
        return;
    }
    match crate::psram::release_owner(OWNER) {
        Ok(true) => kprintln!("gfx-bench: scratch blocks (12 MB, owner {OWNER}) released"),
        r => kprintln!("gfx-bench: scratch block (owner {OWNER}) not released ({r:?}): app memory counts it"),
    }
}

#[inline(never)]
fn read_words(base: usize, words: usize) -> u32 {
    let (mut s, mut i) = (0u32, 0);
    while i < words {
        let p = (base + i * 4) as *const u32;
        // SAFETY: inside the scratch block (cached alias, mapped, this bench's own).
        unsafe {
            for k in 0..8 {
                s ^= read_volatile(p.add(k));
            }
        }
        i += 8;
    }
    s
}

#[inline(never)]
fn write_words(base: usize, words: usize, v: u32) {
    let mut i = 0;
    while i < words {
        let p = (base + i * 4) as *mut u32;
        // SAFETY: as `read_words`.
        unsafe {
            for k in 0..8 {
                write_volatile(p.add(k), v ^ (i + k) as u32);
            }
        }
        i += 8;
    }
}

#[inline(never)]
fn copy_words(dst: usize, src: usize, words: usize) {
    let mut i = 0;
    while i < words {
        let (d, s) = ((dst + i * 4) as *mut u32, (src + i * 4) as *const u32);
        // SAFETY: as `read_words`; the two halves of the block do not overlap.
        unsafe {
            for k in 0..8 {
                write_volatile(d.add(k), read_volatile(s.add(k)));
            }
        }
        i += 8;
    }
}

/// False when the controller timed out (that latches the shared sync broken for palloc too: reported, never hidden).
fn wb_inv(a: usize, len: usize) -> bool {
    // SAFETY: core 0 outside a trap (the sync registers' one caller); the range is the bench's own block.
    unsafe { map::cache_writeback_invalidate(a, len) == 0 }
}

/// #648's sequence (`probe-perf` `psram_seq`): cold read, write timed with its write-back, copy timed with its
/// write-back. `metric` None: a stress run, nothing printed.
#[inline(never)] // its symbol is check.sh's marker that the bench stays out of every other image
pub fn bw(metric: Option<&str>) {
    let Some((a, _)) = scratch() else { return };
    let b = a + SEQ;
    let mut ok = wb_inv(a, 2 * SEQ);
    let now = crate::timebase::now_us;
    let t0 = now();
    let s = read_words(a, SEQ / 4);
    let t1 = now();
    write_words(b, SEQ / 4, s);
    let t2 = now();
    ok &= wb_inv(b, SEQ);
    let t3 = now();
    copy_words(b, a, SEQ / 4);
    ok &= wb_inv(b, SEQ);
    let t4 = now();
    if !ok {
        kcheck!("gfx.bw", Fail, "a cache write-back timed out: no rate");
        return;
    }
    let Some(m) = metric else { return };
    let r = |us| Us100(mb_s_x100(SEQ as u64, us));
    kprintln!(
        "PERF {m} copy_mb_s={} read_mb_s={} write_mb_s={} store_mb_s={} l2_line_b={} scan={} apps={}",
        r(t4 - t3),
        r(t1 - t0),
        r(t3 - t1),
        r(t2 - t1),
        l2().1,
        super::display::underruns().is_some() as u8,
        crate::reaper::running()
    );
}

/// The L2 cache as configured now: (bytes, line bytes); 0 bytes for a size register the decoder does not know.
pub(super) fn l2() -> (usize, usize) {
    let size = lichen_kcore::l2::cache_size_bytes(hw::cache::l2_cachesize_reg()).unwrap_or(0);
    (size, map::line_bytes_from_reg(hw::cache::l2_blocksize_reg()))
}

/// The L2 line this image wants: 128 B in the `gfx-bench-l2-128` variant (#689 item 3), the ROM's 64 B otherwise.
const WANT_LINE: usize = if cfg!(feature = "gfx-bench-l2-128") { 128 } else { 64 };

/// Boot, before `psram::up` (whose invalidate-all follows): in the 128 B variant, 256 KB / 8 ways / 128 B lines as
/// #648 C4 and v2 (`Cache_Set_L2_Cache_Mode(10, 8, 4)`); the size stays the ROM's 256 KB, so only the line changes.
pub fn l2_setup() {
    let rom = l2();
    if cfg!(feature = "gfx-bench-l2-128") && rom.1 != 128 {
        // SAFETY: core 0 at boot before PSRAM is mapped: nothing is cached through L2 (RAM-only image, no flash
        // mapping in use); the invalidate-all below drops whatever tags the mode change left.
        unsafe {
            map::cache_set_l2_mode(10, 8, 4);
            map::cache_invalidate_all_l2();
        }
    }
    let now = l2();
    // A block-size register reading 0 decodes to 64 B in `line_bytes_from_reg` (the sync path's safe fallback); here
    // it is a failed read-back, never a 64 B line (review-689 L3).
    let block = hw::cache::l2_blocksize_reg();
    let ok = block != 0 && now.1 == WANT_LINE && now.0 == 256 << 10;
    kcheck!(
        "gfx.l2",
        if ok { Pass } else { Fail },
        "L2 {} KB, {} B lines (ROM {} KB / {} B; want 256 KB / {} B) size_reg={:#x} block_reg={:#x}",
        now.0 >> 10,
        now.1,
        rom.0 >> 10,
        rom.1,
        WANT_LINE,
        hw::cache::l2_cachesize_reg(),
        block
    );
}

/// Boot, right after `display::up`: the bandwidth with scan-out behind it, only if the display came up.
pub fn bw_scan() {
    if super::display::underruns().is_none() {
        kprintln!("gfx-bench: display off, no psram.bw_scan");
        return;
    }
    bw(Some("psram.bw_scan"));
}

/// From the serve loop in place of the status screen: true while the bench runs (the screen waits).
pub(super) fn poll() -> bool {
    let s = state();
    let now = crate::timebase::now_us();
    match s.phase {
        Phase::Done => return false,
        Phase::Start => {
            kprintln!("gfx-bench: starts in {} ms", START_MS);
            s.phase = Phase::Wait(now + START_MS * 1000);
        }
        Phase::Wait(at) if now >= at => {
            s.underruns0 = super::display::underruns().unwrap_or(0);
            s.phase = Phase::Idle { t0: now, idle0: idle_total() };
        }
        Phase::Wait(_) => {}
        Phase::Idle { t0, idle0 } if now - t0 >= IDLE_US => {
            let busy = (now - t0).saturating_sub(idle_total() - idle0);
            kprintln!("PERF cpu.os pct={} core=0 window_us={}", Us100(pct_x100(busy, now - t0)), now - t0);
            s.phase = Phase::Apps;
        }
        Phase::Idle { .. } => {}
        Phase::Apps => {
            bw(Some("psram.bw_apps"));
            s.phase = Phase::Run { t: 0, i: 0 };
        }
        Phase::Run { t, i } => {
            match super::display::with_live(|fb| frame(s, fb, TESTS[t].0, i)) {
                None => return off(s, "display not live"),
                Some(Err(why)) => return off(s, why),
                Some(Ok(())) => {}
            }
            s.phase = if i + 1 < N {
                Phase::Run { t, i: i + 1 }
            } else {
                report(s, TESTS[t].1);
                if t + 1 < TESTS.len() {
                    Phase::Run { t: t + 1, i: 0 }
                } else {
                    Phase::Crc
                }
            };
        }
        Phase::Crc => {
            let Some(r) = super::display::with_live(|fb| crc(fb, true)) else { return off(s, "display not live") };
            let ok = r == Some(lichen_gfx::BENCH_CRC);
            s.crc_ok &= ok;
            kcheck!(
                "gfx.crc",
                if ok { Pass } else { Fail },
                "frame crc {:#010x?} via the uncached alias, want {:#010x}, after the render tests",
                r,
                lichen_gfx::BENCH_CRC
            );
            s.phase = finish(s);
        }
    }
    true
}

/// One timed frame of test `t`: draw, then the write-back.
/// One timed frame of test `t`. Err: no sample was taken (the bench stops and fails, never reports stale samples).
fn frame(s: &mut State, fb: &mut hw::dma::ScanoutBuf, t: Test, i: usize) -> Result<(), &'static str> {
    let now = crate::timebase::now_us;
    let Some(mut f) = crate::dma::frame_mut(fb) else { return Err("frame refused") };
    let t0 = now();
    match t {
        Test::Fill(k) => lichen_gfx::bench_fill(&mut f, k, i as u32),
        Test::Screen => lichen_gfx::render_screen(&mut f, &lichen_gfx::bench_status(i as u32)),
        Test::Cell => {
            let c = i % FIELDS;
            lichen_gfx::render_field(&mut f, c, &lichen_gfx::fields(&lichen_gfx::bench_status(i as u32))[c]);
        }
    }
    let t1 = now();
    let ok = f.commit();
    let t2 = now();
    if !ok {
        return Err("write-back failed");
    }
    s.draw[i] = (t1 - t0) as u32;
    s.total[i] = (t2 - t0) as u32;
    Ok(())
}

/// The PERF line of one test: the median frame (draw plus write-back) as fps, p50/p95, and the split.
fn report(s: &mut State, metric: &str) {
    let (Some((d50, _)), Some((t50, t95))) = (median_p95(&mut s.draw), median_p95(&mut s.total)) else { return };
    let ms = |us: u32| Us100(us as u64 / 10);
    kprintln!(
        "PERF {metric} fps={} p50_ms={} p95_ms={} draw_p50_ms={} wb_p50_ms={} n={N}",
        Us100(fps_x100(t50 as u64)),
        ms(t50),
        ms(t95),
        ms(d50),
        ms(t50.saturating_sub(d50))
    );
    if metric == "gfx.fps" {
        kprintln!("PERF gfx.frame_time p50_ms={} p95_ms={} n={N}", ms(t50), ms(t95));
    }
}

/// Draw the bench screen (first pass only) through the guard, which writes it back; then the CRC of the frame read
/// through the uncached alias, what the DMA sees.
pub(super) fn crc(fb: &mut hw::dma::ScanoutBuf, draw: bool) -> Option<u32> {
    if draw {
        let mut f = crate::dma::frame_mut(fb)?;
        lichen_gfx::render_screen(&mut f, &lichen_gfx::bench_status(0));
        if !f.commit() {
            return None;
        }
    }
    let mut c = lichen_gfx::Crc32::new();
    let mut off = 0;
    while off < fb.len() {
        // SAFETY: PSRAM is up (the display is live); reads of the uncached alias inside the region.
        c.word_le(unsafe { fb.uncached_word(off) }?);
        off += 4;
    }
    Some(c.finish())
}

fn finish(s: &mut State) -> Phase {
    let u = super::display::underruns().unwrap_or(0);
    // The watch latches and clears the bridge's underrun flag once per sample: the counts are sample periods with at
    // least one underrun, not underrun events. A PERF line carries key=value pairs only (tools/test_perf_lines.py), so
    // the unit is said on a plain line of its own.
    let ms = hw::dsi::watch::PERIOD_US / 1000;
    kprintln!("PERF disp.underruns count={u} bench={} sample_ms={ms}", u.saturating_sub(s.underruns0));
    kprintln!("gfx-bench: disp.underruns counts {ms} ms watch sample periods with an underrun, not underrun events");
    if let Some(f) = super::display::boot_fps_x100() {
        kprintln!("PERF gfx.panel_hz hz={}", Us100(f as u64));
    }
    release_scratch();
    kcheck!("gfx.bench", if s.crc_ok { Pass } else { Fail }, "graphics bench done, the status screen takes over");
    Phase::Done
}

fn off(s: &mut State, why: &str) -> bool {
    kcheck!("gfx.bench", Fail, "graphics bench stopped ({why}): no PERF line after this point is from it");
    release_scratch();
    s.phase = Phase::Done;
    false
}
