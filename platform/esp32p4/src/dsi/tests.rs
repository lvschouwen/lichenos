//! Stages 1 and 2 against a fake register file, clock and panel: the happy path's writes, and every timeout ending in
//! an unwind and a return (the console-only degrade), never a hang.
extern crate std;
use super::*;
use std::collections::{HashMap, VecDeque};
use std::vec;
use std::vec::Vec;

/// Registers hold what was written (reset values preset); `phy_status` is synthesised from the clock. Every
/// `now_us` advances the clock by `step_us` (5 µs: the 135 ms reset stays under the test poll backstop) until
/// `freeze_at`, after which it stands still (a stopped timer). The panel answers a DCS read from `answers`; a
/// command it has no answer for raises the host's LP receive timeout, or nothing at all when `bta_silent`.
/// `cmd_stuck` keeps the command FIFO from ever draining.
/// How the fake's channel takes a stop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopMode {
    /// A plain disable takes at once.
    Immediate,
    /// A plain disable takes at the end of the current frame block.
    AtBlockEnd,
    /// A plain disable is ignored until the channel is suspended.
    NeedsSuspend,
    /// Only an abort stops it.
    NeedsAbort,
    /// The first disable is ignored, the suspend is never acknowledged, the second disable takes (review-684-dsi L3).
    SecondDisable,
    /// Nothing stops it (#689 L1).
    Stuck,
}

struct Fake {
    regs: HashMap<usize, u32>,
    writes: Vec<(usize, u32)>,
    /// The clock at each write.
    times: Vec<u64>,
    gpio: Vec<(u32, bool)>,
    level17: bool,
    now: u64,
    step_us: u64,
    freeze_at: u64,
    timer_dead: bool,
    phy_on_at: Option<u64>,
    lock_after: Option<u64>,
    stop_after: Option<u64>,
    answers: HashMap<u8, Vec<u8>>,
    rx: VecDeque<u32>,
    /// Commands whose answer arrives late: after the read gave up (when `bta_en` goes back off).
    late: Vec<u8>,
    late_rx: Vec<u32>,
    lp_rx_pending: bool,
    bta_silent: bool,
    cmd_stuck: bool,
    /// Scan-out: when the channel was enabled (None: stopped), the last BLOCK_TFR_DONE clear, and the failure knobs.
    scan_at: Option<u64>,
    done_cleared: u64,
    /// When `dma_dead` was first seen: the engine stops there, its counters freeze and the BLOCK_TFR_DONE latch holds
    /// whatever completed before it until cleared (review-684-dsi M2).
    dead_at: Option<u64>,
    dma_dead: bool,
    /// The block-progress counter stands still while the engine runs (the bridge FIFO still moves).
    status_frozen: bool,
    dma_err: bool,
    underrun: bool,
    /// The bridge latches one underrun as scan-out starts (a start-up transient), none after.
    underrun_at_start: bool,
    gdma_reset_stuck: bool,
    /// How the DMA channel answers a stop (review-684-dsi M3), and the stop's state.
    stop_mode: StopMode,
    disable_at: Option<u64>,
    suspended: bool,
    /// `Hw::rearm_ring` calls (#917).
    rearms: u32,
    aborting: bool,
    /// The command FIFO stops draining once this many headers were written.
    stuck_at: usize,
}
impl Fake {
    fn new() -> Fake {
        let mut regs = HashMap::new();
        regs.insert(VERSION, VERSIONS_KNOWN[0]);
        regs.insert(BRG_DMA_REQ_CFG, BRG_BURST_LEN_RESET);
        regs.insert(REF_CLK_CTRL1, REF_240M_EN | (REF_20M_DIV_RESET << REF_20M_DIV_SHIFT));
        regs.insert(REF_CLK_CTRL2, REF_20M_EN);
        regs.insert(LDO_VO3, 0x0000_1234);
        regs.insert(LDO_VO3_ANA, 0x0000_0042);
        Fake {
            regs,
            writes: Vec::new(),
            times: Vec::new(),
            gpio: Vec::new(),
            level17: false,
            now: 1_000,
            step_us: 5,
            freeze_at: u64::MAX,
            timer_dead: false,
            phy_on_at: None,
            lock_after: Some(300),
            stop_after: Some(600),
            answers: [(0x04, vec![0x38, 0x21, 0x1F]), (0x0A, vec![0x08]), (0x0C, vec![0x55]), (0x0B, vec![0x00])]
                .into_iter()
                .collect(),
            rx: VecDeque::new(),
            late: Vec::new(),
            late_rx: Vec::new(),
            lp_rx_pending: false,
            bta_silent: false,
            cmd_stuck: false,
            stuck_at: usize::MAX,
            stop_mode: StopMode::Immediate,
            disable_at: None,
            suspended: false,
            rearms: 0,
            aborting: false,
            scan_at: None,
            done_cleared: 0,
            dead_at: None,
            dma_dead: false,
            status_frozen: false,
            dma_err: false,
            underrun: false,
            underrun_at_start: false,
            gdma_reset_stuck: false,
        }
    }
    /// The channel's enable register: start, the stop modes, suspend.
    fn chen_write(&mut self, v: u32) {
        match (v, self.scan_at) {
            (0x101, _) => {
                self.scan_at = Some(self.now);
                if self.underrun_at_start {
                    self.regs.insert(video::BRG_INT_RAW, video::BRG_UNDERRUN);
                }
            }
            (0x100, Some(t)) => match self.stop_mode {
                StopMode::Immediate => self.scan_at = None,
                StopMode::AtBlockEnd => self.disable_at = Some(t + ((self.now - t) / 16_013 + 1) * 16_013),
                StopMode::NeedsSuspend if self.suspended => (self.scan_at, self.suspended) = (None, false),
                StopMode::SecondDisable
                    if self.wrote(video::GDMA_CHEN0).iter().filter(|w| **w == 0x100).count() >= 2 =>
                {
                    self.scan_at = None
                }
                _ => {}
            },
            (video::CHEN0_SUSPEND, Some(_)) if self.stop_mode == StopMode::NeedsSuspend => self.suspended = true,
            _ => {}
        }
    }
    fn headers(&self) -> Vec<u32> {
        self.wrote(GEN_HDR)
    }
    fn wrote(&self, addr: usize) -> Vec<u32> {
        self.writes.iter().filter(|w| w.0 == addr).map(|w| w.1).collect()
    }
}
impl Hw for Fake {
    fn read(&mut self, addr: usize) -> u32 {
        if self.dma_dead && self.dead_at.is_none() {
            self.dead_at = Some(self.now);
        }
        // the engine's own time: frozen at its death
        let eng = self.dead_at.map_or(self.now, |d| d.min(self.now));
        if addr == PHY_STATUS {
            let since = self.phy_on_at.map(|t| self.now - t);
            let after = |d: Option<u64>| matches!((since, d), (Some(s), Some(d)) if s >= d);
            return (if after(self.lock_after) { PHY_LOCK } else { 0 })
                | (if after(self.stop_after) { PHY_STOPSTATE_2LANES } else { 0 });
        }
        if self.disable_at.is_some_and(|t| self.now >= t) {
            (self.scan_at, self.disable_at) = (None, None);
        }
        match addr {
            video::GDMA_CHEN0 => self.scan_at.is_some() as u32,
            video::GDMA_CHEN1 => {
                if self.aborting {
                    0x101
                } else {
                    0
                }
            }
            // once running, SAR tracks the transfer (bench 2026-12-03: 0x48410200 a moment after the enable, FB0 then at
            // 0x4841_0000; #748 moved it to 0x4801_0000)
            video::CH0_SAR0 if self.scan_at.is_some() => self.regs.get(&addr).unwrap_or(&0) + 0x200,
            video::CH0_STATUS0 => match self.scan_at {
                // 62.45 Hz: one block of FRAME_ITEMS every 16 013 us
                Some(t) if self.dead_at.is_none() && !self.status_frozen => {
                    (((self.now - t) % 16_013) * video::FRAME_ITEMS as u64 / 16_013) as u32
                }
                _ => 0,
            },
            video::BRG_FIFO_FLOW_STATUS => match self.scan_at {
                Some(_) => (eng % 700) as u32, // a dead engine's FIFO stands at its last depth
                _ => 0,
            },
            // BLOCK_TFR_DONE latches at every frame-block end (16 013 us) since the last clear, as on the bench
            video::CH0_INT_ST0 => {
                // held until cleared: any block end in (last clear, engine time]
                let done = match self.scan_at {
                    Some(t) => eng.saturating_sub(t) / 16_013 > self.done_cleared.max(t).saturating_sub(t) / 16_013,
                    _ => false,
                };
                (self.dma_err as u32) << 5 | done as u32 | if self.suspended { video::CH_SUSPENDED } else { 0 }
            }
            video::BRG_INT_RAW => self.underrun as u32 | self.regs.get(&video::BRG_INT_RAW).unwrap_or(&0),
            0x5008_1058 => self.gdma_reset_stuck as u32, // GDMA reset0: self-clearing unless stuck
            CMD_PKT_STATUS if self.cmd_stuck || self.headers().len() >= self.stuck_at => 0,
            CMD_PKT_STATUS => GEN_CMD_EMPTY | GEN_PLD_W_EMPTY | if self.rx.is_empty() { GEN_PLD_R_EMPTY } else { 0 },
            GEN_PLD_DATA => self.rx.pop_front().unwrap_or(0),
            INT_ST1 => core::mem::take(&mut self.lp_rx_pending) as u32 * TO_LP_RX,
            _ => *self.regs.get(&addr).unwrap_or(&0),
        }
    }
    fn write(&mut self, addr: usize, v: u32) {
        self.writes.push((addr, v));
        self.times.push(self.now);
        self.regs.insert(addr, v);
        if addr == GEN_HDR && v & 0x3F == dcs::DT_DCS_READ_0 as u32 {
            let cmd = (v >> 8) as u8;
            let words: Vec<u32> = match self.answers.get(&cmd) {
                Some(b) => b.chunks(4).map(|c| c.iter().rev().fold(0, |w, x| w << 8 | *x as u32)).collect(),
                None => Vec::new(),
            };
            if words.is_empty() || self.late.contains(&cmd) {
                self.late_rx = words; // a late answer arrives once the read gave up
                self.lp_rx_pending = !self.bta_silent;
            } else {
                self.rx.extend(words);
            }
        }
        if addr == PCKHDL_CFG && v & BTA_EN == 0 {
            let late = core::mem::take(&mut self.late_rx);
            self.rx.extend(late);
        }
        if addr == video::BRG_INT_CLR {
            self.regs.remove(&video::BRG_INT_RAW); // write-to-clear latch
        }
        if addr == video::CH0_INT_CLR0 && v & video::BLOCK_DONE != 0 {
            self.done_cleared = self.now;
        }
        if addr == video::GDMA_CHEN0 {
            self.chen_write(v);
        }
        if addr == video::GDMA_CHEN1 && v == 0x101 && self.scan_at.is_some() {
            match self.stop_mode {
                StopMode::Stuck => self.aborting = true,
                _ => self.scan_at = None,
            }
        }
        if addr == PHY_TST_CTRL1 && v == 0x81 {
            self.phy_on_at = Some(self.now); // the last PLL write: the PLL starts locking
        }
    }
    fn now_us(&mut self) -> Option<u64> {
        if self.timer_dead {
            return None;
        }
        if self.now < self.freeze_at {
            self.now += self.step_us;
        }
        Some(self.now)
    }
    fn gpio_out(&mut self, pin: u32, level: bool) {
        self.gpio.push((pin, level));
        self.level17 = level;
    }
    fn gpio_in(&mut self, _pin: u32) -> bool {
        self.level17
    }
    fn rearm_ring(&mut self) {
        self.rearms += 1;
    }
}

