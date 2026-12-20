//! Starting HP core 1 (#612 checkpoint 3), IDF's start_other_core sequence on the hw_ver1 registers, as #608 run 8
//! proved it on rev v1.0 (v3/probe-p4/src/core1.rs).
//!
//! ROM state (run 8): core 1 is held in reset (RST_EN0 bit 8 set) with its CPU clock off (SOC_CLK_CTRL0 bit 4 clear),
//! not stalled; its CLIC clock (bit 1) is already on. Rule (run 1): an M access from core 0 to core 1's CPU-subsystem
//! windows (its CLIC at 0x2081_0000) while core 1 is in reset stalls core 0 until reset. This module never touches
//! them, before or after the start: each core programs its own CLIC and CLINT compare through its own view.
//!
//! After a software system reset (#692) the LP domain keeps what the previous boot left: the ROM's app-CPU boot word
//! (`BOOT_ADDR_HP_CORE1`, LP_SYSTEM) and the PMU stall code. ROM `main` on hart 1 spins until that word is non-zero,
//! then jumps to it, so a core 1 that is not held in reset runs the previous boot's `_start1` against RAM the stage
//! is reloading. IDF never meets that state: `esp_restart_noos` resets and stalls core 1 and clears the word first.
//! `reclaim` puts core 1 back to the power-on state from whatever it finds, before the kernel relies on it.
use crate::mmio::{read32, write32};

/// HP_SYS_CLKRST_SOC_CLK_CTRL0_REG: bit 1 CORE1_CLIC_CLK_EN, bit 4 CORE1_CPU_CLK_EN.
const CLK_CTRL0: usize = 0x500E_6014;
const CORE1_CPU_CLK_EN: u32 = 1 << 4;
/// HP_SYS_CLKRST_HP_RST_EN0_REG: bit 8 RST_EN_CORE1_GLOBAL.
const RST_EN0: usize = 0x500E_60C0;
const RST_EN_CORE1: u32 = 1 << 8;
/// HP_SYSTEM_CPU_CORESTALLED_ST_REG: bit 1 core 1 stalled.
const CORESTALLED_ST: usize = 0x500E_5064;
/// PMU_CPU_SW_STALL_REG: [23:16] hpcore1_stall_code (0x86 stall, 0xFF run).
const PMU_SW_STALL: usize = 0x5011_5200;
const STALL_CODE_MASK: u32 = 0x00FF_0000;
const STALL_CODE_RUN: u32 = 0x00FF_0000;
/// ROM `void ets_set_appcpu_boot_addr(uint32_t)` (esp32p4.rom.ld): the ROM on core 1 waits for this word.
const ETS_SET_APPCPU_BOOT_ADDR: usize = 0x4FC0_00A8;
/// LP_SYSTEM_REG_BOOT_ADDR_HP_CORE1_REG (lp_system_reg.h hw_ver1, DR_REG_LP_SYS_BASE + 0x164): the word that ROM
/// stores (`ets_set_appcpu_boot_addr` is `sw a0, 0x164(0x5011_0000)`) and core 1's ROM `main` polls. LP domain:
/// a software system reset keeps it, like LP_STORE12/14 (bench #681).
const BOOT_ADDR_HP_CORE1: usize = 0x5011_0164;
/// LP_CLKRST_HPCPU_RESET_CTRL0_REG bit 29 HPCORE1_SW_RESET (write-trigger): IDF `esp_cpu_reset(1)`
/// (`cpu_utility_ll_reset_cpu`). Core 1 restarts in the ROM.
const HPCPU_RESET_CTRL0: usize = 0x5011_1014;
const HPCORE1_SW_RESET: u32 = 1 << 29;
/// LP_CLKRST_HPCPU_RESET_CTRL0_REG's neighbour at + 0x10 (LP_CLKRST base + 0x10): core 1's reset cause is [19:14],
/// its flag bit 20 (the ROM's `do_core1_wake` reads the same field). Read only, for the boot log.
const HPCPU_RESET_CAUSE: usize = 0x5011_1010;

