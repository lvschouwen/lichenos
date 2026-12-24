//! The status screen (#684 stage 6), a core-0 service in `serve`'s loop. Layout and formatting are lichen-gfx's
//! (host-tested); this file gathers what the kernel already knows and decides when to draw.
//!
//! - `SHOW_AFTER_MS` after `kernel ready` the bring-up pattern gives way to the full screen (one full redraw and
//!   write-back; that frame may tear once).
//! - From then on, on whole seconds, the fields are formatted again and only the cells whose text changed are
//!   redrawn, one cell per serve round (lichen-gfx `Refresh`). Single buffer, no scan-position wait (the DW-GDMA's
//!   block progress does not move in reload mode): a cell may tear for one frame. It is padded, never cleared, so a
//!   torn cell shows old and new text, never a blank.
//! - Every draw goes through `dma::frame_mut` (#689 audit L3), whose commit writes back exactly the rows drawn.
//! - Only while the display runs (`display::with_live`): a teardown stops it, and nothing here touches DSI or DW-GDMA
//!   registers after that. A failed write-back stops the screen (logged once); the display itself stays as it is.
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw;
use lichen_gfx::{Boot, Crash, Field, Refresh, Status, FIELDS};

/// The bring-up pattern stays this long after `kernel ready` (the owner sees stage 5 first).
const SHOW_AFTER_MS: u64 = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Before `init`, or waiting for `SHOW_AFTER_MS`.
    Wait,
    Live,
    /// A write-back failed: the screen is not updated any more.
    Off,
}

struct State {
    phase: Phase,
    boot: Boot,
    /// mtime at the stage's jump (BootInfo, #663); 0 without a stage (load-ram, an invalid BootInfo).
    jump_mtime: u64,
    /// The boot epoch (start mtime, rate) `timebase::switch` replaced, for the same line (#663).
    epoch0: (u64, u64),
    cpu_mhz: Option<u32>,
    psram_bytes: Option<u32>,
    started: u32,
    crash: Option<lichen_kcore::crash::Record>,
    /// `kernel ready` plus `SHOW_AFTER_MS`, in ms of uptime; 0 before `init`.
    show_ms: u64,
    /// When to format and which cell to draw (lichen-gfx, host-tested).
    refresh: Refresh,
    /// The boot step the splash found failed (#846), drawn on the diagnostics frame; `fail_n` 0: none.
    #[cfg(feature = "blk")]
    fail: [u8; lichen_gfx::NAME_MAX],
    #[cfg(feature = "blk")]
    fail_n: u8,
}

static STATE: Global<State> = Global::new(State {
    phase: Phase::Wait,
    boot: Boot::LoadRam,
    jump_mtime: 0,
    epoch0: (0, 0),
    cpu_mhz: None,
    psram_bytes: None,
    started: 0,
    crash: None,
    show_ms: 0,
    refresh: Refresh::new(),
    #[cfg(feature = "blk")]
    fail: [0; lichen_gfx::NAME_MAX],
    #[cfg(feature = "blk")]
    fail_n: 0,
});

/// The text on the glass per cell: a static of its own, all zero, so it stays in .bss (State's enums are not).
static SHOWN: Global<[Field; FIELDS]> = Global::new([Field::EMPTY; FIELDS]);

fn shown() -> &'static mut [Field; FIELDS] {
    // SAFETY: as `state`.
    unsafe { SHOWN.get() }
}

fn state() -> &'static mut State {
    // SAFETY: core 0's thread context only (kmain's prod path, then `serve`), never from a trap; no caller keeps the
    // reference across a call into this file.
    unsafe { STATE.get() }
}

fn now_ms() -> u64 {
    crate::timebase::now_us() / 1000
}

/// kmain, before the BootInfo is consumed: how the stage handed over.
pub fn note_boot(info: &Option<Result<boot_core::bootinfo::BootInfo, boot_core::bootinfo::BootInfoError>>) {
    use boot_core::bootinfo::{FLAG_SAFE, FLAG_TRIAL};
    state().boot = match info {
        None => Boot::LoadRam,
        Some(Err(_)) => Boot::Invalid,
        Some(Ok(i)) => Boot::Stage { slot: i.slot, safe: i.flags & FLAG_SAFE != 0, trial: i.flags & FLAG_TRIAL != 0 },
    };
    {
        state().jump_mtime = match info {
            Some(Ok(i)) => i.mtime,
            _ => 0,
        };
    }
}