/// The framebuffer as the kernel hands it over: the cached alias of the reserved region, one frame of items.
const SRC: video::Source = video::Source::for_test(0x4801_0000);

fn run(f: &mut Fake) -> (Result<Up, Fail>, Vec<Event>) {
    let mut evs = Vec::new();
    let r = up(f, SRC, &mut |e| evs.push(e));
    (r, evs)
}

#[test]
fn happy_path_locks_stops_and_resets_the_panel() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    let up = r.unwrap();
    assert_eq!(up.phy.pll, pll::Pll { m: 50, n: 1, hsfreq: 0x2A });
    assert_eq!(up.phy.phy_rstz, 0xF);
    assert_eq!(up.phy.status & 0x95, 0x95);
    assert!(up.phy.lock_us >= 300 && up.phy.lock_us < PLL_LOCK_US);
    // the panel reset pulse: low, low, high, low; the 135 ms of waits are in the total
    assert_eq!(f.gpio, [(17, false), (17, false), (17, true), (17, false)]);
    assert!(up.took_us >= RESET_PRE_US + RESET_PULSE_US + RESET_POST_US + LDO_SETTLE_US + 250_000);
    assert_eq!(evs.len(), 6 + 1 + 5 + 3 + 2 + 2 + 3);
    assert!(matches!(evs[5], Event::Reset { released: true, .. }));
    // the LDO: 9/6 uncalibrated, enabled, software owned, the current limit off again
    let Event::Ldo(l) = evs[0] else { panic!("{:?}", evs[0]) };
    assert_eq!((l.dref, l.mul), (9, 6));
    assert_eq!(l.after.0 & (LDO_XPD | LDO_FORCE_TIEH_SEL | LDO_TIEH_SEL | LDO_TIEH), LDO_XPD | LDO_FORCE_TIEH_SEL);
    // dref 9, en_vdet, mul 6, en_cur_lim 0
    assert_eq!(l.after.1 >> 23, (9 << 5) | (1 << 3) | 6);
    // the SPLL trigger words
    assert_eq!(f.wrote(PMU_IMM_HP_CK_POWER), [0x1100_0000, 0x0004_0000]);
}