/// The start registers, for the bench log.
#[derive(Clone, Copy, Debug)]
pub struct Regs {
    pub clk_ctrl0: u32,
    pub rst_en0: u32,
    pub pmu_sw_stall: u32,
    pub corestalled_st: u32,
}

pub fn regs() -> Regs {
    // SAFETY: clock, reset, PMU and HP_SYSTEM status registers of the whole chip (not core 1's own windows); reads
    // without side effects.
    unsafe {
        Regs {
            clk_ctrl0: read32(CLK_CTRL0),
            rst_en0: read32(RST_EN0),
            pmu_sw_stall: read32(PMU_SW_STALL),
            corestalled_st: read32(CORESTALLED_ST),
        }
    }
}

/// Whether core 1 is out of reset with its clock on (the only state in which its windows may be touched at all).
pub fn running() -> bool {
    let r = regs();
    r.clk_ctrl0 & CORE1_CPU_CLK_EN != 0 && r.rst_en0 & RST_EN_CORE1 == 0
}

/// The start steps a found register state needs (pure, host-tested), in IDF's `start_other_core` order: `unstall`
/// (`esp_cpu_unstall(1)`, a stall code other than 0xFF found: 0x86 is what a reset issued from core 0 leaves, #692),
/// then `clock_on` and `release` as `cpu_utility_ll_enable_clock_and_reset_app_cpu` (only the writes that change
/// something). There is no abort step: IDF's `cpu_utility_ll_unstall_cpu` waits on the stalled-status bit without a
/// bound; `start` bounds that wait (`UNSTALL_POLLS`) and only reports a bit still set, so no found state ends the start
/// early (review-692 L2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartPlan {
    pub unstall: bool,
    pub clock_on: bool,
    pub release: bool,
}

pub const fn start_plan(clk_ctrl0: u32, rst_en0: u32, pmu_sw_stall: u32) -> StartPlan {
    StartPlan {
        unstall: pmu_sw_stall & STALL_CODE_MASK != STALL_CODE_RUN,
        clock_on: clk_ctrl0 & CORE1_CPU_CLK_EN == 0,
        release: rst_en0 & RST_EN_CORE1 != 0,
    }
}

/// The stalled-bit poll bound for `start`: every bench start so far saw the bit clear at once (#612 and #681:
/// "unstalled after 0 polls"), so any real wait is short. 1000 reads of an HP_SYSTEM register take well under 1 ms
/// even at the 40 MHz ROM clock (tens of cycles each), so a bit that never drops costs a post-reset boot under 1 ms,
/// where 1,000,000 cost up to a second.
pub const UNSTALL_POLLS: u32 = 1000;

/// What `start` did and saw, for the boot log.
#[derive(Clone, Copy, Debug)]
pub struct Started {
    pub plan: StartPlan,
    /// PMU_CPU_SW_STALL as found.
    pub stall_found: u32,
    /// Polls of the stalled-status bit after the unstall (bounded by `poll_limit`).
    pub polls: u32,
    /// The stalled-status word if its core 1 bit was still set when the bounded poll ended (else 0). Logged, not fatal.
    pub still_stalled: u32,
}

/// Whether `reclaim` must reset core 1 (pure, host-tested): it is out of reset, so it may be running whatever the
/// previous boot left (the power-on state holds it in reset, RST_EN0 bit 8). The stage makes the same decision at its
/// entry (#695, `boot_core::esp32p4::core1_hold`, loader-only so not linkable here); the host test
/// `the_stage_and_the_kernel_decide_alike` holds the two copies equal.
pub const fn must_reclaim(rst_en0: u32) -> bool {
    rst_en0 & RST_EN_CORE1 == 0
}

/// RST_EN0 with core 1 held in reset, the other bits kept.
pub const fn rst_en0_held(rst_en0: u32) -> u32 {
    rst_en0 | RST_EN_CORE1
}

/// What `reclaim` found, for the boot log (#692).
#[derive(Clone, Copy, Debug)]
pub struct Found {
    pub regs: Regs,
    /// The ROM's app-CPU boot word as found (0 after a power-on; the previous boot's entry after a software reset).
    pub boot_addr: u32,
    /// LP_CLKRST's reset-cause word as found (core 1's cause in [19:14]).
    pub reset_cause: u32,
    /// Core 1 was out of reset and `reclaim` reset it.
    pub reset: bool,
    /// The CPU clock tree as found (`clock::tree`): source word, cpu, mem/sys and apb dividers.
    pub clock: [u32; 4],
}

