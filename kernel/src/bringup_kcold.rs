//! The KCOLD probe rows (#793, check-a): can M-mode on BOTH harts execute code the kernel copied into PSRAM, and does the R+X
//! entry stop M writes to it? Nothing of the real cold code (no slot blob yet): a two-instruction stub (`addi a0, a0, 0x123;
//! ret`) goes through the same install core the kernel will use (`lichen_kcore::kcold`: build, parse, verify-copy-verify
//! into the region while it is still writable), then the order the issue fixes: copy, cache write-back, drop both L1
//! instruction caches, PMA lock, call through the table. Each hart runs its own `fence.i` after its own PMA write, because
//! the L1 ICache is per core: core 0 here, core 1 on OP_KCOLD (`core1`). The probe lock is removed again at the end, so the
//! rows after it see the kernel's table.
//!
//! - `kcold.copy`: the stub reached PSRAM (read back through the uncached alias, not the cache) and the install core agreed.
//! - `kcold.mexec`: the entry read back on both harts, and both called the stub through the table: 0x1000 + 0x123 on core
//!   0, 0x2000 + 0x123 on core 1.
//! - `kcold.mwx`: an M store into KCOLD, through the cached alias, after the lock traps (store access fault, cause 7) and
//!   leaves the word alone.
use crate::bringup::{begin, record};
use crate::platform::hw;
use crate::smp::{self, Link};
use lichen_kcore::check::Tally;
use lichen_kcore::{kcold, palloc, pma};

const OFF: usize = palloc::KCOLD.0;
const BASE: usize = hw::mem::PSRAM_CACHED + OFF;
/// `addi a0, a0, 0x123` and `ret`.
const STUB: [u32; 2] = [0x1235_0513, 0x0000_8067];
const ADD: u32 = 0x123;
const LEN: usize = 8;

type Cold = extern "C" fn(u32) -> u32;

fn stub_bytes() -> [u8; LEN] {
    let mut b = [0u8; LEN];
    b[..4].copy_from_slice(&STUB[0].to_le_bytes());
    b[4..].copy_from_slice(&STUB[1].to_le_bytes());
    b
}

/// Core 1, OP_KCOLD: a = [cfg, addr, function, argument]. Writes PMA entry `KCOLD_INDEX` (its own CSRs), `fence.i`s,
/// reads it back and, with a function, calls it. cfg 0 clears the entry (the probe's end). Reply [read back, result].
pub fn core1(a: [u32; 6]) -> [u32; 6] {
    hw::pma::write(pma::KCOLD_INDEX, a[0], a[1]);
    hw::pma::fence();
    let back = hw::pma::read(pma::KCOLD_INDEX) == (a[0], a[1]);
    let r = if a[2] != 0 {
        // SAFETY: core 0 copied a valid function there and dropped both ICaches (the probe's order); R+X for this hart now.
        let f: Cold = unsafe { core::mem::transmute(a[2] as usize) };
        f(a[3])
    } else {
        0
    };
    [back as u32, r, 0, 0, 0, 0]
}

/// After the PSRAM rows, with core 1 still up.
pub fn run(t: &mut Tally, psram_up: bool, core1: &mut Option<Link>) {
    begin("kcold");
    if !psram_up {
        return record(t, "kcold.mexec", Some(false), format_args!("PSRAM not up"));
    }
    let body = stub_bytes();
    let mut blob = [0u8; kcold::HEADER_LEN + LEN];
    let parsed = kcold::build(&body, &[0], &mut blob).and_then(|n| kcold::parse(&blob[..n]).ok());
    let Some(parsed) = parsed else {
        return record(t, "kcold.copy", Some(false), format_args!("blob did not build or parse"));
    };
    // SAFETY: KCOLD is kernel PSRAM nothing else uses, mapped, and the PSRAM entry is RWX (the lock is not written yet).
    let region = unsafe { core::slice::from_raw_parts_mut(BASE as *mut u8, LEN) };
    let mut table = kcold::Table::new();
    let installed = table.install(&parsed, region, BASE);
    // write back, then drop the range from both cores' L1 ICache (the ROM call covers both)
    // SAFETY: the cache controller, one caller (core 0's check flow); the range is the stub's own lines.
    let rc = unsafe { hw::cache::sync_icache(BASE, 128) };
    // SAFETY: mapped kernel PSRAM, 4-byte aligned.
    let (w0, w1) = unsafe { (hw::psram::map::uncached_read32(OFF), hw::psram::map::uncached_read32(OFF + 4)) };
    let copy = installed.is_ok() && rc == 0 && w0 == STUB[0] && w1 == STUB[1];
    record(
        t,
        "kcold.copy",
        Some(copy),
        format_args!(
            "install {installed:?}, cache sync rc {rc}, PSRAM words {w0:#010x} {w1:#010x} (want {:#010x} {:#010x})",
            STUB[0], STUB[1]
        ),
    );
    let Some((i, e)) = pma::kcold_lock(BASE as u32, palloc::KCOLD.1 as u64) else {
        return record(t, "kcold.mexec", Some(false), format_args!("kcold_lock refused the region"));
    };
    // the lock, on this hart: one entry, then this hart's fence.i
    hw::pma::write(i, e.cfg, e.addr);
    hw::pma::fence();
    let back0 = hw::pma::read(i) == (e.cfg, e.addr);
    let f_addr = table.addr(0);
    // SAFETY: the stub was copied and synced above and the entry is R+X for this hart; the table says where it is.
    let r0 = f_addr.map(|a| unsafe { core::mem::transmute::<usize, Cold>(a) }(0x1000));
    let r1 = core1
        .as_mut()
        .and_then(|l| l.call(smp::OP_KCOLD, [e.cfg, e.addr, f_addr.unwrap_or(0) as u32, 0x2000, 0, 0], 100))
        .map(|m| m.a);
    let ok = back0 && r0 == Some(0x1000 + ADD) && r1.is_some_and(|a| a[0] == 1 && a[1] == 0x2000 + ADD);
    record(
        t,
        "kcold.mexec",
        Some(ok),
        format_args!(
            "core 0: entry back {back0}, result {r0:x?}; core 1: {:x?} (want [1, {:#x}])",
            r1.map(|a| (a[0], a[1])),
            0x2000 + ADD
        ),
    );
    // after the lock an M store into the region must trap and change nothing
    let (code, same) = crate::bringup_map::store_fault(BASE, !STUB[0], || {
        // SAFETY: as above.
        unsafe { hw::psram::map::uncached_read32(OFF) == STUB[0] }
    });
    record(t, "kcold.mwx", Some(code == 7 && same), format_args!("store cause {code} (want 7), word unchanged {same}"));
    // the probe's lock goes again on both harts, so the rows after it see the kernel's table
    hw::pma::write(i, 0, 0);
    hw::pma::fence();
    let c1 = core1.as_mut().and_then(|l| l.call(smp::OP_KCOLD, [0, 0, 0, 0, 0, 0], 100)).map(|m| m.a[0]);
    record(t, "kcold.unlock", Some(hw::pma::read(i) == (0, 0) && c1 == Some(1)), format_args!("core 1 {c1:?}"));
}