#[test]
fn clocks_and_phy_words_are_the_specs() {
    let mut f = Fake::new();
    run(&mut f).0.unwrap();
    assert_eq!(f.regs[&PERI_CLK_CTRL03], 0x0000_04A3); // div 4, en, src 1, refclk en, cfg en
    assert_eq!(f.regs[&PERI_CLK_CTRL02] >> 30, 0);
    assert_eq!(f.regs[&SOC_CLK_CTRL1] & DSI_SYS_CLK_EN, DSI_SYS_CLK_EN);
    // the bridge reset pulse, then (stage 4) the DW-GDMA reset pulse
    assert_eq!(f.wrote(HP_RST_EN0), [RST_EN_DSI_BRG, 0, 1 << 21, 0]);
    assert_eq!(f.regs[&PHY_IF_CFG], 0x3F01);
    assert_eq!(f.regs[&PWR_UP], 1);
    assert_eq!(f.wrote(PHY_RSTZ), [0x1, 0x1, 0x3, 0x7, 0xF]);
    // the test interface: per pair, testen + address, then the data; in IDF's order
    let tst1 = f.wrote(PHY_TST_CTRL1);
    assert_eq!(tst1, [0x10044, 0x54, 0x10022, 0x88, 0x10019, 0x30, 0x10017, 0x00, 0x10018, 0x11, 0x10018, 0x81]);
    assert_eq!(f.wrote(PHY_TST_CTRL0).len(), 6 * 5);
    // testclr never pulsed
    assert!(f.wrote(PHY_TST_CTRL0).iter().all(|v| v & 1 == 0));
    // the APB clock is on before the first DSI host or bridge access
    let first_dsi = f.writes.iter().position(|w| (HOST..HOST + 0x1000).contains(&w.0)).unwrap();
    let apb = f.writes.iter().position(|w| w.0 == SOC_CLK_CTRL1).unwrap();
    assert!(apb < first_dsi);
}

fn assert_unwound(f: &Fake, saved: (u32, u32)) {
    assert_unwound_reset(f, saved, false)
}

/// `reset_held`: a failed init leaves the panel held in reset (GPIO17 high), any earlier failure leaves it released.
fn assert_unwound_reset(f: &Fake, saved: (u32, u32), reset_held: bool) {
    assert_eq!(f.regs[&LDO_VO3], saved.0);
    assert_eq!(f.regs[&LDO_VO3_ANA], saved.1);
    assert_eq!(f.regs.get(&PERI_CLK_CTRL03).unwrap_or(&0) & (DPICLK_EN | DPHY_CFG_CLK_EN | DPHY_PLL_REFCLK_EN), 0);
    // past the video step: DW-GDMA back in reset with its clocks off
    if f.wrote(video::SOC_CLK_CTRL0).iter().any(|v| v & video::GDMA_CPU_CLK_EN != 0) {
        assert_eq!(f.regs[&video::SOC_CLK_CTRL0] & video::GDMA_CPU_CLK_EN, 0);
        assert_eq!(f.regs[&SOC_CLK_CTRL1] & video::GDMA_SYS_CLK_EN, 0);
        assert_ne!(f.regs[&HP_RST_EN0] & video::RST_EN_GDMA, 0);
    }
    // past the clock step: the bridge back in reset, the DSI APB clock off (review-684 L5)
    if f.wrote(SOC_CLK_CTRL1).iter().any(|v| v & DSI_SYS_CLK_EN != 0) {
        assert_eq!(f.regs[&SOC_CLK_CTRL1] & DSI_SYS_CLK_EN, 0);
        assert_ne!(f.regs[&HP_RST_EN0] & RST_EN_DSI_BRG, 0);
    }
    assert_eq!(f.gpio.last(), Some(&(17, reset_held)));
}

#[test]
fn pll_never_locks_times_out_and_unwinds() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.lock_after = None;
    let (r, evs) = run(&mut f);
    let e = r.unwrap_err();
    assert_eq!(e.step, Step::PllLock);
    assert!(e.waited_us > PLL_LOCK_US && e.waited_us < PLL_LOCK_US + 10);
    assert_eq!(evs.last(), Some(&Event::Unwound(Step::PllLock, None)));
    assert_unwound(&f, saved);
    assert_eq!((f.regs[&MODE_CFG], f.regs[&PHY_RSTZ], f.regs[&PWR_UP]), (1, 0, 0));
    // the panel was never reset: only the initial and the unwind's low
    assert!(f.gpio.iter().all(|g| !g.1));
}

#[test]
fn lanes_never_stop_times_out_with_the_status() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.stop_after = None;
    let e = run(&mut f).0.unwrap_err();
    assert_eq!((e.step, e.value), (Step::StopState, PHY_LOCK));
    assert!(e.waited_us > STOP_STATE_US);
    assert_unwound(&f, saved);
    assert_eq!(f.regs[&PWR_UP], 0);
}

#[test]
fn a_dead_timer_fails_at_once() {
    let mut f = Fake::new();
    f.timer_dead = true;
    let e = run(&mut f).0.unwrap_err();
    assert_eq!(e.step, Step::Timer);
    assert!(f.writes.is_empty()); // nothing touched but the reset pin
}

#[test]
fn a_timer_that_stops_cannot_hang_a_wait() {
    // The clock freezes inside the LDO settle delay: the poll backstop ends it, the step fails and unwinds.
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.freeze_at = f.now + 10;
    let e = run(&mut f).0.unwrap_err();
    assert_eq!((e.step, e.value), (Step::Ldo, 0));
    assert_unwound(&f, saved);
}

#[test]
fn wait_bits_is_bounded_by_polls_on_a_frozen_clock() {
    let mut f = Fake::new();
    f.freeze_at = 0;
    // the stall bound ends it (review-684 L10), well before MAX_POLLS
    assert_eq!(wait_bits(&mut f, PHY_STATUS, PHY_LOCK, 10), Err((0, 0)));
}

#[test]
fn a_host_that_reads_nothing_is_not_touched_further() {
    let mut f = Fake::new();
    f.regs.insert(VERSION, 0);
    let e = run(&mut f).0.unwrap_err();
    assert_eq!(e.step, Step::Host);
    assert!(f.wrote(PWR_UP).is_empty() && f.wrote(PHY_RSTZ).is_empty());
    assert_eq!(f.regs[&PERI_CLK_CTRL03] & DPICLK_EN, 0); // the clocks went off again
}

#[test]
fn a_wrong_20m_divider_fails_the_clock_step() {
    let mut f = Fake::new();
    f.regs.insert(REF_CLK_CTRL1, REF_240M_EN | (11 << REF_20M_DIV_SHIFT));
    let e = run(&mut f).0.unwrap_err();
    assert_eq!(e.step, Step::Clk);
    assert!(f.wrote(PWR_UP).is_empty());
}