/// Return core 1 to its power-on state from any prior state (#692): the ROM's boot word cleared, so a core 1 that
/// restarts waits in the ROM instead of jumping to a stale entry; and, if core 1 is out of reset, IDF's reset of it
/// (`esp_cpu_reset(1)`, the LP_CLKRST pulse that is safe while it runs), then held in reset (RST_EN0 bit 8) as the
/// ROM leaves it. Idempotent; after a power-on it only rewrites the zero boot word.
///
/// # Safety
/// Core 0 only, and core 1 not started in this boot (`start` not yet called): this resets whatever core 1 runs.
pub unsafe fn reclaim() -> Found {
    unsafe {
        // LP_SYSTEM's boot word, LP_CLKRST's reset control and cause, and the HP clock/reset registers of the whole chip
        // (not core 1's own windows, which are never touched). Clearing the word only makes a restarting core 1 wait in
        // the ROM; resetting core 1 is what IDF does before every restart.
        let found = Found {
            regs: regs(),
            boot_addr: read32(BOOT_ADDR_HP_CORE1),
            reset_cause: read32(HPCPU_RESET_CAUSE),
            reset: false,
            clock: crate::clock::tree(),
        };
        write32(BOOT_ADDR_HP_CORE1, 0);
        if !must_reclaim(found.regs.rst_en0) {
            return found;
        }
        let v = read32(HPCPU_RESET_CTRL0);
        write32(HPCPU_RESET_CTRL0, v | HPCORE1_SW_RESET);
        write32(RST_EN0, rst_en0_held(read32(RST_EN0)));
        Found { reset: true, ..found }
    }
}

/// Unstall, clock on, out of reset, then hand `entry` to the ROM, in IDF's `start_other_core` order. The stalled-status
/// bit is polled at most `poll_limit` times after the unstall and only reported (`Started::still_stalled`): IDF waits
/// on it unbounded, but it may stay set while core 1 is held in reset (a boot after `prepare_system_reset` left stall
/// code 0x86), so the start goes on and the UP decides (#692).
///
/// # Safety
/// `entry` must be code that is safe to run on hart 1 in M-mode with no stack (it sets up its own), and core 1
/// must still be in its ROM state (call this once per boot). It calls `reclaim` first, so a software system reset's
/// leftovers (#692) are cleared even when nothing else did.
pub unsafe fn start(entry: usize, poll_limit: u32) -> Started {
    unsafe {
        // The caller's contract (core 1 still in its ROM state, not started this boot) is reclaim's.
        reclaim();
        let stall_found = read32(PMU_SW_STALL);
        let plan = start_plan(read32(CLK_CTRL0), read32(RST_EN0), stall_found);
        // esp_cpu_unstall(1): stall code 0xFF (written always: it is idempotent).
        write32(PMU_SW_STALL, (read32(PMU_SW_STALL) & !STALL_CODE_MASK) | STALL_CODE_RUN);
        let mut polls = 0;
        while read32(CORESTALLED_ST) & 2 != 0 && polls < poll_limit {
            polls += 1;
        }
        let st = read32(CORESTALLED_ST);
        let still_stalled = if st & 2 != 0 { st } else { 0 };
        // cpu_utility_ll_enable_clock_and_reset_app_cpu(): clock on, then out of reset.
        if plan.clock_on {
            write32(CLK_CTRL0, read32(CLK_CTRL0) | CORE1_CPU_CLK_EN);
        }
        if plan.release {
            write32(RST_EN0, read32(RST_EN0) & !RST_EN_CORE1);
        }
        // SAFETY (caller + ROM ABI): the documented ROM entry point at its esp32p4.rom.ld address, a C function of one u32.
        let set_boot: extern "C" fn(u32) = core::mem::transmute(ETS_SET_APPCPU_BOOT_ADDR);
        set_boot(entry as u32);
        Started { plan, stall_found, polls, still_stalled }
    }
}

