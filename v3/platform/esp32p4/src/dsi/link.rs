//! Stage 2: the host's command-mode setup (`esp_lcd_new_dsi_bus` after the PHY lock, `esp_lcd_new_panel_io_dbi`),
//! then the first panel traffic. Reads come first, on the panel fresh out of reset (sleep in): RDDID, RDID1-3 and
//! RDDPM, as tier-1 evidence. Then three harmless writes, one per packet type: COLMOD 0x55 (short write 1, v2 sends
//! it before the init table), MADCTL 0x00 (short write 1, ditto) and CASET 0..719 (a long write; the column window
//! does not matter in video mode). Their effect is read back with RDDCOLMOD and RDDMADCTL. A read that gets no
//! answer is evidence lost, never a failure; a write that does not leave the FIFOs is a failure.
use super::dcs::{self, DcsFail};
use super::regs::*;
use super::{modify, Event, Fail, Hw, Step};

/// The words of the host setup, read back: (address, value expected under `mask`).
pub const HOST_SETUP: [(usize, u32, u32); 9] = [
    (MODE_CFG, 1, 1),
    (LPCLK_CTRL, 0x3, 0x3), // auto clock lane, request HS clock (IDF CLOCK_LANE_STATE_AUTO)
    (PHY_TMR_CFG, (50 << 16) | 104, 0x03FF_03FF), // data hs2lp 50, lp2hs 104
    (PHY_TMR_LPCLK_CFG, (46 << 16) | 128, 0x03FF_03FF), // clock hs2lp 46, lp2hs 128
    (PCKHDL_CFG, EOTP_TX_EN | ECC_RX_EN | CRC_RX_EN, EOTP_TX_EN | ECC_RX_EN | CRC_RX_EN | EOTP_TX_LP_EN | BTA_EN),
    // timeout clock 1000/8/10 = 12.5 -> 13 (roundf), escape clock 125/18 = 6.94 -> 7: 17.9 MHz
    (CLKMGR_CFG, (13 << 8) | 7, 0xFFFF),
    (TO_CNT_CFG, 0x7FFF, 0xFFFF_FFFF), // LP receive timeout 0x7FFF, no HS transmit timeout
    (PHY_TMR_RD_CFG, 6000, 0x7FFF),
    (PHY_IF_CFG, (0x3F << 8) | 1, STOP_WAIT | N_LANES), // stop wait 0x3F, two lanes kept
];

/// The panel reads, (command, bytes).
pub const READS: [(u8, usize); 5] = [(0x04, 3), (0xDA, 1), (0xDB, 1), (0xDC, 1), (0x0A, 1)];
/// The test writes, and the readbacks of their effect.
pub const WRITES: [(u8, &[u8]); 3] = [(0x3A, &[0x55]), (0x36, &[0x00]), (0x2A, &[0x00, 0x00, 0x02, 0xCF])];
pub const READBACKS: [(u8, usize); 2] = [(0x0C, 1), (0x0B, 1)];

/// Program the host for command mode and LP command transfers. Err(index of the first word that did not read back).
pub fn host_setup(hw: &mut impl Hw) -> Result<[u32; 10], usize> {
    hw.write(MODE_CFG, 1);
    modify(hw, LPCLK_CTRL, 0, 0x3);
    modify(hw, PHY_TMR_CFG, 0x03FF_03FF, HOST_SETUP[2].1);
    modify(hw, PHY_TMR_LPCLK_CFG, 0x03FF_03FF, HOST_SETUP[3].1);
    modify(hw, PCKHDL_CFG, EOTP_TX_LP_EN | BTA_EN, EOTP_TX_EN | ECC_RX_EN | CRC_RX_EN);
    modify(hw, CLKMGR_CFG, 0xFFFF, HOST_SETUP[5].1);
    hw.write(TO_CNT_CFG, HOST_SETUP[6].1);
    for a in RD_WR_BTA_TO {
        modify(hw, a, 0xFFFF, 0);
    }
    modify(hw, PHY_TMR_RD_CFG, 0x7FFF, 6000);
    modify(hw, PHY_IF_CFG, STOP_WAIT, 0x3F << 8);
    hw.write(CMD_MODE_CFG, CMD_MODE_LP_ACK);
    let mut words = [0u32; 10];
    for (i, (a, want, mask)) in HOST_SETUP.iter().enumerate() {
        words[i] = hw.read(*a);
        if words[i] & mask != *want {
            return Err(i);
        }
    }
    words[9] = hw.read(CMD_MODE_CFG);
    if words[9] != CMD_MODE_LP_ACK {
        return Err(9);
    }
    Ok(words)
}

/// Stage 2 after stage 1's `sequence`; the caller unwinds on Err.
pub fn link(hw: &mut impl Hw, ev: &mut dyn FnMut(Event)) -> Result<(), Fail> {
    let words = host_setup(hw).map_err(|i| Fail { step: Step::HostCfg, value: i as u32, waited_us: 0 })?;
    ev(Event::Host(words));
    for (cmd, len) in READS {
        ev(Event::Read(cmd, dcs::read(hw, cmd, len)));
    }
    for (cmd, params) in WRITES {
        match dcs::write(hw, cmd, params, dcs::DONE_CMD_MODE_US) {
            Ok(s) => ev(Event::Write(cmd, params.len(), s)),
            Err(DcsFail::Fifo(v) | DcsFail::Done(v)) => return Err(Fail { step: Step::Dcs, value: v, waited_us: 0 }),
            Err(DcsFail::TooLong) => return Err(Fail { step: Step::Dcs, value: 0, waited_us: 0 }),
        }
    }
    for (cmd, len) in READBACKS {
        ev(Event::Read(cmd, dcs::read(hw, cmd, len)));
    }
    Ok(())
}