#[test]
fn a_reset_pin_that_stays_high_fails_and_unwinds() {
    struct Stuck(Fake);
    impl Hw for Stuck {
        fn read(&mut self, a: usize) -> u32 {
            self.0.read(a)
        }
        fn write(&mut self, a: usize, v: u32) {
            self.0.write(a, v)
        }
        fn now_us(&mut self) -> Option<u64> {
            self.0.now_us()
        }
        fn gpio_out(&mut self, p: u32, l: bool) {
            self.0.gpio_out(p, l)
        }
        fn gpio_in(&mut self, _: u32) -> bool {
            true
        }
    }
    let mut s = Stuck(Fake::new());
    let e = up(&mut s, SRC, &mut |_| {}).unwrap_err();
    assert_eq!((e.step, e.value), (Step::Reset, 1));
    assert_eq!(s.0.regs[&PWR_UP], 0);
}

// ---- stage 2 ---------------------------------------------------------------------------------------------------------

#[test]
fn packets_are_idfs() {
    let p = dcs::encode(0x11, &[]).unwrap();
    assert_eq!((p.hdr, p.n_words), (0x0000_1105, 0)); // short write 0: cmd in the low header byte
    let p = dcs::encode(0xBC, &[0x4E]).unwrap();
    assert_eq!((p.hdr, p.n_words), (0x004E_BC15, 0)); // short write 1, vendor command too
    let p = dcs::encode(0xB9, &[0xF1, 0x12, 0x83]).unwrap();
    assert_eq!((p.hdr, &p.words[..p.n_words]), (0x0000_0439, &[0x8312_F1B9][..]));
    let p = dcs::encode(0x2A, &[0, 0, 2, 0xCF]).unwrap();
    assert_eq!((p.hdr, &p.words[..p.n_words]), (0x0000_0539, &[0x0200_002A, 0xCF][..]));
    let long = [0xAAu8; 127];
    assert_eq!(dcs::encode(0xE9, &long).unwrap().n_words, 32);
    assert_eq!(dcs::encode(0xE9, &[0; 128]), None);
}

#[test]
fn unpack_is_little_endian_and_bounded() {
    let mut out = [0u8; dcs::MAX_READ];
    assert_eq!(dcs::unpack(&[0x001F_2138], 3, &mut out), 3);
    assert_eq!(out[..3], [0x38, 0x21, 0x1F]);
    assert_eq!(dcs::unpack(&[0x0403_0201, 0x0807_0605], 9, &mut out), 4);
}

#[test]
fn host_setup_and_command_mode_words() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    r.unwrap();
    let Some(Event::Host(w)) = evs.iter().find(|e| matches!(e, Event::Host(_))) else { panic!() };
    assert_eq!(w[..], [1, 3, 0x0032_0068, 0x002E_0080, 0x19, 0x0D07, 0x7FFF, 6000, 0x3F01, 0x010F_7F02]);
    for a in RD_WR_BTA_TO {
        assert_eq!(f.regs[&a], 0);
    }
}

#[test]
fn reads_then_writes_then_readbacks() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    r.unwrap();
    // each read: Set Maximum Return Packet Size (len), then DCS read 0 (cmd)
    let h = f.headers();
    assert_eq!(h[..4], [0x0000_0337, 0x0000_0406, 0x0000_0137, 0x0000_DA06]);
    // the three writes after the five reads, then the two readbacks
    assert_eq!(h[10..13], [0x0055_3A15, 0x0000_3615, 0x0000_0539]);
    assert_eq!(h[13..17], [0x0000_0137, 0x0000_0C06, 0x0000_0137, 0x0000_0B06]);
    let reads: Vec<_> =
        evs.iter().filter_map(|e| if let Event::Read(c, r) = e { Some((*c, *r)) } else { None }).collect();
    let id = reads[0].1.unwrap();
    assert_eq!((id.n, &id.bytes[..3]), (3, &[0x38, 0x21, 0x1F][..]));
    assert!(reads[1].1.unwrap_err().lp_rx_timeout); // RDID1 has no answer in the fake: the LP receive timeout
    assert!(reads[1].1.unwrap_err().us < dcs::READ_US);
    // COLMOD took
    assert_eq!((reads[5].0, reads[5].1.unwrap().bytes[0]), (0x0C, 0x55));
    // bta_en goes back off after every read; the writes run without it, as v2's
    assert_eq!(f.regs[&PCKHDL_CFG] & BTA_EN, 0);
    assert_eq!(f.regs[&GEN_VCID] & 3, 0);
    // command mode for the reads and the init; stage 4 ends in video mode
    assert_eq!(f.regs[&MODE_CFG], 0);
}

#[test]
fn a_silent_bta_costs_the_timebox_and_is_never_a_failure() {
    let mut f = Fake::new();
    f.answers.clear();
    f.bta_silent = true;
    let (r, evs) = run(&mut f);
    r.unwrap();
    let fails: Vec<_> =
        evs.iter().filter_map(|e| if let Event::Read(_, Err(x)) = e { Some(*x) } else { None }).collect();
    assert_eq!(fails.len(), 7);
    assert!(fails.iter().all(|x| !x.lp_rx_timeout && x.us > dcs::READ_US && x.status & GEN_PLD_R_EMPTY != 0));
}

#[test]
fn a_write_that_never_drains_fails_and_unwinds() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.cmd_stuck = true;
    let (r, evs) = run(&mut f);
    let e = r.unwrap_err();
    assert_eq!((e.step, e.value), (Step::Dcs, 0));
    assert_eq!(evs.last(), Some(&Event::Unwound(Step::Dcs, None)));
    assert_unwound(&f, saved);
    assert_eq!((f.regs[&PHY_RSTZ], f.regs[&PWR_UP]), (0, 0));
}

#[test]
fn a_host_word_that_does_not_stick_fails_host_cfg() {
    struct Deaf(Fake);
    impl Hw for Deaf {
        fn read(&mut self, a: usize) -> u32 {
            if a == CLKMGR_CFG {
                0
            } else {
                self.0.read(a)
            }
        }
        fn write(&mut self, a: usize, v: u32) {
            self.0.write(a, v)
        }
        fn now_us(&mut self) -> Option<u64> {
            self.0.now_us()
        }
        fn gpio_out(&mut self, p: u32, l: bool) {
            self.0.gpio_out(p, l)
        }
        fn gpio_in(&mut self, p: u32) -> bool {
            self.0.gpio_in(p)
        }
    }
    let mut d = Deaf(Fake::new());
    let e = up(&mut d, SRC, &mut |_| {}).unwrap_err();
    assert_eq!((e.step, e.value), (Step::HostCfg, 5));
    assert!(d.0.headers().is_empty()); // no panel traffic
}

// ---- stage 3 ---------------------------------------------------------------------------------------------------------