/// PMU stall code for HP core 1 that stops it (IDF `esp_cpu_stall`, `pmu_ll_hp_set_sw_stall_code` 0x86).
const STALL_CODE_STALL: u32 = 0x0086_0000;

/// Stall core 1 where it is (IDF esp_cpu_stall(1)): stall code 0x86, then poll the stalled bit. Returns whether the
/// bit was seen within `poll_limit` polls. False is not proof core 1 runs: the bit stays clear when the core was in
/// wfi (IDF cpu_utility_ll.h), so callers report it as unknown. Fail-closed use (#617 review M1): core 1 stops running
/// U code before core 0 reuses memory core 1 may still be using. Never undone in this boot.
///
/// # Safety
/// Core 1 must have been started (`start`); whatever it was doing stops mid-instruction stream, so nothing may wait on
/// it afterwards.
pub unsafe fn stall(poll_limit: u32) -> bool {
    unsafe {
        let v = read32(PMU_SW_STALL);
        write32(PMU_SW_STALL, (v & !STALL_CODE_MASK) | STALL_CODE_STALL);
        (0..poll_limit).any(|_| read32(CORESTALLED_ST) & 2 != 0)
    }
}

/// What `prepare_system_reset` may do on `hart` (pure, host-tested): on core 0, IDF `esp_restart_noos`'s other-core
/// half (reset core 1, stall it) and the clock restore; on core 1, neither (review-692 L1). IDF's restart from core 1
/// needs its own order (stall core 0, then at the very end reset(0), unstall(0), reset(1)) and today no reset is
/// issued from core 1 (`health::reset_or_halt` runs on core 0); a core 1 that ever does only clears the boot word,
/// and `reclaim` at the next boot covers core 1 and its clock-switch path covers the CPU clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetPrep {
    /// Pulse HPCORE1_SW_RESET and write core 1's stall code 0x86 (`esp_cpu_reset(1)`, `esp_cpu_stall(1)`).
    pub quiesce_core1: bool,
    /// `clock::cpu_to_default_for_reset` (IDF `rtc_clk_cpu_set_to_default_config`).
    pub clock_default: bool,
}

pub const fn reset_prep(hart: usize) -> ResetPrep {
    let core0 = hart == 0;
    ResetPrep { quiesce_core1: core0, clock_default: core0 }
}

/// IDF `esp_restart_noos` before a software system reset (#692), the parts the reset itself keeps: the ROM's app-CPU
/// boot word cleared (`ets_set_appcpu_boot_addr(0)`, always), then, on core 0 (`reset_prep`), core 1 reset and
/// stalled, and the CPU clock back to its power-on state. The bench showed what this undoes: core 1 out of reset after
/// the reset (RST_EN0 was 0, not 0x100), the CPU still on CPLL (360 MHz before the kernel's switch). The stall code
/// 0x86 survives the reset; `start` writes 0xFF and does not depend on the stalled bit.
///
/// # Safety
/// Either hart, with nothing to come back to: the reset must follow at once.
pub unsafe fn prepare_system_reset() {
    unsafe {
        write32(BOOT_ADDR_HP_CORE1, 0);
        // The host build (tests) has no mhartid and never runs this; the badge reads the hart, never takes it from a caller.
        #[cfg(target_arch = "riscv32")]
        let hart = crate::trap::mhartid() as usize;
        #[cfg(not(target_arch = "riscv32"))]
        let hart = 0;
        let p = reset_prep(hart);
        if p.quiesce_core1 {
            let v = read32(HPCPU_RESET_CTRL0);
            write32(HPCPU_RESET_CTRL0, v | HPCORE1_SW_RESET);
            let v = read32(PMU_SW_STALL);
            write32(PMU_SW_STALL, (v & !STALL_CODE_MASK) | STALL_CODE_STALL);
        }
        if p.clock_default {
            crate::clock::cpu_to_default_for_reset();
        }
    }
}

/// The ROM's app-CPU boot word as it is now, for a failure line.
pub fn boot_addr() -> u32 {
    // SAFETY: an LP_SYSTEM register, a read without side effects.
    unsafe { read32(BOOT_ADDR_HP_CORE1) }
}

