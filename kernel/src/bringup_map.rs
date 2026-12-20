//! The memory map rows (#662, check image): `map.table` (both halves) checks the link boundaries against `hw::mem`
//! and the live PMA table against the plan and the alias rule; `map.nc-store` (check-a, after the PSRAM rows: the
//! store needs its page mapped, so only PMA can stop it) makes a deliberate M store through the uncached PSRAM alias,
//! which must trap. The const asserts tie the kcore
//! constants to the platform map at no image cost; `docs/v3-memory-map.md` names every assert.
use crate::bringup::{begin, record};
use crate::mtrap;
use crate::platform::hw;
use hw::mem as m;
use lichen_kcore::check::Tally;
use lichen_kcore::{l2, palloc, pma, slots};

const _: () = assert!(m::UDATA == slots::SLOT_DATA && m::SLOTS_BASE == slots::SLOT_TEXT);
const _: () = assert!(m::NOLOAD_LIMIT == slots::NOLOAD_LIMIT && m::NOLOAD_LIMIT == l2::carve_start(256 << 10));
const _: () = assert!(m::L2MEM_END == l2::L2MEM_END && m::L2MEM_BASE == pma::L2MEM_BASE as usize);
const _: () = assert!(m::PSRAM_CACHED == palloc::CACHED_BASE && m::PSRAM_CACHED == pma::PSRAM_BASE as usize);
const _: () = assert!(m::PSRAM_UNCACHED == palloc::UNCACHED_BASE && m::PSRAM_UNCACHED == pma::PSRAM_NC_BASE as usize);

/// A mapped PSRAM offset no arena hands out (the kernel spare, above FB1 and below kcold): the store target. Moved from
/// 0x50_0000 for the framebuffer (#684), then from 0x53_0000, now the exec arena, for the static-first map (#748).
const SCRATCH: usize = 0x23_0000;
const STORE_FAULT: u16 = 7;
const fn outside(a: (usize, usize)) -> bool {
    SCRATCH + 4 <= a.0 || SCRATCH >= a.0 + a.1
}
const _: () = assert!(outside(palloc::EXEC_ARENA) && outside(palloc::DATA_ARENA), "the store target is in an arena");
const _: () = assert!(SCRATCH + 4 <= hw::psram::map::EXCLUDED_START, "the store target must be mapped (#620 hole)");
const _: () = assert!(outside(palloc::DISPLAY_FB), "the store target is on the display framebuffer (#684)");
const _: () = assert!(outside(palloc::DISPLAY_FB1), "the store target is on the second framebuffer (#748)");
const _: () = assert!(
    SCRATCH >= palloc::KERNEL_SPARE.0 && SCRATCH + 4 <= palloc::KERNEL_SPARE.0 + palloc::KERNEL_SPARE.1,
    "the store target is not in the kernel spare (#748)"
);
// The hostile `kpsram` rows' target (bringup_hostile.rs, the spare's base) is mapped kernel PSRAM in no arena, and not
// the scratch word (#748).
const _: () = assert!(
    palloc::KERNEL_SPARE.0 >= palloc::KERNEL_PSRAM.0
        && palloc::KERNEL_SPARE.0 + palloc::KERNEL_SPARE.1 <= palloc::KERNEL_PSRAM.0 + palloc::KERNEL_PSRAM.1
        && palloc::KERNEL_SPARE.0 + 4 <= SCRATCH
);
// The framebuffer (#684): the platform map and kcore agree, it is in kernel PSRAM and outside both arenas.
const _: () = assert!(m::PSRAM_DISPLAY_FB.0 == palloc::DISPLAY_FB.0 && m::PSRAM_DISPLAY_FB.1 == palloc::DISPLAY_FB.1);
const _: () =
    assert!(m::PSRAM_DISPLAY_FB1.0 == palloc::DISPLAY_FB1.0 && m::PSRAM_DISPLAY_FB1.1 == palloc::DISPLAY_FB1.1);
const _: () =
    assert!(m::PSRAM_DISPLAY_FB.0.is_multiple_of(hw::psram::map::PAGE_BYTES) && m::FB_BYTES == palloc::FB_BYTES);
const fn apart(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 + a.1 <= b.0 || b.0 + b.1 <= a.0
}
const _: () = assert!(apart(palloc::DISPLAY_FB, palloc::EXEC_ARENA) && apart(palloc::DISPLAY_FB, palloc::DATA_ARENA));
const _: () = assert!(apart(palloc::DISPLAY_FB1, palloc::EXEC_ARENA) && apart(palloc::DISPLAY_FB1, palloc::DATA_ARENA));
const _: () = assert!(apart(palloc::DISPLAY_FB, palloc::DISPLAY_FB1));
const _: () = assert!(
    palloc::DISPLAY_FB.0 >= palloc::KERNEL_PSRAM.0
        && palloc::DISPLAY_FB.0 + palloc::DISPLAY_FB.1 <= palloc::KERNEL_PSRAM.0 + palloc::KERNEL_PSRAM.1
);