/// Headers written by stages 1-2: 5 reads x 2, 3 writes, 2 readbacks x 2.
const STAGE2_HEADERS: usize = 17;

#[test]
fn the_bono_table_is_v2s_shape() {
    assert_eq!(bono::INIT.len(), 24);
    assert_eq!(bono::INIT[0].0, 0xB9);
    assert_eq!(
        &bono::INIT[22..].iter().map(|c| (c.0, c.1.len(), c.2)).collect::<Vec<_>>()[..],
        [(0x11, 0, 250), (0x29, 0, 50)]
    );
    assert!(bono::INIT.iter().all(|c| dcs::encode(c.0, c.1).is_some()));
    assert_eq!(bono::INIT.iter().map(|c| c.1.len()).max(), Some(63)); // E9
}

#[test]
fn init_sends_madctl_colmod_then_the_table_with_its_delays() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    r.unwrap();
    let h = f.headers();
    let init = &h[STAGE2_HEADERS..STAGE2_HEADERS + 25];
    assert_eq!(init[..2], [0x0000_3615, 0x0055_3A15]);
    let want: Vec<u32> = bono::INIT.iter().map(|c| dcs::encode(c.0, c.1).unwrap().hdr).collect();
    assert_eq!(init[2..], want[..23]);
    assert_eq!(init[24], 0x0000_1105);
    // review-684 M3: display on never goes out in command mode, only once video runs (stage 4)
    let on = f.writes.iter().position(|w| w == &(GEN_HDR, 0x0000_2905)).unwrap();
    let video = f.writes.iter().position(|w| w == &(video::GDMA_CHEN0, 0x101)).unwrap();
    let mode = f.writes.iter().rposition(|w| w == &(MODE_CFG, 0)).unwrap();
    assert!(video < mode && mode < on);
    // the long writes' payload went out in order: E9's 64 bytes are 16 words starting C8 10 0A after the command
    let pld = f.wrote(GEN_PLD_DATA);
    let e9 = dcs::encode(0xE9, bono::INIT[19].1).unwrap();
    assert!(pld.windows(16).any(|w| w == &e9.words[..16]));
    let at = |v: u32| f.writes.iter().position(|w| w == &(GEN_HDR, v)).unwrap();
    let i11 = at(0x1105);
    // the 250 ms after sleep out: the power-mode read's header comes after it
    let i_pm = f.writes.iter().rposition(|w| w == &(GEN_HDR, 0x0000_0A06)).unwrap();
    assert!(f.times[i_pm] - f.times[i11] >= 250_000);
    let Some(Event::Init(rep)) = evs.iter().find(|e| matches!(e, Event::Init(_))) else { panic!() };
    assert_eq!(rep.cmds, 25);
    assert!(rep.us >= 250_000);
    assert!(evs.iter().any(|e| matches!(e, Event::PowerMode(Ok(_)))));
}

#[test]
fn an_init_command_that_never_drains_names_its_index_and_unwinds() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.stuck_at = STAGE2_HEADERS + 6; // the 6th init command (index 5, B3) goes in, never out
    let (r, evs) = run(&mut f);
    let e = r.unwrap_err();
    assert_eq!((e.step, e.value >> 24), (Step::Init, 5));
    assert_eq!(evs.last(), Some(&Event::Unwound(Step::Init, None)));
    // review-684 L7: the half-programmed panel is held in reset
    assert_unwound_reset(&f, saved, true);
    assert!(!f.headers().contains(&0x0000_1105)); // never got to sleep out
}

#[test]
fn display_on_is_the_tables_last_entry_with_its_delay() {
    let mut f = Fake::new();
    let r = panel::display_on(&mut f, 100_000).unwrap();
    assert_eq!((f.headers(), r.cmds), (vec![0x0000_2905], 1));
    assert!(r.us >= 50_000);
}

// ---- review-684 M2: the read FIFO -------------------------------------------------------------------------------------

fn reads_of(evs: &[Event]) -> Vec<(u8, Result<dcs::Read, dcs::ReadFail>)> {
    evs.iter().filter_map(|e| if let Event::Read(c, r) = e { Some((*c, *r)) } else { None }).collect()
}

#[test]
fn a_late_answer_is_never_credited_to_the_next_read() {
    let mut f = Fake::new();
    f.answers.insert(0xDA, vec![0xAA]);
    f.answers.insert(0xDB, vec![0xBB]);
    f.late.push(0xDA); // RDID1's answer comes after its read gave up
    let (r, evs) = run(&mut f);
    r.unwrap();
    let reads = reads_of(&evs);
    assert_eq!(reads[1].0, 0xDA);
    assert!(reads[1].1.is_err());
    let db = reads[2].1.unwrap();
    assert_eq!((reads[2].0, db.bytes[0], db.stale), (0xDB, 0xBB, 1));
}

#[test]
fn an_over_long_answer_is_drained_and_not_credited_to_the_next_read() {
    let mut f = Fake::new();
    f.answers.insert(0x04, vec![0x38, 0x21, 0x1F, 0x00, 1, 2, 3, 4, 5, 6, 7, 8]); // three words for a 3-byte read
    let (r, evs) = run(&mut f);
    r.unwrap();
    let reads = reads_of(&evs);
    let id = reads[0].1.unwrap();
    assert_eq!((id.n, id.extra), (3, 1));
    // RDID1 has no answer: it must time out, not return the leftover word
    let da = reads[1].1.unwrap_err();
    assert_eq!((da.stale, da.lp_rx_timeout), (0, true));
}

// ---- stage 4 ---------------------------------------------------------------------------------------------------------

#[test]
fn host_timing_is_idfs_rounding() {
    assert_eq!(video::HOST_H, (156, 313, 2620));
    assert_eq!((video::HTOTAL, video::VTOTAL, video::FRAME_ITEMS), (1006, 764, 129_600));
}

#[test]
fn scan_out_programs_reload_mode_from_the_framebuffer() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    r.unwrap();
    let Some(Event::Video(v)) = evs.iter().find(|e| matches!(e, Event::Video(_))) else { panic!() };
    assert_eq!((v.sar.get(), v.dar, v.block_ts), (0x4801_0000, 0x5010_5000, 129_599));
    assert_eq!(v.ctl, (0x001E_1B41, 0x0410_8840)); // ioc_blktfr: the frame counter
    assert_eq!((v.cfg.0 & 0xF, v.cfg.1), (0x5, 0x0A02_0001));
    assert_eq!((v.chen, v.mode_cfg, v.dpi_misc), (0x1, 0, 0x2FC1)); // the enable bits, as the bench read
    assert_eq!(f.regs[&0x500A_080C], 0x8001_FA40); // raw_num_cfg
    assert_eq!(f.regs[&0x500A_0838], 0x02D0_03EE); // dpi_h_cfg0
    assert_eq!(f.regs[&0x500A_083C], 0x003C_0078);
    assert_eq!(f.regs[&0x500A_0830], 0x02D0_02FC);
    assert_eq!(f.regs[&0x500A_0834], 0x0004_0014);
    assert_eq!(f.regs[&0x500A_0038], 0x0000_FF02); // vid_mode_cfg
    assert_eq!(f.regs[&0x500A_0050], 2620);
    // error status plus BLOCK_TFR_DONE, never an interrupt line
    assert_eq!((f.regs[&0x5008_1180], f.regs[&0x5008_1190]), (0xE000_3FE1, 0));
    // start order: channel, host video mode, bridge DPI output
    let pos = |a: usize, v: u32| f.writes.iter().position(|w| w == &(a, v)).unwrap();
    assert!(pos(video::GDMA_CHEN0, 0x101) < pos(MODE_CFG, 0));
    assert!(pos(MODE_CFG, 0) < pos(video::BRG_DPI_MISC_CONFIG, 0x2FC1));
}

