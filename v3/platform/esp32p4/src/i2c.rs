//! I2C0, the badge's main bus (#629): the carrier's TCA8418 keyboard (0x34), BMI270 (0x69) and BME690 (0x76) on SDA
//! GPIO18 and SCL GPIO20, with the pull-ups R5/R6 on the carrier. Master mode only, one transaction at a time, 7-bit
//! addresses. Registers from `soc/esp32p4/register/hw_ver1/soc/i2c_reg.h` and the HP_SYS_CLKRST words IDF's
//! `i2c_ll.h` writes. What a transaction becomes (commands, FIFO bytes, timing) is `lichen_kcore::i2c`; this file
//! only writes it.
//!
//! The crate that owns HP_SYS_CLKRST words is a single writer (the boot core), as in uart.rs: `init` is core 0's.
use crate::gpio::{self, sig, Drive, Oen, Pad, Pull};
use crate::mmio::{modify32, read32, write32};
use lichen_kcore::i2c::{self, Events, Plan, Timing, Txn};

pub const SDA_PIN: u32 = 18;
pub const SCL_PIN: u32 = 20;
/// The controller's source clock: the 40 MHz crystal (CLK_SRC_SEL 0), which runs from reset.
pub const SOURCE_HZ: u32 = 40_000_000;

const BASE: usize = 0x500C_4000; // DR_REG_I2C0_BASE (HPPERIPH1 0x500C0000 + 0x4000)
const SCL_LOW: usize = BASE;
const CTR: usize = BASE + 0x04;
const TO: usize = BASE + 0x0C;
const FIFO_CONF: usize = BASE + 0x18;
const DATA: usize = BASE + 0x1C;
const INT_RAW: usize = BASE + 0x20;
const INT_CLR: usize = BASE + 0x24;
const INT_ENA: usize = BASE + 0x28;
const SDA_HOLD: usize = BASE + 0x30;
const SDA_SAMPLE: usize = BASE + 0x34;
const SCL_HIGH: usize = BASE + 0x38;
const START_HOLD: usize = BASE + 0x40;
const RSTART_SETUP: usize = BASE + 0x44;
const STOP_HOLD: usize = BASE + 0x48;
const STOP_SETUP: usize = BASE + 0x4C;
const FILTER: usize = BASE + 0x50;
const COMD0: usize = BASE + 0x58;
const SCL_SP_CONF: usize = BASE + 0x80;

// CTR: MS_MODE bit 4, TRANS_START bit 5, CLK_EN bit 8, FSM_RST bit 10, CONF_UPGATE bit 11. SDA/SCL_FORCE_OUT (bits 0, 1)
// stay 0: open drain, the controller only pulls low.
const CTR_MS_MODE: u32 = 1 << 4;
const CTR_TRANS_START: u32 = 1 << 5;
const CTR_CLK_EN: u32 = 1 << 8;
const CTR_FSM_RST: u32 = 1 << 10;
const CTR_UPGATE: u32 = 1 << 11;
// FIFO_CONF: RX_FIFO_RST bit 12, TX_FIFO_RST bit 13.
const FIFO_RST: u32 = 3 << 12;
// INT bits: ARBITRATION_LOST 5, TRANS_COMPLETE 7, TIME_OUT 8, NACK 10.
const INT_ARB: u32 = 1 << 5;
const INT_COMPLETE: u32 = 1 << 7;
const INT_TIMEOUT: u32 = 1 << 8;
const INT_NACK: u32 = 1 << 10;
const INT_ALL: u32 = 0x3FFF;
const INT_ENDS: u32 = INT_ARB | INT_COMPLETE | INT_TIMEOUT | INT_NACK;
// TO: TIME_OUT_VALUE [4:0], TIME_OUT_EN bit 5. FILTER: SCL thres [3:0], SDA thres [7:4], SCL en bit 8, SDA en bit 9.
const TO_EN: u32 = 1 << 5;
// Ignore glitches up to 7 source clocks, as v2 did (glitch_ignore_cnt 7).
const FILTER_ON: u32 = 7 | 7 << 4 | 3 << 8;
// HP_SYS_CLKRST (0x500E6000): SOC_CLK_CTRL2 +0x1C I2C0_APB_CLK_EN bit 12; HP_RST_EN1 +0xC4 RST_EN_I2C0 bit 22;
// PERI_CLK_CTRL10 +0x40: I2C0_CLK_SRC_SEL bit 0 (0 XTAL), I2C0_CLK_EN bit 1, DIV_NUM [9:2], DIV_NUMERATOR [17:10],
// DIV_DENOMINATOR [25:18].
const SOC_CLK_CTRL2: usize = 0x500E_601C;
const HP_RST_EN1: usize = 0x500E_60C4;
const PERI_CLK_CTRL10: usize = 0x500E_6040;
const APB_CLK_EN: u32 = 1 << 12;
const RST_I2C0: u32 = 1 << 22;
const CLK_EN: u32 = 1 << 1;
const CLK_MASK: u32 = 1 | CLK_EN | 0xFF << 2 | 0xFF << 10 | 0xFF << 18;
/// SCL pulses to free a slave that holds SDA low mid-byte (a load-ram restart can cut a transfer anywhere).
const CLEAR_PULSES: u32 = 9;
const UPDATE_POLLS: u32 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// The bus clock cannot be made from the crystal.
    Clock,
    /// A pad is not routable.
    Pin,
    /// SDA or SCL still reads low after the bus clear: a slave or the board holds the line.
    BusStuck,
    /// The controller did not latch its configuration.
    Update,
}

