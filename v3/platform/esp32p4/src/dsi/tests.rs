//! Stage 1 against a fake register file and clock: the happy path's writes, and every timeout ending in an unwind
//! and a return (the console-only degrade), never a hang.
extern crate std;
use super::*;
use std::collections::HashMap;
use std::vec::Vec;

/// Registers hold what was written (reset values preset); `phy_status` is synthesised from the clock. Every
/// `now_us` advances the clock by `step_us` (5 µs: the 135 ms reset stays under the test poll backstop) until `freeze_at`, after which it stands still (a stopped timer).
struct Fake {
    regs: HashMap<usize, u32>,
    writes: Vec<(usize, u32)>,
    gpio: Vec<(u32, bool)>,
    level17: bool,
    now: u64,
    step_us: u64,
    freeze_at: u64,
    timer_dead: bool,
    phy_on_at: Option<u64>,
    lock_after: Option<u64>,
    stop_after: Option<u64>,
}
impl Fake {
    fn new() -> Fake {
        let mut regs = HashMap::new();
        regs.insert(VERSION, VERSION_RESET);
        regs.insert(BRG_DMA_REQ_CFG, BRG_BURST_LEN_RESET);
        regs.insert(REF_CLK_CTRL1, REF_240M_EN | (REF_20M_DIV_RESET << REF_20M_DIV_SHIFT));
        regs.insert(REF_CLK_CTRL2, REF_20M_EN);
        regs.insert(LDO_VO3, 0x0000_1234);
        regs.insert(LDO_VO3_ANA, 0x0000_0042);
        Fake {
            regs,
            writes: Vec::new(),
            gpio: Vec::new(),
            level17: false,
            now: 1_000,
            step_us: 5,
            freeze_at: u64::MAX,
            timer_dead: false,
            phy_on_at: None,
            lock_after: Some(300),
            stop_after: Some(600),
        }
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
        *self.regs.get(&addr).unwrap_or(&0)
    }
    fn write(&mut self, addr: usize, v: u32) {
        self.writes.push((addr, v));
        self.regs.insert(addr, v);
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
    assert!(up.took_us >= RESET_PRE_US + RESET_PULSE_US + RESET_POST_US + LDO_SETTLE_US);
    assert_eq!(evs.len(), 6);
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
    assert_eq!(f.regs[&PHY_IF_CFG], 1);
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
    assert_eq!(f.regs[&LDO_VO3], saved.0);
    assert_eq!(f.regs[&LDO_VO3_ANA], saved.1);
    assert_eq!(f.regs.get(&PERI_CLK_CTRL03).unwrap_or(&0) & (DPICLK_EN | DPHY_CFG_CLK_EN | DPHY_PLL_REFCLK_EN), 0);
    assert_eq!(f.gpio.last(), Some(&(17, false)));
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