#[test]
fn the_frame_count_is_tier_two() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    r.unwrap();
    let Some(Event::Scan(s)) = evs.iter().find(|e| matches!(e, Event::Scan(_))) else { panic!() };
    // 200 ms at 62.45 Hz: 12 or 13 BLOCK_TFR_DONE latches, each counted once (cleared when seen)
    assert!((12..=13).contains(&s.blocks), "{s:?}");
    assert_eq!(s.counted(), s.blocks.max(s.frames));
    // #917: every counted block re-armed the ring (the engine clears each item's valid bit as it writes it back)
    assert_eq!(f.rearms, s.blocks);
    assert!(s.max_gap_us < 16_000 && !s.underrun && !s.dead());
    // the full-window verdict uses the 1 s numbers: 62 frames in 1 s is healthy, 0 or underrun is not
    let one_s = video::Scan { blocks: 62, frames: 0, window_us: 1_000_000, ..*s };
    assert!(one_s.healthy());
    assert!(!video::Scan { underrun: true, ..one_s }.healthy());
    assert!(!video::Scan { blocks: 40, ..one_s }.healthy());
}

#[test]
fn a_dead_engine_fails_the_scan_and_unwinds_with_the_panel_held_in_reset() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.dma_dead = true;
    let (r, evs) = run(&mut f);
    let e = r.unwrap_err();
    assert_eq!(e.step, Step::Scan);
    assert!(matches!(evs.last(), Some(&Event::Unwound(Step::Scan, Some(st))) if st.via == video::StopVia::Disabled));
    assert_unwound_reset(&f, saved, true);
    // review-684 L11: power_off ran, DW-GDMA in reset with both clocks off (not left to assert_unwound's guard)
    assert_ne!(f.regs[&HP_RST_EN0] & video::RST_EN_GDMA, 0);
    assert_eq!(f.regs[&video::SOC_CLK_CTRL0] & video::GDMA_CPU_CLK_EN, 0);
    assert_eq!(f.regs[&SOC_CLK_CTRL1] & video::GDMA_SYS_CLK_EN, 0);
    assert_eq!(f.regs[&video::GDMA_CHEN0], 0x100); // the channel off
    assert_eq!(f.regs[&video::BRG_DPI_MISC_CONFIG] & 1, 0); // the DPI output off
}

#[test]
fn a_still_block_counter_with_a_moving_fifo_is_alive_not_unwound() {
    // the bench's reload mode: cmpltd_blk_tfr_size constant, the FIFO and BLOCK_TFR_DONE alive
    let mut f = Fake::new();
    f.status_frozen = true;
    let (r, evs) = run(&mut f);
    let up = r.unwrap();
    assert!(!up.scan.dead() && up.scan.changes == 0 && up.scan.fifo_changes > 0 && up.scan.blocks > 0);
    assert_eq!(up.scan.counted(), up.scan.blocks);
    assert!(!evs.iter().any(|e| matches!(e, Event::Unwound(..))));
}

#[test]
fn a_start_up_underrun_is_reported_apart_from_the_window() {
    let mut f = Fake::new();
    f.underrun_at_start = true;
    let up = run(&mut f).0.unwrap();
    assert!(up.scan.start_underrun && !up.scan.underrun);
}

#[test]
fn a_dma_error_is_dead_even_while_it_moves() {
    let mut f = Fake::new();
    f.dma_err = true;
    assert_eq!(run(&mut f).0.unwrap_err().step, Step::Scan);
}

#[test]
fn an_underrun_is_reported_not_unwound() {
    let mut f = Fake::new();
    f.underrun = true;
    let (r, evs) = run(&mut f);
    r.unwrap();
    let Some(Event::Scan(s)) = evs.iter().find(|e| matches!(e, Event::Scan(_))) else { panic!() };
    assert!(s.underrun && !s.healthy());
}

#[test]
fn a_stuck_dma_reset_fails_video_before_display_on() {
    let mut f = Fake::new();
    f.gdma_reset_stuck = true;
    let e = run(&mut f).0.unwrap_err();
    assert_eq!((e.step, e.value >> 24), (Step::Video, 1));
    assert!(!f.headers().contains(&0x0000_2905));
    assert_eq!(f.gpio.last(), Some(&(17, true)));
}

// ---- review-684 L8, L10 ----------------------------------------------------------------------------------------------

#[test]
fn the_sar_readback_is_checked_against_the_claimed_address() {
    let mut f = Fake::new();
    let (r, evs) = run(&mut f);
    r.unwrap();
    let Some(Event::Video(v)) = evs.iter().find(|e| matches!(e, Event::Video(_))) else { panic!() };
    assert!(v.sar_ok && v.sar.get() == SRC.addr());
    assert_eq!(SRC.items() * 8, crate::dma::FRAME_BYTES);
}

#[test]
fn a_clock_that_stops_during_the_scan_ends_it_and_degrades() {
    // The clock freezes once the frame count runs: it must end after STALL_POLLS, not MAX_POLLS,
    // and the bring-up unwinds (console-only) with the panel held in reset.
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    let mut evs = Vec::new();
    let r = {
        let mut g = FreezeOnScan(&mut f);
        up(&mut g, SRC, &mut |e| evs.push(e))
    };
    let e = r.unwrap_err();
    let Some(Event::Scan(s)) = evs.iter().find(|e| matches!(e, Event::Scan(_))) else { panic!("{evs:?}") };
    assert!(s.clock_stalled && s.dead());
    assert_eq!(e.step, Step::Scan);
    assert_unwound_reset(&f, saved, true);
}

#[test]
fn a_stopped_clock_ends_a_wait_after_stall_polls() {
    let mut f = Fake::new();
    f.freeze_at = 0;
    let before = f.writes.len();
    assert!(!delay(&mut f, 1_000));
    assert!(poll(&mut f, 1_000, |_| false).is_err());
    assert_eq!(f.writes.len(), before);
}