fn pads() -> Result<(), InitError> {
    let pad = Pad { input: true, pull: Pull::Up, drive: Drive::Cap2 };
    for (p, s) in [(SDA_PIN, sig::I2C0_SDA), (SCL_PIN, sig::I2C0_SCL)] {
        gpio::configure_pad(p, pad).map_err(|_| InitError::Pin)?;
        gpio::open_drain(p, true).map_err(|_| InitError::Pin)?;
        gpio::route_output(p, s, Oen::Peripheral, false).map_err(|_| InitError::Pin)?;
        gpio::route_input(p, s, false).map_err(|_| InitError::Pin)?;
    }
    Ok(())
}

/// Free a slave that holds SDA low: SCL pulses as plain open-drain GPIO (the pad pulls low or lets go), then a STOP.
/// The pads must not yet belong to the controller. True when SDA ends high.
fn bus_clear() -> bool {
    let pad = Pad { input: true, pull: Pull::Up, drive: Drive::Cap2 };
    let _ = (gpio::configure_pad(SDA_PIN, pad), gpio::configure_pad(SCL_PIN, pad));
    let low = |p: u32, v: bool| if v { gpio::output_disable(p) } else { gpio::output(p, false) };
    let wait = || crate::uart::spin(2_000);
    for _ in 0..CLEAR_PULSES {
        if gpio::level_in(SDA_PIN) {
            break;
        }
        low(SCL_PIN, true);
        wait();
        low(SCL_PIN, false);
        wait();
    }
    // STOP: SDA rises while SCL is high.
    low(SDA_PIN, false);
    wait();
    low(SCL_PIN, true);
    wait();
    low(SDA_PIN, true);
    wait();
    gpio::level_in(SDA_PIN) && gpio::level_in(SCL_PIN)
}

fn latch() -> bool {
    // SAFETY: I2C0 CTR; CONF_UPGATE self-clears once the configuration registers are latched.
    unsafe {
        modify32(CTR, 0, CTR_UPGATE);
        for _ in 0..UPDATE_POLLS {
            if read32(CTR) & CTR_UPGATE == 0 {
                return true;
            }
        }
    }
    false
}

fn set_timing(t: &Timing) {
    // SAFETY: I2C0 timing registers, written once while no transfer runs. The minus-ones are IDF's
    // `i2c_ll_master_set_bus_timing`; high and wait-high are written as calculated.
    unsafe {
        modify32(PERI_CLK_CTRL10, CLK_MASK, CLK_EN | (t.clkm_div - 1) << 2);
        write32(SCL_LOW, t.scl_low - 1);
        write32(SCL_HIGH, t.scl_high | t.scl_wait_high << 9);
        write32(SDA_HOLD, t.sda_hold - 1);
        write32(SDA_SAMPLE, t.sda_sample - 1);
        write32(RSTART_SETUP, t.setup - 1);
        write32(STOP_SETUP, t.setup - 1);
        write32(START_HOLD, t.hold - 1);
        write32(STOP_HOLD, t.hold - 1);
        write32(TO, t.tout | TO_EN);
        write32(FILTER, FILTER_ON);
    }
}

/// Bring the controller up at `bus_hz`: clocks, reset, a bus clear when a slave holds SDA, the pads, the timing, the
/// FIFOs. Never touches GPIO12 (C6 EN and the keyboard's reset): `gpio::routable` refuses it.
pub fn init(bus_hz: u32) -> Result<(), InitError> {
    let t = i2c::timing(SOURCE_HZ, bus_hz).ok_or(InitError::Clock)?;
    if !bus_clear() {
        return Err(InitError::BusStuck);
    }
    pads()?;
    // SAFETY: HP_SYS_CLKRST words (read-modify-write of this controller's bits, boot core the single writer, as uart.rs)
    // and I2C0's own registers, in IDF's order: bus clock, reset pulse, mode, FIFOs.
    unsafe {
        modify32(SOC_CLK_CTRL2, 0, APB_CLK_EN);
        modify32(HP_RST_EN1, 0, RST_I2C0);
        modify32(HP_RST_EN1, RST_I2C0, 0);
        write32(INT_ENA, 0);
        write32(CTR, CTR_MS_MODE | CTR_CLK_EN);
        write32(FIFO_CONF, read32(FIFO_CONF) | FIFO_RST);
        write32(FIFO_CONF, read32(FIFO_CONF) & !FIFO_RST);
        write32(INT_CLR, INT_ALL);
    }
    set_timing(&t);
    if latch() {
        Ok(())
    } else {
        Err(InitError::Update)
    }
}

