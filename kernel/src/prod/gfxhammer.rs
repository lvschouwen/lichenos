//! The PSRAM hammer (#701 A; feature `gfx-bench`, bench only): the integrity pass review-689 L6 owed, the L2 line
//! under a PSRAM-heavy core 1 with scan-out running, not just the cache-resident workers.
//!
//! - **Core 1** (`core1`, OP_HAMMER from its mailbox loop): rounds of `lichen_kcore::hammer` over a 4 MB block (16
//!   times the L2, so the read-back comes from the chip) until core 0 says stop. A kernel job, not an app: an app's
//!   PSRAM view is one 64 KB link place, and a view of MBs would change the loader and the PMP plan in prod. So it
//!   runs in M-mode before the apps start, with no tick (core 1 does nothing else then); the memory traffic is the
//!   same.
//! - **Core 0** (`run`, at boot after core 1's UP and before the apps): meanwhile it draws the bench screen and reads
//!   the frame's CRC back through the uncached alias, again and again, with a bandwidth stress pass (`gfxbench::bw`,
//!   its own 8 MB) after each, and keeps the display watch sampling. Every CRC read must see core 1 progress (the
//!   two loads overlapped: a clean CRC beside a hammer that never ran is no pass).
//! - **Verdict:** one `gfx.hammer` row with core 1's rounds and bytes, its first wrong word (address, want, got),
//!   core 0's CRC counts, the underruns over the pass and `l2_line_b`. Every way the pass cannot run is a Fail row.
use super::{after_ms, display, gfxbench, stop};
use crate::kcheck;
use crate::platform::hw;
use crate::smp::{self, Link, Msg};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use lichen_kcore::check::Verdict::{Fail, Pass};
use lichen_kcore::hammer::{self, Tally};

/// 16 times the 256 KB L2: gfxbench's second scratch block.
const LEN: usize = gfxbench::SEQ;
/// Words between two progress marks (64 KB).
const CHUNK: usize = 16 << 10;
/// How long core 0 runs its side before it tells core 1 to stop.
const RUN_MS: u64 = 6_000;
/// Core 1 stops here on its own (core 0 gone quiet); core 0 waits for the reply until a second after it.
const BOUND_MS: u64 = RUN_MS + 2_000;

static STOP: AtomicBool = AtomicBool::new(false);
/// Core 1's 64 KB chunks done, written or read back.
static PROGRESS: AtomicU32 = AtomicU32::new(0);

/// Core 1, OP_HAMMER: rounds over the `a[1]` bytes at cached address `a[0]` until STOP, or mtime `a[2] | a[3] << 32`.
/// Reply [rounds, wrong words, first wrong address (0: none), want, got, 0].
#[inline(never)] // its symbol is one of check.sh's gfx-bench markers
pub fn core1(a: [u32; 6]) -> [u32; 6] {
    let (p, words) = (a[0] as usize as *mut u32, a[1] as usize / 4);
    let until = a[2] as u64 | (a[3] as u64) << 32;
    let mut t = Tally::default();
    let mut round = 0u32;
    while !STOP.load(Ordering::Acquire) && hw::clint::mtime() < until {
        for verify in [false, true] {
            let mut lo = 0;
            while lo < words {
                let hi = (lo + CHUNK).min(words);
                // SAFETY: core 0 allocated these `words` for this hammer alone (gfxbench's second scratch block) and
                // keeps them until this reply; the cached alias, mapped, on the kernel's PMA (core 0 checked `core1_pma`).
                unsafe {
                    if verify {
                        hammer::check(round, lo..hi, |i| read_volatile(p.add(i)), &mut t);
                    } else {
                        hammer::fill(round, lo..hi, |i, v| write_volatile(p.add(i), v));
                    }
                }
                PROGRESS.fetch_add(1, Ordering::Relaxed);
                lo = hi;
            }
        }
        round += 1;
    }
    let at = t.first.map_or(0, |b| a[0] + 4 * b.index as u32);
    let b = t.first.map_or((0, 0), |b| (b.want, b.got));
    [round, t.errors, at, b.0, b.1, 0]
}

/// Core 0 at boot, after core 1's UP and before any app is loaded (core 1 waits in its mailbox loop).
#[inline(never)]
pub fn run(l: &mut Link) {
    if display::underruns().is_none() {
        return fail("display off");
    }
    if smp::core1_pma() != smp::PMA_OK {
        return fail("core 1 PMA");
    }
    let Some((_, base)) = gfxbench::scratch() else { return fail("no scratch") };
    let until = after_ms(BOUND_MS);
    let seq = l.next_seq();
    let m = Msg { op: smp::OP_HAMMER, seq, a: [base as u32, LEN as u32, until as u32, (until >> 32) as u32, 0, 0] };
    if !l.send(m, after_ms(100)) {
        return fail("send");
    }
    let s = core0();
    STOP.store(true, Ordering::Release);
    let r = l.recv(after_ms(BOUND_MS - RUN_MS + 1_000)).filter(|r| r.op == smp::OP_HAMMER | smp::REPLY && r.seq == seq);
    let Some(r) = r else {
        // Core 1 may still be writing into the block, and it would never run the apps: stop here, the block is
        // never handed back (`release_scratch` runs only after this).
        fail("no reply");
        stop("core 1 did not end its hammer", 5)
    };
    let a = r.a;
    let ok = a[0] > 0 && a[1] == 0 && s[0] > 0 && s[1] == 0 && s[2] == 0;
    gfxbench::state().crc_ok &= ok;
    // Few format arguments: the gfx-bench images are the biggest prod images.
    kcheck!(
        "gfx.hammer",
        if ok { Pass } else { Fail },
        "core 1 rounds={} mb={} wrong={} at={:x} want={:x} got={:x}; core 0 crcs={} bad={} no_overlap={} underruns={}; \
         l2_line_b={}",
        a[0],
        a[0] as usize * (LEN >> 20),
        a[1],
        a[2],
        a[3],
        a[4],
        s[0],
        s[1],
        s[2],
        s[3],
        gfxbench::l2().1
    );
}

/// Core 0's side for `RUN_MS`: the frame CRC, then a stress pass, again and again, while the display watch samples.
/// [CRCs, wrong CRCs, CRCs read without core 1 progress, underrun samples].
#[inline(never)]
fn core0() -> [u32; 4] {
    let mut s = [0u32; 4];
    let u0 = display::underruns().unwrap_or(0);
    let end = after_ms(RUN_MS);
    while hw::clint::mtime() < end {
        display::poll();
        let p0 = PROGRESS.load(Ordering::Relaxed);
        // The first pass draws the bench screen and writes it back; the later ones only read it.
        let r = display::with_live(|fb| gfxbench::crc(fb, s[0] == 0)).flatten();
        s[2] += (PROGRESS.load(Ordering::Relaxed) == p0) as u32;
        s[1] += (r != Some(lichen_gfx::BENCH_CRC)) as u32;
        s[0] += 1;
        gfxbench::bw(None);
    }
    s[3] = display::underruns().unwrap_or(0).saturating_sub(u0);
    s
}

#[inline(never)]
fn fail(why: &str) {
    kcheck!("gfx.hammer", Fail, "not run: {why}");
}