/// Freezes the fake's clock at the frame count's first read of the channel's progress.
struct FreezeOnScan<'a>(&'a mut Fake);
impl Hw for FreezeOnScan<'_> {
    fn read(&mut self, a: usize) -> u32 {
        if a == video::CH0_STATUS0 {
            self.0.freeze_at = 0; // the frame count has started
        }
        self.0.read(a)
    }
    fn write(&mut self, a: usize, v: u32) {
        self.0.write(a, v)
    }
    fn now_us(&mut self) -> Option<u64> {
        self.0.now_us()
    }
    fn gpio_out(&mut self, p: u32, l: bool) {
        self.0.gpio_out(p, l)
    }
    fn gpio_in(&mut self, p: u32) -> bool {
        self.0.gpio_in(p)
    }
}

// ---- review-684 L9: the watch after bring-up -------------------------------------------------------------------------

#[test]
fn a_watch_on_a_live_scan_is_ok_and_a_dead_one_tears_down_display_off_first() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    let up = run(&mut f).0.unwrap();
    assert_eq!(up.saved_ldo, saved);
    let mut w = watch::Watch::new(up.saved_ldo);
    let judge = |f: &mut Fake, w: &mut watch::Watch| {
        let s = watch::sample(f);
        w.judge(s, || watch::still(f, &s))
    };
    assert_eq!(judge(&mut f, &mut w), watch::Verdict::Ok);
    for _ in 0..1234 {
        f.now_us(); // time passes between samples
    }
    assert_eq!(judge(&mut f, &mut w), watch::Verdict::Ok);
    f.dma_dead = true;
    let _ = judge(&mut f, &mut w); // the first still sample: nothing to compare with that is still
    let _ = judge(&mut f, &mut w); // stall 1, confirmed over CONFIRM_US
    assert_eq!(judge(&mut f, &mut w), watch::Verdict::Dead(watch::Dead::Stalled));
    let before = f.headers().len();
    let t = watch::teardown(&mut f, w.saved_ldo);
    assert!(t.off_sent && t.stop.stopped() && t.stop.chen & 1 == 0);
    // display off went out before the unwind, then everything is down with the panel held in reset
    assert_eq!(f.headers()[before..], [0x0000_2805]);
    assert_unwound_reset(&f, saved, true);
    assert_eq!(f.regs[&video::GDMA_CHEN0], 0x100);
}

#[test]
fn a_channel_that_does_not_stop_is_reported_and_not_reset_under_its_burst() {
    // #689 L1: a stuck channel may hold an AXI read open; power_off would reset DW-GDMA under it
    let mut f = Fake::new();
    let up = run(&mut f).0.unwrap();
    f.stop_mode = StopMode::Stuck;
    let t = watch::teardown(&mut f, up.saved_ldo);
    assert_eq!((t.stop.via, t.stop.chen & 1), (video::StopVia::Stuck, 1));
    // every step was tried first
    assert!(t.stop.suspend_us.is_some() && t.stop.abort_us.is_some());
    // no controller reset, its clocks left on
    assert_eq!(f.regs[&HP_RST_EN0] & video::RST_EN_GDMA, 0);
    assert_ne!(f.regs[&video::SOC_CLK_CTRL0] & video::GDMA_CPU_CLK_EN, 0);
    // review-684-dsi M1: nor the bridge it writes: enabled, DPI output on, out of reset, DSI APB clock on
    assert_eq!(f.regs[&0x500A_0804] & 1, 1);
    assert_eq!(f.regs[&video::BRG_DPI_MISC_CONFIG] & 1, 1);
    assert_eq!(f.regs[&HP_RST_EN0] & RST_EN_DSI_BRG, 0);
    assert_ne!(f.regs[&SOC_CLK_CTRL1] & DSI_SYS_CLK_EN, 0);
    // the host and PHY stay up too (the bridge drains into them); only the panel is held in reset
    assert_eq!((f.regs[&PHY_RSTZ], f.regs[&PWR_UP]), (0xF, 1));
    assert_eq!(f.gpio.last(), Some(&(17, true)));
}

#[test]
fn the_watch_needs_its_latch_clear_to_see_a_dead_engine() {
    // review-684-dsi M2: the bench's reload mode (progress counter still), N healthy periods with the latch cleared
    // at each sample, then the engine dies: Dead(Stalled) within STALLS_TO_DEAD + 1 polls. Without the clear in
    // `watch::sample` the held latch would read as life for ever.
    let mut f = Fake::new();
    f.status_frozen = true;
    let up = run(&mut f).0.unwrap();
    let mut w = watch::Watch::new(up.saved_ldo);
    let poll = |f: &mut Fake, w: &mut watch::Watch| {
        for _ in 0..4_000 {
            f.now_us(); // ~20 ms between samples, more than a frame
        }
        let s = watch::sample(f);
        (s.done, w.judge(s, || watch::still(f, &s)))
    };
    for _ in 0..20 {
        assert_eq!(poll(&mut f, &mut w), (true, watch::Verdict::Ok));
    }
    f.dma_dead = true;
    let mut polls = 0;
    let verdict = loop {
        polls += 1;
        let (_, v) = poll(&mut f, &mut w);
        if v != watch::Verdict::Ok || polls > 10 {
            break v;
        }
    };
    assert_eq!(verdict, watch::Verdict::Dead(watch::Dead::Stalled));
    assert!(polls <= watch::STALLS_TO_DEAD + 1, "dead after {polls} polls");
}

// ---- review-684-dsi M3: the escalating channel stop ------------------------------------------------------------------

/// Bring scan-out up, set how the channel takes a stop, tear down; the stop as reported.
fn teardown_with(mode: StopMode) -> (Fake, video::Stop) {
    let mut f = Fake::new();
    let up = run(&mut f).0.unwrap();
    f.stop_mode = mode;
    let t = watch::teardown(&mut f, up.saved_ldo);
    (f, t.stop)
}

#[test]
fn a_disable_that_takes_at_once_needs_no_escalation() {
    let (f, s) = teardown_with(StopMode::Immediate);
    assert_eq!((s.via, s.chen, s.suspend_us, s.abort_us), (video::StopVia::Disabled, 0, None, None));
    assert!(f.wrote(video::GDMA_CHEN1).is_empty() && !f.wrote(video::GDMA_CHEN0).contains(&video::CHEN0_SUSPEND));
}

#[test]
fn a_disable_that_waits_for_the_block_end_is_still_a_plain_disable() {
    // the M3 case: CH_EN drops only when the current 16 ms reload block ends; a 1 ms wait would have called it stuck
    let (f, s) = teardown_with(StopMode::AtBlockEnd);
    assert_eq!((s.via, s.chen, s.suspend_us), (video::StopVia::Disabled, 0, None));
    assert!(s.disable_us > video::RESET_US && s.disable_us <= 16_013, "{s:?}");
    assert_eq!(f.regs[&HP_RST_EN0] & video::RST_EN_GDMA, video::RST_EN_GDMA); // then the normal power-off
}