// The cross-core doorbell (#659 phase 2e): IDF's crosscore interrupt. HP_SYSTEM_CPU_INT_FROM_CPU_n drives interrupt
// source FROM_CPU_INTRn while it holds 1 (a level; IDF crosscore_int_ll.h raises it with 1 and its ISR clears it with
// 0). Each hart routes the source for itself (n = its hartid) through its own interrupt matrix to one CLIC line of its
// own; both harts reach both registers (HP_SYSTEM and the matrices are peripherals, not core-local windows), so the
// other hart rings and this one clears.

/// HP_SYSTEM_CPU_INT_FROM_CPU_0_REG and _1_REG (hw_ver1 hp_system_reg.h, DR_REG_HP_SYS_BASE + 0x10 / + 0x14).
const FROM_CPU: [usize; 2] = [0x500E_5010, 0x500E_5014];
/// INTERRUPT_CORE{0,1}_CPU_INT_FROM_CPU_{0,1}_MAP_REG (hw_ver1 interrupt_core0_reg.h + 0x13c / + 0x140; core 1's
/// matrix is DR_REG_INTERRUPT_CORE1_BASE = core 0's + 0x800): hart n's map of source FROM_CPU_INTRn.
const MAP: [usize; 2] = [0x500D_6000 + 0x13C, 0x500D_6800 + 0x140];
/// Hart `hart`'s doorbell map register (intmtx.rs checks it against its own table).
pub const fn doorbell_map(hart: usize) -> Option<usize> {
    if hart < MAP.len() {
        Some(MAP[hart])
    } else {
        None
    }
}
/// The map field (bits 5:0) holds the CLIC id itself, the external line + 16 (IDF `intr_matrix_route` adds
/// RV_EXTERNAL_INT_OFFSET before `interrupt_clic_ll_route` writes it).
const MAP_MASK: u32 = 0x3F;
/// The doorbell's CLIC id on both harts: external line 24, used by nothing else in the kernel.
pub const DOORBELL_LINE: usize = 16 + 24;

/// Route hart `hart`'s doorbell source to `DOORBELL_LINE` in that hart's matrix, the line masked, level, mode M, at
/// the tick's level. Returns whether the map read back. Call it on hart `hart` (it configures this core's CLIC).
pub fn doorbell_route(hart: usize) -> bool {
    let Some(&map) = MAP.get(hart) else { return false };
    crate::clic::configure(DOORBELL_LINE, crate::clic::ATTR_M_LEVEL, crate::clic::CTL_MAX);
    // SAFETY: this hart's matrix entry for its own doorbell source; nothing else routes that source.
    unsafe {
        crate::mmio::modify32(map, MAP_MASK, DOORBELL_LINE as u32);
        read32(map) & MAP_MASK == DOORBELL_LINE as u32
    }
}

/// Ring hart `hart`'s doorbell (the other hart's, or this hart's own in its boot probe). The caller orders the
/// message it announces before this store.
pub fn doorbell_ring(hart: usize) {
    if let Some(&r) = FROM_CPU.get(hart) {
        // SAFETY: the crosscore register of `hart`; a store only raises its interrupt source.
        unsafe { write32(r, 1) };
    }
}

/// Clear this hart's doorbell (`hart` is its hartid) and read the register back, so the clear has reached it before
/// the caller reads its queues.
pub fn doorbell_clear(hart: usize) {
    if let Some(&r) = FROM_CPU.get(hart) {
        // SAFETY: as `doorbell_ring`; the read has no side effects.
        unsafe {
            write32(r, 0);
            let _ = read32(r);
        }
    }
}

/// The doorbell line is up in this hart's CLIC.
pub fn doorbell_pending() -> bool {
    crate::clic::line(DOORBELL_LINE)[0] & 1 != 0
}

/// Let the doorbell wake this hart's `wfi` (and, with MIE set, interrupt it: callers enable it only where MIE is clear).
pub fn doorbell_enable(on: bool) {
    crate::clic::set_enabled(DOORBELL_LINE, on);
}