core::arch::global_asm!(
    r#"
    .section .text, "ax"
    .option push
    .option norvc
    .balign 4
# map_mstore(addr, value): one M-mode word store the bring-up arms `expect_fault` for; the handler skips it.
    .global map_mstore
map_mstore:
    .global map_mstore_at
map_mstore_at:
    sw a1, 0(a0)
    fence
    ret
    .option pop
"#
);

unsafe extern "C" {
    static _load_start: u8;
    static _load_end: u8;
    static _noload_start: u8;
    static _noload_end: u8;
    static _udata: u8;
    static _ram_text_start: u8;
    static _ram_text_end: u8;
    static map_mstore_at: u8;
    fn map_mstore(addr: usize, value: u32);
}

fn addr(s: &u8) -> usize {
    s as *const u8 as usize
}

/// Both halves, right after the PMA is programmed: the link bounds and the live PMA table.
pub fn table(t: &mut Tally) {
    begin("map");
    let (l, p, a) = (layout(), pma_plan(), pma::alias_rule_ok(&live_pma()));
    record(t, "map.table", Some(l && p && a), format_args!("layout {l} pma plan {p} alias rule {a}"));
}

/// Every link boundary inside its `hw::mem` region (the ld ASSERTs again, on the image that runs).
fn layout() -> bool {
    // SAFETY: linker symbols; only their addresses are used.
    let s = unsafe {
        [&_load_start, &_ram_text_start, &_ram_text_end, &_load_end, &_noload_start, &_noload_end, &_udata].map(addr)
    };
    s[0] == m::LOAD_BASE
        && s[0] < s[1]
        && s[1] < s[2]
        && s[2] <= s[3]
        && s[3] <= m::LOAD_LIMIT
        && s[4] == m::NOLOAD_BASE
        && s[5] <= m::KERNEL_NOLOAD_LIMIT
        && s[6] == m::UDATA
}

fn live_pma() -> [pma::Entry; pma::ENTRIES] {
    core::array::from_fn(|i| {
        let (cfg, addr) = hw::pma::read(i);
        pma::Entry { cfg, addr }
    })
}

/// The live table holds the plan, and (with `alias_rule_ok`) keeps the alias rule. That the plan changes no L2
/// cacheability (so programming it needs no L2 maintenance) is a property of the plan, proven by the kcore host tests.
fn pma_plan() -> bool {
    let live = live_pma();
    pma::kernel_entries().iter().all(|&(i, e)| live[i] == e)
}

/// One armed M word store at `addr` (`expect_fault`): the cause of the trap it took (0xFFF: none) and whether `unchanged`
/// still holds afterwards. The KCOLD probe's W^X row (#793).
pub fn store_fault(addr: usize, value: u32, unchanged: impl FnOnce() -> bool) -> (u16, bool) {
    // SAFETY: a linker symbol; only its address is used.
    let pc = unsafe { self::addr(&map_mstore_at) } as u32;
    mtrap::expect_fault(pc);
    // SAFETY: the armed handler skips the store if it faults; the caller names a word whose change it can tolerate.
    unsafe { map_mstore(addr, value) };
    let c = mtrap::take_caught();
    (c.map_or(0xFFF, |c| lichen_kcore::trap::decode(c.cause).code), unchanged())
}

/// check-a, after the PSRAM rows: M stores through the uncached PSRAM alias trap (PMA entry 6) and change nothing; M
/// reads there still work. Without PSRAM mapped even the read would fault unarmed, so the row only reports.
pub fn nc_store(t: &mut Tally, psram_up: bool) {
    if !psram_up {
        return record(t, "map.nc-store", Some(false), format_args!("PSRAM not up"));
    }
    let a = m::PSRAM_UNCACHED + SCRATCH;
    // SAFETY: a mapped PSRAM page no allocator owns; the read is the memory itself.
    let before = unsafe { hw::psram::map::uncached_read32(SCRATCH) };
    // SAFETY: a linker symbol; only its address is used.
    let pc = unsafe { addr(&map_mstore_at) } as u32;
    mtrap::expect_fault(pc);
    // SAFETY: the armed handler skips the store if it faults; if it lands, it hits the unowned scratch word only.
    unsafe { map_mstore(a, !before) };
    let c = mtrap::take_caught();
    // SAFETY: as above.
    let after = unsafe { hw::psram::map::uncached_read32(SCRATCH) };
    // No fault reads as code 0xFFF.
    let (code, epc, tval) = c.map_or((0xFFF, 0, 0), |c| (lichen_kcore::trap::decode(c.cause).code, c.epc, c.tval));
    let ok = code == STORE_FAULT && epc == pc && tval == a as u32 && after == before;
    record(t, "map.nc-store", Some(ok), format_args!("code {code} tval {tval:#x} word {before:#x} {after:#x}"));
}