#[test]
fn a_disable_that_needs_a_suspend_escalates_once() {
    let (f, s) = teardown_with(StopMode::NeedsSuspend);
    assert_eq!((s.via, s.chen, s.abort_us, s.suspend_acked), (video::StopVia::Suspended, 0, None, true));
    assert!(s.disable_us > video::DISABLE_US && s.suspend_us.is_some());
    // suspend (bits 16 + 24), then the disable again
    let w = f.wrote(video::GDMA_CHEN0);
    let i = w.iter().position(|v| *v == video::CHEN0_SUSPEND).unwrap();
    assert_eq!(w[i + 1], 0x100);
    assert!(f.wrote(video::GDMA_CHEN1).is_empty());
}

#[test]
fn a_channel_only_an_abort_stops_is_aborted_through_chen1() {
    let (f, s) = teardown_with(StopMode::NeedsAbort);
    assert_eq!((s.via, s.chen), (video::StopVia::Aborted, 0));
    assert!(s.suspend_us.is_some() && s.abort_us.is_some());
    // ch_abort bit 0 + ch_abort_we bit 8
    assert_eq!(f.wrote(video::GDMA_CHEN1), [0x101]);
    // stopped, so the rest of the teardown ran: DW-GDMA reset, the bridge off
    assert_ne!(f.regs[&HP_RST_EN0] & video::RST_EN_GDMA, 0);
    assert_eq!(f.regs[&0x500A_0804] & 1, 0);
}

#[test]
fn the_stop_steps_are_each_bounded() {
    let (_, s) = teardown_with(StopMode::Stuck);
    assert!(s.disable_us <= video::DISABLE_US + 10);
    assert!(s.suspend_us.unwrap() <= video::SUSPEND_US + video::RESET_US + 20);
    assert!(s.abort_us.unwrap() <= video::ABORT_US + video::RESET_US + 20);
}

#[test]
fn a_suspend_that_is_never_acknowledged_is_recorded_as_such() {
    // review-684-dsi L3: the CH_SUSPENDED wait times out and only the second disable takes
    let (_, s) = teardown_with(StopMode::SecondDisable);
    assert_eq!((s.via, s.chen, s.suspend_acked, s.abort_us), (video::StopVia::Suspended, 0, false, None));
    assert!(s.suspend_us.unwrap() > video::SUSPEND_US); // the full suspend wait ran out
}

// ---- #632: the frame latch's one owner, and the scan-out retarget ----------------------------------------------------

#[test]
fn take_frame_counts_a_latch_once_and_sample_with_leaves_it_alone() {
    let mut f = Fake::new();
    run(&mut f).0.unwrap();
    let _ = video::take_frame(&mut f); // whatever bring-up left latched
    let armed = f.rearms;
    assert!(!video::take_frame(&mut f), "no frame end since the take");
    assert_eq!(f.rearms, armed, "no frame, no re-arm");
    for _ in 0..4_000 {
        f.now_us(); // more than a frame
    }
    // The watch's sample with the count's answer does not touch the latch: the counter still sees the frame.
    let s = watch::sample_with(&mut f, false);
    assert!(!s.done);
    assert!(video::take_frame(&mut f), "the latch was left for its owner");
    assert_eq!(f.rearms, armed + 1, "#917: a taken frame re-arms the ring");
    assert!(!video::take_frame(&mut f), "and cleared by it");
    // Before #632 `sample` cleared the latch itself; it still does, for the boot-time users.
    for _ in 0..4_000 {
        f.now_us();
    }
    assert!(watch::sample(&mut f).done);
    assert!(!video::take_frame(&mut f));
}

#[test]
fn a_watch_fed_by_the_frame_counter_still_sees_a_dead_engine() {
    // #632: in prod the frame counter takes the latch every serve round and the watch samples with its answer
    // (`sample_with`); a healthy reload-mode engine stays Ok, a dead one is Dead(Stalled) within STALLS_TO_DEAD + 1.
    let mut f = Fake::new();
    f.status_frozen = true;
    let up = run(&mut f).0.unwrap();
    let mut w = watch::Watch::new(up.saved_ldo);
    let mut frames = 0u32;
    let poll = |f: &mut Fake, w: &mut watch::Watch, frames: &mut u32| {
        let seen = *frames;
        for _ in 0..400 {
            for _ in 0..10 {
                f.now_us();
            }
            *frames += video::take_frame(f) as u32; // the serve loop's rounds
        }
        let s = watch::sample_with(f, *frames != seen);
        w.judge(s, || watch::still(f, &s))
    };
    for _ in 0..20 {
        assert_eq!(poll(&mut f, &mut w, &mut frames), watch::Verdict::Ok);
    }
    assert!(frames >= 19, "{frames} frames counted");
    f.dma_dead = true;
    let mut polls = 0;
    let verdict = loop {
        polls += 1;
        let v = poll(&mut f, &mut w, &mut frames);
        if v != watch::Verdict::Ok || polls > 10 {
            break v;
        }
    };
    assert_eq!(verdict, watch::Verdict::Dead(watch::Dead::Stalled));
    assert!(polls <= watch::STALLS_TO_DEAD + 1, "dead after {polls} polls");
}

// ---- #632: list mode over a ring of items -------------------------------------------------------------------------------------------------------------------------------------

#[test]
fn a_ring_item_is_a_valid_not_last_frame_into_the_bridge() {
    let w = video::lli_words(0x4812_0000, 0x4801_FD00, video::FRAME_ITEMS);
    assert_eq!((w[0], w[1], w[2], w[3]), (0x4812_0000, 0, video::BRIDGE_FIFO, 0));
    assert_eq!(w[4], video::FRAME_ITEMS - 1);
    assert_eq!(w[6], 0x4801_FD00 | 1, "next item through master 1 (memory)");
    assert_eq!((w[8], w[video::LLI_CTL_HI_WORD]), (video::CTL_LO, video::CTL_HI | video::LLI_VALID));
    assert_eq!(w[video::LLI_CTL_HI_WORD] & video::LLI_LAST, 0, "a ring never ends");
    assert!(w[10..].iter().all(|v| *v == 0));
    assert_eq!(video::lli_words(0, 0x4801_FD3F, 1)[6], 0x4801_FD00 | 1, "the low six bits are not an address");
}

#[test]
fn a_ring_source_programs_list_mode_and_its_first_item_only() {
    let mut f = Fake::new();
    let src = video::Source::ring_for_test(0x4801_0000, 0x4FF2_0000);
    let r = up(&mut f, src, &mut |_| {});
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(f.regs[&video::CH0_CFG0] & 0xF, video::CFG0_LIST);
    assert_eq!(f.regs[&video::CH0_LLP0], 0x4FF2_0000 | 1);
    assert!(f.wrote(video::CH0_SAR0).is_empty(), "SAR comes from the item, never written");
    assert!(f.wrote(video::CH0_BLOCK_TS0).is_empty());
}
