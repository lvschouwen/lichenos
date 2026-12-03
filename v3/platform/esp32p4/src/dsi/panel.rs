//! Stage 3: the ST7703 init. What v2's Espressif driver sends (`panel_st7703_init`, Apache-2.0): MADCTL 0x00 (RGB
//! order, #106) and COLMOD 0x55 (16 bpp), then the BONO table (`bono::INIT`) with its delays, the last two being
//! sleep out (250 ms) and display on (50 ms).
//!
//! Order: v2 starts video first and sends all of this as LP commands between frames. Scan-out is stage 4, so this
//! stage runs the command-mode order (`init_in_command_mode` in the Espressif driver: the table, then video), which
//! display-spec section 5 keeps as the fallback. Stage 4 decides which order stays. Only writes are relied on: the
//! power-mode read after the table is evidence.
use super::dcs::{self, DcsFail, Errs};
use super::{bono, delay, Fail, Hw, Step};

/// MADCTL and COLMOD as v2 sends them before the table.
pub const PRE: [(u8, &[u8], u16); 2] = [(0x36, &[0x00], 0), (0x3A, &[0x55], 0)];

/// What the init did, for one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitReport {
    /// Commands sent (2 + the table).
    pub cmds: u32,
    /// The whole init, delays included.
    pub us: u64,
    /// The slowest single command, without its delay.
    pub max_us: u64,
    /// The error words of every command OR-ed.
    pub errs: Errs,
}

/// Send `PRE` then `bono::INIT` in command mode, each bounded (`dcs::DONE_CMD_MODE_US`), each delay after its
/// command. Err: `Step::Init` with value `index << 24 | cmd_pkt_status` (index into PRE ++ INIT; 0xFF_FFFF where a
/// delay failed).
pub fn init(hw: &mut impl Hw) -> Result<InitReport, Fail> {
    let t0 = hw.now_us().unwrap_or(0);
    let mut r = InitReport { cmds: 0, us: 0, max_us: 0, errs: Errs::default() };
    for (i, (cmd, params, ms)) in PRE.iter().chain(bono::INIT.iter()).enumerate() {
        let fail = |v: u32| Fail { step: Step::Init, value: (i as u32) << 24 | (v & 0xFF_FFFF), waited_us: 0 };
        let s = dcs::write(hw, *cmd, params, dcs::DONE_CMD_MODE_US).map_err(|e| match e {
            DcsFail::Fifo(v) | DcsFail::Done(v) => fail(v),
            DcsFail::TooLong => fail(0),
        })?;
        r.cmds += 1;
        r.max_us = r.max_us.max(s.us);
        r.errs.st0 |= s.errs.st0;
        r.errs.st1 |= s.errs.st1;
        if *ms != 0 && !delay(hw, *ms as u64 * 1000) {
            return Err(fail(0xFF_FFFF));
        }
    }
    r.us = hw.now_us().unwrap_or(t0).saturating_sub(t0);
    Ok(r)
}

/// RDDPM after the init: 0x9C by the DCS bits (booster on, sleep out, normal mode, display on). Evidence only.
pub const PM_AFTER_INIT: u8 = 0x9C;