/// The boot clock's epoch, kept for `boot_stamp` (#663).
pub(super) fn note_epoch(e: &lichen_kcore::timebase::Epoch) {
    state().epoch0 = (e.mtime0, e.hz);
}

/// (mtime at the stage's jump, the boot epoch's start mtime, its rate); None when the stage did not start the kernel.
pub(super) fn boot_stamp() -> Option<(u64, u64, u64)> {
    let s = state();
    Some((s.jump_mtime, s.epoch0.0, s.epoch0.1)).filter(|t| t.0 != 0)
}

/// Boot, at `kernel ready`: what was measured on the way. The crash store is read now, before a stable run clears it.
pub(super) fn init(cpu_mhz: Option<u32>, psram_bytes: Option<usize>, started: usize) {
    let s = state();
    s.cpu_mhz = cpu_mhz;
    s.psram_bytes = psram_bytes.map(|b| b as u32);
    s.started = started as u32;
    s.crash = lichen_kcore::crash::Record::decode(hw::rwdt::crash_store_read());
    // a step the splash found failed before this point shows the diagnostics frame at once
    #[cfg(feature = "blk")]
    let shown_at = if s.fail_n == 0 { SHOW_AFTER_MS } else { 0 };
    #[cfg(not(feature = "blk"))]
    let shown_at = SHOW_AFTER_MS;
    s.show_ms = now_ms() + shown_at;
}

/// The boot splash found step `name` failed (#846): the diagnostics frame follows at once, with the name on it.
#[cfg(all(feature = "blk", not(feature = "dev-wifi")))]
pub(super) fn splash_failed(name: &str) {
    let s = state();
    let n = name.len().min(s.fail.len());
    s.fail[..n].copy_from_slice(&name.as_bytes()[..n]);
    s.fail_n = n as u8;
    if s.show_ms != 0 {
        s.show_ms = now_ms();
    }
}

/// The status screen drawn whole into `fb` and written back (the diagnostics frame when gfx failed for good, #790);
/// false when it could not be drawn. Leaves the live screen's own state alone.
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))]
pub(super) fn draw_whole(fb: &mut hw::dma::ScanoutBuf) -> bool {
    draw(WHOLE, fb).unwrap_or_else(|_| {
        unavailable();
        false
    })
}

/// The cold code is not there (the boot's `kcold:` line says why): say once that the screen is lost with it. The
/// display keeps its last frame and the console goes on.
fn unavailable() {
    let s = state();
    if s.phase != Phase::Off {
        s.phase = Phase::Off;
        kprintln!("kernel: status screen unavailable (no cold code); the display keeps its last frame");
    }
}

/// The drawing is cold code (#852): before gfx takes the display, a few cells a second; after gfx failed, one whole
/// frame. Without the cold blob (a refused install) there is no status screen (`unavailable`).
const ROUND: u32 = 0;
const WHOLE: u32 = 1;
crate::kcold_fn!(14, __kcold_entry_14, draw(op: u32, fb: &mut hw::dma::ScanoutBuf) -> bool {
    if op == ROUND {
        cold::step(state(), fb);
        return true;
    }
    cold::whole(fb)
});

/// From `serve`, every round.
pub(super) fn poll() {
    let s = state();
    // gfx owns the display once it asked for a back buffer (#790); the kernel draws again only as the diagnostics frame
    if s.phase == Phase::Off {
        return;
    }
    // the boot splash (#846) owns the glass until home's first frame, or until it hands over with a failed step
    super::splash::poll();
    if super::splash::active() {
        return;
    }
    // gfx owns the display once it asked for a back buffer; the kernel draws again, into the buffer on the glass, after
    // gfx failed (#790)
    if let Some(front) = crate::ipc::serve::kernel_screen() {
        super::display::with_front(front, |fb| {
            if draw(ROUND, fb).is_err() {
                unavailable();
            }
        });
    }
}

/// The drawing and its formatting: KCOLD in a kcold image (kernel/build.rs, a module named `cold`), reached only
/// through `draw`.
mod cold {
    use super::*;