/// The stage's copy of the decision (#695), compiled into the host tests only. boot-core's `esp32p4` module is behind
/// its `loader` feature (sha2), which the kernel's dependency leaves off; the file itself is dependency-free.
#[cfg(test)]
#[path = "../../../boot/boot-core/src/esp32p4.rs"]
mod stage_esp32p4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stage_and_the_kernel_decide_alike() {
        // review-695 L1: one decision in two crates. Every bit alone and with bit 8, plus the bench captures.
        assert_eq!(stage_esp32p4::RST_EN_CORE1, RST_EN_CORE1);
        let singles = (0..32).flat_map(|b| {
            let bit = 1u32 << b;
            [bit, bit | RST_EN_CORE1, !bit, !bit & !RST_EN_CORE1]
        });
        for v in [0, u32::MAX, PO_RST, 0x0000_0A01].into_iter().chain(singles) {
            let stage = stage_esp32p4::core1_hold(v);
            assert_eq!(stage.is_some(), must_reclaim(v), "{v:#x}");
            if let Some(held) = stage {
                assert_eq!(held, rst_en0_held(v), "{v:#x}");
            }
        }
    }

    // The power-on capture (#612): clk_ctrl0=0xe6df97af rst_en0=0x00000100, and after the start 0xe6df97bf / 0.
    const PO_CLK: u32 = 0xE6DF_97AF;
    const PO_RST: u32 = 0x0000_0100;
    const PO_STALL: u32 = 0;

    #[test]
    fn a_reset_from_core_0_leaves_stall_code_0x86_and_the_start_still_runs_in_full() {
        // prepare_system_reset on core 0 stalls core 1 (0x86 in [23:16]); the PMU keeps it, and the HP side may hold
        // core 1 in reset or not. Either way: unstall, clock on if off, release if held. No step aborts.
        let stall = 0x0086_0000;
        assert_eq!(start_plan(PO_CLK, PO_RST, stall), StartPlan { unstall: true, clock_on: true, release: true });
        assert_eq!(
            start_plan(PO_CLK | CORE1_CPU_CLK_EN, rst_en0_held(0), stall | 0xFF00_0000),
            StartPlan { unstall: true, clock_on: false, release: true },
            "core 0's own stall code (bits 31:24) does not count"
        );
    }

    #[test]
    fn power_on_state_needs_no_reclaim_and_a_full_start() {
        assert!(!must_reclaim(PO_RST));
        assert_eq!(start_plan(PO_CLK, PO_RST, PO_STALL), StartPlan { unstall: true, clock_on: true, release: true });
    }

    #[test]
    fn a_core_1_left_running_is_reclaimed_back_to_the_power_on_start() {
        // What a reset that does not put core 1 back in reset leaves (#692): clock on, out of reset.
        let (clk, rst) = (0xE6DF_97BF, 0);
        assert!(must_reclaim(rst));
        let held = rst_en0_held(rst);
        assert_eq!(held, PO_RST);
        assert!(!must_reclaim(held), "reclaim is idempotent");
        // Clock already on: only the release remains, the same final writes as from power-on.
        assert_eq!(start_plan(clk, held, 0x00FF_0000), StartPlan { unstall: false, clock_on: false, release: true });
    }

    #[test]
    fn out_of_reset_with_the_clock_off_is_reclaimed_too() {
        assert!(must_reclaim(0));
        assert_eq!(start_plan(PO_CLK, rst_en0_held(0), 0), StartPlan { unstall: true, clock_on: true, release: true });
    }

    #[test]
    fn reset_prep_only_from_core_0_and_never_on_its_own_hart() {
        // Core 0 (the only caller today): core 1 reset and stalled, the clock back to default, as IDF.
        assert_eq!(reset_prep(0), ResetPrep { quiesce_core1: true, clock_default: true });
        // Core 1 never resets or stalls itself, and leaves core 0 and the clock alone (review-692 L1).
        assert_eq!(reset_prep(1), ResetPrep { quiesce_core1: false, clock_default: false });
    }

    #[test]
    fn holding_core_1_keeps_the_other_reset_bits() {
        assert_eq!(rst_en0_held(0xFFFF_FEFF), 0xFFFF_FFFF);
        assert_eq!(rst_en0_held(0x0000_0400), 0x0000_0500);
    }
}
