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
        if addr == PHY_STATUS {
            let since = self.phy_on_at.map(|t| self.now - t);
            let after = |d: Option<u64>| matches!((since, d), (Some(s), Some(d)) if s >= d);
            return (if after(self.lock_after) { PHY_LOCK } else { 0 })
                | (if after(self.stop_after) { PHY_STOPSTATE_2LANES } else { 0 });
        }
        match addr {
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
}

fn run(f: &mut Fake) -> (Result<Up, Fail>, Vec<Event>) {
    let mut evs = Vec::new();
    let r = up(f, &mut |e| evs.push(e));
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
    assert_eq!(evs.len(), 6 + 1 + 5 + 3 + 2 + 2);
    assert!(matches!(evs[5], Event::Reset { released: true, .. }));
    // the LDO: 9/6 uncalibrated, enabled, software owned, the current limit off again
    let Event::Ldo(l) = evs[0] else { panic!("{:?}", evs[0]) };
    assert_eq!((l.dref, l.mul), (9, 6));
    assert_eq!(l.after.0 & (LDO_XPD | LDO_FORCE_TIEH_SEL | LDO_TIEH_SEL | LDO_TIEH), LDO_XPD | LDO_FORCE_TIEH_SEL);
    assert_eq!(l.after.1 >> 23, (9 << 5) | (1 << 3) | 6); // dref 9, en_vdet, mul 6, en_cur_lim 0
                                                          // the SPLL trigger words
    assert_eq!(f.wrote(PMU_IMM_HP_CK_POWER), [0x1100_0000, 0x0004_0000]);
}

#[test]
fn clocks_and_phy_words_are_the_specs() {
    let mut f = Fake::new();
    run(&mut f).0.unwrap();
    assert_eq!(f.regs[&PERI_CLK_CTRL03], 0x0000_04A3); // div 4, en, src 1, refclk en, cfg en
    assert_eq!(f.regs[&PERI_CLK_CTRL02] >> 30, 0);
    assert_eq!(f.regs[&SOC_CLK_CTRL1], DSI_SYS_CLK_EN);
    assert_eq!(f.wrote(HP_RST_EN0), [RST_EN_DSI_BRG, 0]); // the bridge reset pulse
    assert_eq!(f.regs[&PHY_IF_CFG], 0x3F01);
    assert_eq!(f.regs[&PWR_UP], 1);
    assert_eq!(f.wrote(PHY_RSTZ), [0x1, 0x1, 0x3, 0x7, 0xF]);
    // the test interface: per pair, testen + address, then the data; in IDF's order
    let tst1 = f.wrote(PHY_TST_CTRL1);
    assert_eq!(tst1, [0x10044, 0x54, 0x10022, 0x88, 0x10019, 0x30, 0x10017, 0x00, 0x10018, 0x11, 0x10018, 0x81]);
    assert_eq!(f.wrote(PHY_TST_CTRL0).len(), 6 * 5);
    assert!(f.wrote(PHY_TST_CTRL0).iter().all(|v| v & 1 == 0)); // testclr never pulsed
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
    assert_eq!(evs.last(), Some(&Event::Unwound(Step::PllLock)));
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
    assert_eq!(wait_bits(&mut f, PHY_STATUS, PHY_LOCK, 10), Err((10, 0)));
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
    let e = up(&mut s, &mut |_| {}).unwrap_err();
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
    assert_eq!(f.regs[&MODE_CFG], 1);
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
    assert_eq!(evs.last(), Some(&Event::Unwound(Step::Dcs)));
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
    let e = up(&mut d, &mut |_| {}).unwrap_err();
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
    // review-684 M3: display on never goes out in command mode
    assert!(!h.contains(&0x0000_2905));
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
    assert!(matches!(evs[evs.len() - 1], Event::PowerMode(Ok(_))));
}

#[test]
fn an_init_command_that_never_drains_names_its_index_and_unwinds() {
    let mut f = Fake::new();
    let saved = (f.regs[&LDO_VO3], f.regs[&LDO_VO3_ANA]);
    f.stuck_at = STAGE2_HEADERS + 6; // the 6th init command (index 5, B3) goes in, never out
    let (r, evs) = run(&mut f);
    let e = r.unwrap_err();
    assert_eq!((e.step, e.value >> 24), (Step::Init, 5));
    assert_eq!(evs.last(), Some(&Event::Unwound(Step::Init)));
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
