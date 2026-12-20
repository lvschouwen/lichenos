//! A PSRAM retention diagnosis (#917, `sys-dev` only, not for merge): `psram flips <kib> <fill> <wait ms>`
//! takes a kernel block of `kib` KiB, fills it with the word through the cached alias, writes it back to the chip, holds
//! it for `wait ms` then scans
//! it past every cache and tells which words are no longer the fill: how many, the first few, and which bits went up
//! (0 to 1) and down. The install is not involved.
//!
//! Cold code (KCOLD). Core 0 only: `tick` runs in the serve pass.
use crate::global::Global;
use crate::kreplyln;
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
    pos: 0,
    bad: 0,
    shown: 0,
    up: 0,
    down: 0,
});

fn now() -> u64 {
    crate::timebase::now_us() / 1000
}

/// The numbers after `psram flips `, hex, space separated: at most four, the rest 0 (no `str::parse`: cold code is scarce).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn numbers(line: &str) -> [u64; 4] {
    let (mut out, mut i) = ([0u64; 4], 0);
    for t in line.get("psram flips ".len()..).unwrap_or("").split(' ').take(4) {
        out[i] = t.bytes().fold(0u64, |a, c| a << 4 | u64::from((c & 15) + 9 * (c >> 6)));
        i += 1;
    }
    out
}

/// `psram flips <kib> <fill> <wait ms>`, every number hex.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(crate) fn word(line: &str) {
    let [kib, fill, wait, _] = numbers(line);
    // SAFETY: core 0's console, one reference at a time.
    let r = unsafe { RUN.get() };
    let got = if r.phase == Phase::Idle {
        crate::psram::alloc_kernel(Kind::Data, kib as usize * 1024, Purpose::KernelData, Life::Service).ok()
    } else {
        None
    };
    let Some((h, b)) = got else { return kreplyln!("psram flips err reason=busy_or_alloc") };
    let at = (CACHED_BASE + b.off) as *mut u32;
    for i in 0..b.len / 4 {
        // SAFETY: the kernel block just taken, `b.len` bytes at the cached alias, nothing else uses it.
        unsafe { at.add(i).write_volatile(fill as u32) };
    }
    let wrote = crate::psram::writeback(b.off, b.len);
    let t = now();
    r.h = h;
    (r.off, r.len, r.fill, r.until, r.wait_ms) = (b.off, b.len, fill as u32, t + wait, wait);
    (r.pos, r.bad, r.shown) = (0, 0, 0);
    (r.up, r.down, r.phase) = (0, 0, Phase::Holding);
    kreplyln!("psram flips started off={:#x} len={:#x} writeback={wrote}", b.off, b.len);
}

/// One serve pass: hold, then scan a slice past the caches.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub(crate) fn tick() {
    // SAFETY: core 0's serve pass, one reference at a time.
    let r = unsafe { RUN.get() };
    match r.phase {
        Phase::Idle => {}
        Phase::Holding if now() >= r.until => r.phase = Phase::Scanning,
        Phase::Holding => {}
        Phase::Scanning => scan(r),
    }
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn scan(r: &mut Run) {
    for _ in 0..4096 {
        if r.pos >= r.len {
            return done(r);
        }
        let w = crate::psram::read_uncached(r.off + r.pos);
        if w != r.fill {
            r.bad += 1;
            (r.up, r.down) = (r.up | (w & !r.fill), r.down | (!w & r.fill));
            if r.shown < 6 {
                r.shown += 1;
                kreplyln!("psram flips bad off={:#x} word={w:#010x}", r.off + r.pos);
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