    /// The failed step's mark over the status screen, when the splash named one.
    #[cfg(not(feature = "blk"))]
    fn mark_failed(_: &mut impl lichen_gfx::Target) {}
    #[cfg(feature = "blk")]
    fn mark_failed(f: &mut impl lichen_gfx::Target) {
        let s = state();
        if s.fail_n != 0 {
            lichen_gfx::render_failed(f, core::str::from_utf8(&s.fail[..s.fail_n as usize]).unwrap_or("?"));
        }
    }

    fn status(s: &State) -> Status<'static> {
        let m = crate::reaper::mem();
        Status {
            build: crate::prod::BUILD_ID,
            boot: s.boot,
            cpu_mhz: s.cpu_mhz,
            psram_bytes: s.psram_bytes,
            app_mem: s.psram_bytes.map(|_| (m.blocks as u32, m.bytes as u32)),
            apps: Some((crate::reaper::running() as u32, s.started)),
            fps_x100: crate::prod::display::boot_fps_x100(),
            // No runtime frame counter on the trunk (no IRQ; the progress register is bench-owed).
            frames: None,
            // review-696-d1 L1: the stage's RWDT record keeps an older epc word, so its core and pc are reported as 0
            crash: s.crash.map(|r| Crash {
                kind: r.kind_name(),
                core: if r.by_stage() { 0 } else { r.core },
                code: r.code,
                epc: if r.by_stage() { 0 } else { r.epc },
                count: r.count,
            }),
            uptime_ms: now_ms(),
        }
    }

    /// One round with the display running.
    pub(super) fn step(s: &mut State, fb: &mut hw::dma::ScanoutBuf) {
        let now = now_ms();
        if s.phase == Phase::Wait {
            if s.show_ms != 0 && now >= s.show_ms {
                full(s, fb, now);
            }
            return;
        }
        if s.refresh.due(now) {
            let f = lichen_gfx::fields(&status(s));
            s.refresh.changed(shown(), &f);
            *shown() = f;
        }
        if let Some(i) = s.refresh.next_cell() {
            cell(s, fb, i);
        }
    }

    fn full(s: &mut State, fb: &mut hw::dma::ScanoutBuf, now: u64) {
        let t0 = crate::timebase::now_us();
        let st = status(s);
        let Some(mut f) = crate::dma::frame_mut(fb) else { return off(s, "frame refused") };
        lichen_gfx::render_screen(&mut f, &st);
        mark_failed(&mut f);
        if !f.commit() {
            return off(s, "write-back failed");
        }
        *shown() = lichen_gfx::fields(&st);
        s.phase = Phase::Live;
        let _ = s.refresh.due(now);
        kprintln!("kernel: status screen up, drawn and written back in {} us", crate::timebase::now_us() - t0);
    }

    /// Draw cell `i`; the guard writes its rows back.
    fn cell(s: &mut State, fb: &mut hw::dma::ScanoutBuf, i: usize) {
        let Some(mut f) = crate::dma::frame_mut(fb) else { return off(s, "frame refused") };
        lichen_gfx::render_field(&mut f, i, &shown()[i]);
        if !f.commit() {
            off(s, "write-back failed");
        }
    }

    fn off(s: &mut State, why: &str) {
        s.phase = Phase::Off;
        kprintln!("kernel: status screen stopped ({why}); the display keeps its last frame");
    }

    /// The status screen drawn whole into `fb` and written back (the diagnostics frame when gfx failed for good, #790);
    /// false when it could not be drawn. Leaves the live screen's own state alone.
    pub(super) fn whole(fb: &mut hw::dma::ScanoutBuf) -> bool {
        let s = state();
        let st = status(s);
        let Some(mut f) = crate::dma::frame_mut(fb) else { return false };
        lichen_gfx::render_screen(&mut f, &st);
        mark_failed(&mut f);
        if !f.commit() {
            return false;
        }
        // the cells now match what is drawn, so the live screen goes on from this frame
        *shown() = lichen_gfx::fields(&st);
        if s.phase != Phase::Off {
            s.phase = Phase::Live;
            let _ = s.refresh.due(now_ms());
        }
        true
    }
}