/// Load `t` and start it. The previous transfer must have ended (`events` or the owner's deadline), else call `abort`.
pub fn start(t: &Txn) {
    let Plan { cmds, n_cmds, tx, n_tx } = i2c::plan(t);
    // SAFETY: I2C0 FIFO, command and control registers; the FIFOs are emptied first, `plan` bounds every index.
    unsafe {
        write32(FIFO_CONF, read32(FIFO_CONF) | FIFO_RST);
        write32(FIFO_CONF, read32(FIFO_CONF) & !FIFO_RST);
        write32(INT_CLR, INT_ALL);
        for (i, c) in cmds[..n_cmds].iter().enumerate() {
            write32(COMD0 + 4 * i, *c);
        }
        for b in &tx[..n_tx] {
            write32(DATA, *b as u32);
        }
    }
    latch();
    // SAFETY: I2C0 CTR TRANS_START: runs the command list just loaded.
    unsafe { modify32(CTR, 0, CTR_TRANS_START) };
}

/// What the controller raised since the last call (cleared as read). Level-sensitive callers (the IRQ line) drop their
/// cause here.
pub fn events() -> Events {
    // SAFETY: I2C0 INT_RAW / INT_CLR; only the end-of-transfer bits are read and cleared.
    let raw = unsafe {
        let raw = read32(INT_RAW) & INT_ENDS;
        write32(INT_CLR, raw);
        raw
    };
    Events {
        nack: raw & INT_NACK != 0,
        timeout: raw & INT_TIMEOUT != 0,
        arb_lost: raw & INT_ARB != 0,
        complete: raw & INT_COMPLETE != 0,
    }
}

/// Take `buf.len()` received bytes from the RX FIFO (each read pops one; call after the transfer completed).
pub fn read(buf: &mut [u8]) {
    for b in buf {
        // SAFETY: I2C0 FIFO data register; a read pops the RX FIFO.
        *b = unsafe { read32(DATA) } as u8;
    }
}

/// Give up on a transfer (deadline, arbitration loss): the controller's state machine and FIFOs back to idle. SDA/SCL
/// are open drain, so a held line is the slave's, not ours.
pub fn abort() {
    // SAFETY: I2C0 CTR FSM_RST and FIFO_CONF resets, the documented recovery (`i2c_ll_master_fsm_rst`).
    unsafe {
        modify32(CTR, 0, CTR_FSM_RST);
        modify32(FIFO_CONF, 0, FIFO_RST);
        modify32(FIFO_CONF, FIFO_RST, 0);
        write32(INT_CLR, INT_ALL);
    }
    latch();
}

/// Free a slave that holds SDA low after a cut transfer: the controller's own 9-pulse bus clear (`i2c_ll_master_clr_bus`:
/// SCL_SP_CONF SCL_RST_SLV_NUM / SCL_RST_SLV_EN, which self-clears when the pulses are done). Run after `abort` on a
/// timeout or lost arbitration, and when the chip readback keeps finding zeros.
pub fn clear_bus() {
    // SAFETY: I2C0 SCL_SP_CONF and CTR (latch); the wait is bounded and the enable is dropped if it does not finish.
    unsafe {
        write32(SCL_SP_CONF, (CLEAR_PULSES << 1) | 1);
    }
    latch();
    for _ in 0..UPDATE_POLLS {
        // SAFETY: a read of the same register.
        if unsafe { read32(SCL_SP_CONF) } & 1 == 0 {
            return;
        }
    }
    // SAFETY: as above: give up on a clear that did not finish.
    unsafe { write32(SCL_SP_CONF, 0) };
    latch();
}

/// Wake the CLIC line (source `intmtx::src::I2C0`) when a transfer ends: on, or off.
pub fn irq_enable(on: bool) {
    // SAFETY: I2C0 INT_ENA; clearing first drops a stale cause.
    unsafe {
        write32(INT_CLR, INT_ALL);
        write32(INT_ENA, if on { INT_ENDS } else { 0 });
    }
}

/// Both lines read high (the bus is idle and the pull-ups work).
pub fn lines_idle() -> bool {
    gpio::level_in(SDA_PIN) && gpio::level_in(SCL_PIN)
}
