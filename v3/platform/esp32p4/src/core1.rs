//! Starting HP core 1 (#612 checkpoint 3), IDF's start_other_core sequence on the hw_ver1 registers, as #608 run 8
//! proved it on rev v1.0 (v3/probe-p4/src/core1.rs).
//!
//! ROM state (run 8): core 1 is held in reset (RST_EN0 bit 8 set) with its CPU clock off (SOC_CLK_CTRL0 bit 4 clear),
//! not stalled; its CLIC clock (bit 1) is already on. Rule (run 1): an M access from core 0 to core 1's CPU-subsystem
//! windows (its CLIC at 0x2081_0000) while core 1 is in reset stalls core 0 until reset. This module never touches
//! them, before or after the start: each core programs its own CLIC and CLINT compare through its own view.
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

/// Unstall, clock on, out of reset, then hand `entry` to the ROM. Returns the stall-bit polls it took, or None if
/// core 1 stayed stalled (then nothing else was done). `poll_limit` bounds that wait.
///
/// # Safety
/// `entry` must be code that is safe to run on hart 1 in M-mode with no stack (it sets up its own), and core 1
/// must still be in its ROM state (call this once per boot).
pub unsafe fn start(entry: usize, poll_limit: u32) -> Option<u32> {
    // esp_cpu_unstall(1): stall code 0xFF, then wait for the stalled bit to drop.
    let v = read32(PMU_SW_STALL);
    write32(PMU_SW_STALL, (v & !STALL_CODE_MASK) | STALL_CODE_RUN);
    let mut polls = 0;
    while read32(CORESTALLED_ST) & 2 != 0 {
        polls += 1;
        if polls >= poll_limit {
            return None;
        }
    }
    // cpu_utility_ll_enable_clock_and_reset_app_cpu(): clock on, then out of reset.
    let v = read32(CLK_CTRL0);
    if v & CORE1_CPU_CLK_EN == 0 {
        write32(CLK_CTRL0, v | CORE1_CPU_CLK_EN);
    }
    let v = read32(RST_EN0);
    if v & RST_EN_CORE1 != 0 {
        write32(RST_EN0, v & !RST_EN_CORE1);
    }
    // SAFETY (caller + ROM ABI): the documented ROM entry point at its esp32p4.rom.ld address, a C function of one u32.
    let set_boot: extern "C" fn(u32) = core::mem::transmute(ETS_SET_APPCPU_BOOT_ADDR);
    set_boot(entry as u32);
    Some(polls)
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
    let v = read32(PMU_SW_STALL);
    write32(PMU_SW_STALL, (v & !STALL_CODE_MASK) | STALL_CODE_STALL);
    (0..poll_limit).any(|_| read32(CORESTALLED_ST) & 2 != 0)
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
