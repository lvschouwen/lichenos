//! A PSRAM retention diagnosis (#917, `sys-dev` only, not for merge):
//! `psram flips <kib> <fill> <wait ms> [<at> [<flags>]]`, every number hex, only [a-z0-9 ] (the bench send grammar).
//! It takes a kernel block of `kib` KiB (at the physical offset `at` when that is not 0, else first fit), fills it with
//! the word through the cached alias, writes it back to the chip, holds it for `wait ms` then scans it past every cache
//! and tells which words are no longer the fill: how many, the first few (with the in-page offset and row), and which
//! bits went up (0 to 1) and down. The install is not involved.
//! Flags: 1 = no write-back after the fill (the lines are written back when the hold ends, so the chip holds the data
//! for less than the hold: for the natural-eviction row), 2 = the scan-out channel is suspended for the hold, 4 = the
//! block holds its own physical offset per word (address in address; `fill` is then ignored).
//!
//! Cold code (KCOLD). Core 0 only: `tick` runs in the serve pass.
use crate::global::Global;
use crate::kreplyln;
use crate::platform::hw;
use lichen_kcore::palloc::{Handle, Kind, Life, Purpose, CACHED_BASE};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Holding,
    Scanning,
}

struct Run {
    phase: Phase,
    h: Handle,
    off: usize,
    len: usize,
    fill: u32,
    until: u64,
    wait_ms: u64,
    flags: u8,
    pos: usize,
    bad: u32,
    shown: u8,
    up: u32,
    down: u32,
}

static RUN: Global<Run> = Global::new(Run {
    phase: Phase::Idle,
    h: Handle(0),
    off: 0,
    len: 0,
    fill: 0,
    until: 0,
    wait_ms: 0,
    flags: 0,
    pos: 0,
    bad: 0,
    shown: 0,
    up: 0,
    down: 0,
});

fn now() -> u64 {
    crate::timebase::now_us() / 1000
}

const NO_WRITEBACK: u8 = 1;
const PAUSE_SCANOUT: u8 = 2;
const ADDR_FILL: u8 = 4;
/// The scan-out channel's enable register and its suspend and resume words (`dsi::video`, the bring-up's stop path).
const CHEN0: usize = hw::dsi::video::GDMA_CHEN0;
const SUSPEND: u32 = hw::dsi::video::CHEN0_SUSPEND;
const RESUME: u32 = 0x0100_0000; // suspend write-enable, suspend 0

/// The numbers after `psram flips `, hex, space separated: at most six, the rest 0 (no `str::parse`: cold code is scarce).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn numbers(line: &str) -> [u64; 6] {
    let (mut out, mut i) = ([0u64; 6], 0);
    for t in line.get("psram flips ".len()..).unwrap_or("").split(' ').take(6) {
        out[i] = t.bytes().fold(0u64, |a, c| a << 4 | u64::from((c & 15) + 9 * (c >> 6)));
        i += 1;
    }
    out
}

/// The word the block holds at byte `pos`: the fill, or the physical offset itself.
fn expect(r: &Run, pos: usize) -> u32 {
    if r.flags & ADDR_FILL != 0 {
        (r.off + pos) as u32
    } else {
        r.fill
    }
}

fn scanout(suspend: bool) {
    // SAFETY: the scan-out channel's enable register, core 0's serve pass; suspend and resume are the channel's own
    // pause words (the bring-up uses the same write to stop it).
    unsafe { hw::mmio::write32(CHEN0, if suspend { SUSPEND } else { RESUME }) };
}

/// The block: at `at` (a fixed physical offset) when it is not 0, else first fit.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn take(kib: u64, at: u64) -> Option<(Handle, lichen_kcore::palloc::Block)> {
    let len = kib as usize * 1024;
    if at != 0 {
        crate::psram::reserve_kernel(Kind::Data, at as usize, len, Purpose::KernelData, Life::Service).ok()
    } else {
        crate::psram::alloc_kernel(Kind::Data, len, Purpose::KernelData, Life::Service).ok()
    }
}

/// `psram flips <kib> <fill> <wait ms> [<at> [<flags>]]`, every number hex.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(crate) fn word(line: &str) {
    let [kib, fill, wait, at, flags, _] = numbers(line);
    // SAFETY: core 0's console, one reference at a time.
    let r = unsafe { RUN.get() };
    let got = if r.phase == Phase::Idle { take(kib, at) } else { None };
    let Some((h, b)) = got else { return kreplyln!("psram flips err reason=busy_or_alloc") };
    r.flags = flags as u8;
    (r.off, r.len, r.fill) = (b.off, b.len, fill as u32);
    let base = (CACHED_BASE + b.off) as *mut u32;
    for i in 0..b.len / 4 {
        // SAFETY: the kernel block just taken, `b.len` bytes at the cached alias, nothing else uses it.
        unsafe { base.add(i).write_volatile(expect(r, i * 4)) };
    }
    let wrote = r.flags & NO_WRITEBACK != 0 || crate::psram::writeback(b.off, b.len);
    if r.flags & PAUSE_SCANOUT != 0 {
        scanout(true);
    }
    let t = now();
    r.h = h;
    (r.until, r.wait_ms) = (t + wait, wait);
    (r.pos, r.bad, r.shown) = (0, 0, 0);
    (r.up, r.down, r.phase) = (0, 0, Phase::Holding);
    kreplyln!("psram flips started off={:#x} len={:#x} flags={flags:x} writeback={wrote}", b.off, b.len);
}

/// One serve pass: hold, then scan a slice past the caches.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(crate) fn tick() {
    // SAFETY: core 0's serve pass, one reference at a time.
    let r = unsafe { RUN.get() };
    match r.phase {
        Phase::Idle => {}
        Phase::Holding if now() >= r.until => end_hold(r),
        Phase::Holding => {}
        Phase::Scanning => scan(r),
    }
}

/// The hold is over: resume the scan-out, and write back what the no-write-back flag left in the caches.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn end_hold(r: &mut Run) {
    if r.flags & PAUSE_SCANOUT != 0 {
        scanout(false);
    }
    if r.flags & NO_WRITEBACK != 0 {
        let ok = crate::psram::writeback(r.off, r.len);
        kreplyln!("psram flips late writeback={ok}");
    }
    r.phase = Phase::Scanning;
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn scan(r: &mut Run) {
    for _ in 0..4096 {
        if r.pos >= r.len {
            return done(r);
        }
        let w = crate::psram::read_uncached(r.off + r.pos);
        let want = expect(r, r.pos);
        if w != want {
            r.bad += 1;
            (r.up, r.down) = (r.up | (w & !want), r.down | (!w & want));
            if r.shown < 6 {
                r.shown += 1;
                let o = r.off + r.pos;
                kreplyln!(
                    "psram flips bad off={o:#x} pg={:#x} row={:#x} word={w:#010x} want={want:#010x}",
                    o & 0x7ff,
                    o >> 11
                );
            }
        }
        r.pos += 4;
    }
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn done(r: &mut Run) {
    // the bits that went up (0 to 1) and down (1 to 0) anywhere in the block, as masks
    kreplyln!(
        "psram flips ok off={:#x} len={:#x} wait_ms={} words_bad={} up={:#010x} down={:#010x}",
        r.off,
        r.len,
        r.wait_ms,
        r.bad,
        r.up,
        r.down
    );
    let _ = crate::psram::free_kernel(r.h);
    r.phase = Phase::Idle;
}
