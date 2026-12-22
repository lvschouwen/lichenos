//! The MIPI DSI display path of the badge (#684 First Light): ST7703 720x720 panel, 2 lanes at 1000 Mbps.
//!
//! Stage 1, here: the VO3 LDO (VDD_MIPI_DPHY 2.5 V), the SPLL power-up, the DSI APB/PHY/DPI clocks and the bridge
//! reset, host and D-PHY power-up, the PHY PLL, lock, lane stop state, and the panel reset on GPIO17. The register
//! sequence is display-spec sections 1-3, itself IDF v6.1's `esp_lcd_new_dsi_bus` with v2's configuration.
//! Stage 2, `link` and `dcs`: the host's command-mode setup, DCS writes and BTA reads of the panel (section 4).
//! Stage 3, `panel` and `bono`: the ST7703 init in command mode (section 5).
//! Stage 4, `video`: DPI scan-out from the kernel's framebuffer in DW-GDMA reload mode, display on behind it, and a
//! frame count (section 6).
//!
//! The sequence is written against `Hw`, so the host tests drive it with a fake register file and clock: every wait
//! is bounded by time AND by a poll backstop (a timer that stops must not hang the boot), and a failure unwinds what
//! was done in reverse and returns, so the kernel carries on console-only.
pub mod bono;
pub mod dcs;
pub mod ldo;
pub mod link;
pub mod panel;
pub mod pll;
pub mod regs;
#[cfg(test)]
mod tests;
pub mod video;
pub mod watch;

use regs::*;

/// What the sequence needs from the board. The kernel implements it on `mmio`, `gpio` and its own timebase.
pub trait Hw {
    fn read(&mut self, addr: usize) -> u32;
    fn write(&mut self, addr: usize, v: u32);
    /// Monotonic microseconds; `None` if the timer does not answer.
    fn now_us(&mut self) -> Option<u64>;
    fn gpio_out(&mut self, pin: u32, level: bool);
    fn gpio_in(&mut self, pin: u32) -> bool;
    /// A frame block completed: mark the scan-out ring's items valid again (#917; `dma::rearm_ring`). The engine
    /// clears an item's valid bit when it writes the item back (ESP32-P4 TRM 7.5, "LLI write-back"). The tests' boards
    /// have no ring.
    fn rearm_ring(&mut self) {}
}

/// Bounds of the waits, from display-spec section 3 (IDF waits forever).
pub const PLL_LOCK_US: u64 = 10_000;
pub const STOP_STATE_US: u64 = 10_000;
/// IDF has no settle wait after the LDO; 1 ms costs nothing.
pub const LDO_SETTLE_US: u64 = 1_000;
/// After the SPLL power-up trigger.
pub const SPLL_SETTLE_US: u64 = 50;
/// The panel reset (`esp_lcd_st7703.c` `panel_st7703_reset`): inactive 5 ms, asserted 10 ms, released 120 ms
/// before the first command.
pub const RESET_PRE_US: u64 = 5_000;
pub const RESET_PULSE_US: u64 = 10_000;
pub const RESET_POST_US: u64 = 120_000;
/// The backstop on polls per wait: far above what any real wait needs (a 120 ms delay at one poll per ~50 ns is
/// 2.4 M), and it ends a wait on a timer that stopped advancing. The host tests use a small one so that a frozen fake
/// clock ends quickly; the logic is the same.
#[cfg(not(test))]
pub const MAX_POLLS: u32 = 50_000_000;
#[cfg(test)]
pub const MAX_POLLS: u32 = 100_000;
/// Polls in a row with `now_us` standing still after which a wait gives up (review-684 L10): a clock that stopped
/// ends the wait at once and the display degrades to console-only, instead of spinning to `MAX_POLLS` (seconds at
/// 360 MHz, past the 5 s RWDT on a flash boot). Real polls take tens of ns against a 1 us tick, so 10 000 still polls
/// is a stopped clock, never a slow one.
#[cfg(not(test))]
pub const STALL_POLLS: u32 = 10_000;
#[cfg(test)]
pub const STALL_POLLS: u32 = 50;

/// Elapsed time for a bounded wait: `tick` gives the microseconds since `start`, or None once the timer stopped
/// answering or has not advanced for `STALL_POLLS` ticks.
pub struct Elapsed {
    t0: u64,
    last: u64,
    still: u32,
}
impl Elapsed {
    pub fn start(hw: &mut impl Hw) -> Option<Elapsed> {
        hw.now_us().map(|t| Elapsed { t0: t, last: t, still: 0 })
    }
    pub fn tick(&mut self, hw: &mut impl Hw) -> Option<u64> {
        let t = hw.now_us()?;
        if t == self.last {
            self.still += 1;
            if self.still >= STALL_POLLS {
                return None;
            }
        } else {
            (self.last, self.still) = (t, 0);
        }
        Some(t.saturating_sub(self.t0))
    }
}

/// Where the bring-up stopped. Ordered: the failing step and everything before it is unwound. A delay that fails
/// (the timer stopped) fails the step it belongs to, with value 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    /// The timer did not answer before anything was done.
    Timer,
    Ldo,
    Spll,
    Clk,
    Host,
    PllLock,
    StopState,
    Reset,
    /// Stage 2: the host's command-mode words did not read back (value: their index in `link::HOST_SETUP`).
    HostCfg,
    /// Stage 2: a DCS write did not leave the FIFOs (value: `cmd_pkt_status`).
    Dcs,
    /// Stage 3: an init command did not leave the FIFOs (value: see `panel::init`).
    Init,
    /// Stage 4: the DMA reset or a video word (value: see `video::VideoFail`, packed by `video_fail`).
    Video,
    /// Stage 4: display on did not go out in video mode (value as `Init`).
    DisplayOn,
    /// Stage 4: the engine did not move or reported an error over the scan window (value: `ch0 int_st0`).
    Scan,
}
impl Step {
    pub const fn name(self) -> &'static str {
        match self {
            Step::Timer => "timer",
            Step::Ldo => "ldo",
            Step::Spll => "spll",
            Step::Clk => "clk",
            Step::Host => "host",
            Step::PllLock => "pll-lock",
            Step::StopState => "stop-state",
            Step::Reset => "reset",
            Step::HostCfg => "host-cfg",
            Step::Dcs => "dcs",
            Step::Init => "init",
            Step::Video => "video",
            Step::DisplayOn => "display-on",
            Step::Scan => "scan",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fail {
    pub step: Step,
    /// The register value that decided it (PHY status, a clock word), 0 where none.
    pub value: u32,
    /// How long the failing wait ran.
    pub waited_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LdoReport {
    pub efuse: ldo::Vo3Efuse,
    pub dref: u8,
    pub mul: u8,
    /// (`pmu_ext_ldo`, `pmu_ext_ldo_ana`) before and after.
    pub before: (u32, u32),
    pub after: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClkReport {
    pub ref_clk_ctrl1: u32,
    pub ref_clk_ctrl2: u32,
    pub peri_clk_ctrl02: u32,
    pub peri_clk_ctrl03: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdReport {
    pub version: u32,
    /// Bridge `dma_req_cfg` before anything writes it.
    pub brg_dma_req_cfg: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhyReport {
    pub pll: pll::Pll,
    pub phy_rstz: u32,
    pub lock_us: u64,
    pub stop_us: u64,
    pub status: u32,
}

/// One evidence record per step, handed to the caller as it happens (the kernel prints one row each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Ldo(LdoReport),
    Spll,
    Clk(ClkReport),
    Id(IdReport),
    Phy(PhyReport),
    /// The pin read back low at the end.
    Reset {
        released: bool,
        took_us: u64,
    },
    /// Stage 2: the host words of `link::HOST_SETUP` and `cmd_mode_cfg`, read back.
    Host([u32; 10]),
    /// A DCS read: the command and what came back (or why nothing did).
    Read(u8, Result<dcs::Read, dcs::ReadFail>),
    /// A DCS write: the command, its parameter count, time and error words.
    Write(u8, usize, dcs::Sent),
    /// Stage 3: the panel init went out.
    Init(panel::InitReport),
    /// Stage 3: RDDPM after the init (evidence only).
    PowerMode(Result<dcs::Read, dcs::ReadFail>),
    /// Stage 4: scan-out programmed and started (words read back).
    Video(video::VideoReport),
    /// Stage 4: display on, sent in video mode.
    DisplayOn(panel::InitReport),
    /// Stage 4: the frame count over the scan window (tier 2).
    Scan(video::Scan),
    /// The failure was unwound down to and including this step; with scan-out running, how the channel stopped
    /// (`StopVia::Stuck`: it did not, and the video path was left as it was, #689 L1).
    Unwound(Step, Option<video::Stop>),
}

/// The state the bring-up leaves on success: PHY locked, panel out of reset, host in command mode with the panel
/// answering (or not) to DCS reads, the panel initialised up to sleep out in command mode (display on waits for video).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Up {
    pub phy: PhyReport,
    /// The tier-2 reading: running, but possibly off-rate or underrunning (`Scan::healthy`).
    pub scan: video::Scan,
    pub took_us: u64,
    /// The LDO words before the bring-up, for a later teardown (`watch::teardown`).
    pub saved_ldo: (u32, u32),
}

fn modify(hw: &mut impl Hw, addr: usize, clear: u32, set: u32) {
    let v = hw.read(addr);
    hw.write(addr, (v & !clear) | set);
}

/// Call `done` until it returns true, for at most `budget_us` and `MAX_POLLS` calls. Ok(us) or Err(us); a dead
/// timer is an Err at once, a stopped one after `STALL_POLLS`.
pub fn poll<H: Hw>(hw: &mut H, budget_us: u64, mut done: impl FnMut(&mut H) -> bool) -> Result<u64, u64> {
    let Some(mut clock) = Elapsed::start(hw) else { return Err(0) };
    let mut dt = 0;
    for _ in 0..MAX_POLLS {
        let ok = done(hw);
        let Some(t) = clock.tick(hw) else { return Err(dt) };
        dt = t;
        if ok {
            return Ok(dt);
        }
        if dt > budget_us {
            return Err(dt);
        }
    }
    Err(budget_us)
}

/// Poll `addr` until `pred(v)`, bounded as `poll`. Ok(us, value), or Err(us, last value).
pub fn wait_until<H: Hw>(
    hw: &mut H,
    addr: usize,
    budget_us: u64,
    pred: impl Fn(u32) -> bool,
) -> Result<(u64, u32), (u64, u32)> {
    let mut v = 0;
    let r = poll(hw, budget_us, |hw| {
        v = hw.read(addr);
        pred(v)
    });
    match r {
        Ok(us) => Ok((us, v)),
        Err(us) => Err((us, if us == 0 { hw.read(addr) } else { v })),
    }
}

/// Poll `addr` until `(v & mask) == mask`, bounded as `poll`.
pub fn wait_bits(hw: &mut impl Hw, addr: usize, mask: u32, budget_us: u64) -> Result<(u64, u32), (u64, u32)> {
    wait_until(hw, addr, budget_us, |v| v & mask == mask)
}

/// Wait `us`, bounded by `MAX_POLLS` and `STALL_POLLS`. False if the timer is dead or stopped advancing.
pub fn delay(hw: &mut impl Hw, us: u64) -> bool {
    let Some(mut clock) = Elapsed::start(hw) else { return false };
    for _ in 0..MAX_POLLS {
        match clock.tick(hw) {
            Some(t) if t >= us => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

/// The scan window: 1 s as display-spec step 9 (about 62 frames). Host tests use a short one.
#[cfg(not(test))]
pub const SCAN_US: u64 = 1_000_000;
#[cfg(test)]
pub const SCAN_US: u64 = 200_000;
/// A command's completion bound in video mode: LP commands only go out in blanking, a frame is 16 ms.
pub const DONE_VIDEO_MODE_US: u64 = 100_000;

/// The display bring-up so far (stages 1 to 4), scanning out of `src` (the framebuffer, cleared and written back by
/// the caller). On failure everything done so far is unwound (`unwind`) before it returns.
pub fn up(hw: &mut impl Hw, src: video::Source, ev: &mut dyn FnMut(Event)) -> Result<Up, Fail> {
    // The panel reset pin is driven to its released level first, as `esp_lcd_new_panel_st7703` does.
    hw.gpio_out(PANEL_RESET_PIN, false);
    let Some(t0) = hw.now_us() else { return Err(Fail { step: Step::Timer, value: 0, waited_us: 0 }) };
    let saved_ldo = (hw.read(LDO_VO3), hw.read(LDO_VO3_ANA));
    let r = sequence(hw, ev, saved_ldo).and_then(|phy| {
        link::link(hw, ev)?;
        ev(Event::Init(panel::init(hw)?));
        ev(Event::PowerMode(dcs::read(hw, 0x0A, 1)));
        let scan = scan_out(hw, src, ev)?;
        Ok((phy, scan))
    });
    match r {
        Ok((phy, scan)) => Ok(Up { phy, scan, took_us: hw.now_us().unwrap_or(t0).saturating_sub(t0), saved_ldo }),
        Err(f) => {
            let chen = unwind(hw, f.step, saved_ldo);
            ev(Event::Unwound(f.step, chen));
            Err(f)
        }
    }
}

fn sequence(hw: &mut impl Hw, ev: &mut dyn FnMut(Event), saved_ldo: (u32, u32)) -> Result<PhyReport, Fail> {
    let fail = |step, value, waited_us| Fail { step, value, waited_us };
    let l = ldo_on(hw, saved_ldo).map_err(|v| fail(Step::Ldo, v, 0))?;
    ev(Event::Ldo(l));
    spll_on(hw).then_some(()).ok_or(fail(Step::Spll, 0, 0))?;
    ev(Event::Spll);
    ev(Event::Clk(clocks_on(hw).map_err(|v| fail(Step::Clk, v, 0))?));
    let id = IdReport { version: hw.read(VERSION), brg_dma_req_cfg: hw.read(BRG_DMA_REQ_CFG) };
    ev(Event::Id(id));
    // A host that reads all zeros or all ones is not clocked or not out of reset: touching more of it would fault.
    if id.version == 0 || id.version == !0 {
        return Err(fail(Step::Host, id.version, 0));
    }
    let phy = phy_up(hw)?;
    ev(Event::Phy(phy));
    let t = hw.now_us().unwrap_or(0);
    let released = panel_reset(hw);
    let took_us = hw.now_us().unwrap_or(t).saturating_sub(t);
    ev(Event::Reset { released: released == Some(true), took_us });
    match released {
        Some(true) => Ok(phy),
        Some(false) => Err(fail(Step::Reset, 1, took_us)),
        None => Err(fail(Step::Reset, 0, took_us)),
    }
}

/// Stage 4: start scan-out, then display on behind it (v2's order: the glass only ever shows a driven stream), then
/// count frames. A count that shows the engine dead fails the step; a live but off-rate or underrunning scan is
/// reported, not unwound, so the owner can still look at it.
fn scan_out(hw: &mut impl Hw, src: video::Source, ev: &mut dyn FnMut(Event)) -> Result<video::Scan, Fail> {
    let v = video::start(hw, src).map_err(|e| Fail { step: Step::Video, value: video_fail(e), waited_us: 0 })?;
    ev(Event::Video(v));
    let on = panel::display_on(hw, DONE_VIDEO_MODE_US).map_err(|f| Fail { step: Step::DisplayOn, ..f })?;
    ev(Event::DisplayOn(on));
    let s = video::measure(hw, SCAN_US);
    ev(Event::Scan(s));
    if s.dead() {
        return Err(Fail { step: Step::Scan, value: s.dma_st, waited_us: s.window_us });
    }
    Ok(s)
}

/// `VideoFail` as one word: kind in the top byte (1 DMA reset, 2 host word, 3 program), detail below.
pub fn video_fail(e: video::VideoFail) -> u32 {
    match e {
        video::VideoFail::DmaReset(v) => 1 << 24 | (v & 0xFF_FFFF),
        video::VideoFail::HostWord(i) => 2 << 24 | i as u32,
        video::VideoFail::Program(v) => 3 << 24 | (v & 0xFF_FFFF),
    }
}

/// `esp_ldo_acquire_channel` for a software-owned fixed channel: current limit on, voltage, owner = software, ripple
/// suppression, enable, current limit off; then settle. Err(`pmu_ext_ldo`) if the words do not read back as written,
/// Err(0) if the settle delay failed.
fn ldo_on(hw: &mut impl Hw, before: (u32, u32)) -> Result<LdoReport, u32> {
    let efuse = ldo::decode_efuse(hw.read(EFUSE_RD_MAC_SYS_2), hw.read(EFUSE_RD_MAC_SYS_3));
    let (dref, mul) = ldo::dref_mul(ldo::VO3_MV, &efuse);
    let field = ((dref as u32) << ANA_DREF_SHIFT) | ((mul as u32) << ANA_MUL_SHIFT);
    modify(hw, LDO_VO3_ANA, 0, ANA_EN_CUR_LIM);
    modify(hw, LDO_VO3, LDO_TIEH, 0); // Vref * mul, not the 3.3 V rail
    modify(hw, LDO_VO3_ANA, ANA_DREF | ANA_MUL, field);
    modify(hw, LDO_VO3, LDO_TIEH_SEL, LDO_FORCE_TIEH_SEL);
    modify(hw, LDO_VO3_ANA, 0, ANA_EN_VDET);
    modify(hw, LDO_VO3, 0, LDO_XPD);
    modify(hw, LDO_VO3_ANA, ANA_EN_CUR_LIM, 0);
    if !delay(hw, LDO_SETTLE_US) {
        return Err(0);
    }
    let after = (hw.read(LDO_VO3), hw.read(LDO_VO3_ANA));
    let ok = after.0 & (LDO_XPD | LDO_FORCE_TIEH_SEL | LDO_TIEH_SEL | LDO_TIEH) == LDO_XPD | LDO_FORCE_TIEH_SEL
        && after.1 & (ANA_DREF | ANA_MUL | ANA_EN_CUR_LIM) == field;
    ok.then_some(LdoReport { efuse, dref, mul, before, after }).ok_or(after.0)
}

/// PLL_F20M and PLL_F240M come from SPLL, which v3's clock code never powers (it powers CPLL only). Idempotent, in
/// the style of the CPLL lines of `clock.rs`; the proof is the PHY PLL lock.
fn spll_on(hw: &mut impl Hw) -> bool {
    // Write-trigger bits: plain writes, the zero bits trigger nothing.
    hw.write(PMU_IMM_HP_CK_POWER, IMM_SPLL_POWER);
    hw.write(PMU_IMM_HP_CK_POWER, IMM_SPLL_GATE);
    delay(hw, SPLL_SETTLE_US)
}

/// The APB clock and the bridge reset first (a DSI register access before them may fault), then PLL_F20M as the
/// PHY config clock and PLL reference, and the 48 MHz DPI clock. Err(word) names the word that did not read back.
fn clocks_on(hw: &mut impl Hw) -> Result<ClkReport, u32> {
    modify(hw, SOC_CLK_CTRL1, 0, DSI_SYS_CLK_EN);
    let c1 = hw.read(SOC_CLK_CTRL1);
    if c1 & DSI_SYS_CLK_EN == 0 {
        return Err(c1);
    }
    modify(hw, HP_RST_EN0, 0, RST_EN_DSI_BRG);
    modify(hw, HP_RST_EN0, RST_EN_DSI_BRG, 0);
    modify(hw, REF_CLK_CTRL2, 0, REF_20M_EN);
    modify(hw, REF_CLK_CTRL1, 0, REF_240M_EN);
    modify(hw, PERI_CLK_CTRL02, DPHY_CLK_SRC, 0);
    let dpi = (DPICLK_SRC_PLL_F240M << DPICLK_SRC_SHIFT) | (DPICLK_DIV_48MHZ << DPICLK_DIV_SHIFT);
    modify(hw, PERI_CLK_CTRL03, DPICLK_SRC | DPICLK_DIV, DPHY_CFG_CLK_EN | DPHY_PLL_REFCLK_EN | dpi);
    modify(hw, PERI_CLK_CTRL03, 0, DPICLK_EN);
    let r = ClkReport {
        ref_clk_ctrl1: hw.read(REF_CLK_CTRL1),
        ref_clk_ctrl2: hw.read(REF_CLK_CTRL2),
        peri_clk_ctrl02: hw.read(PERI_CLK_CTRL02),
        peri_clk_ctrl03: hw.read(PERI_CLK_CTRL03),
    };
    if !clocks_ok(&r) {
        return Err(r.peri_clk_ctrl03);
    }
    Ok(r)
}

/// The four clock words as stage 1 needs them; the 20 MHz divider is the reset value, never written, but the PHY
/// PLL maths depends on it.
pub fn clocks_ok(r: &ClkReport) -> bool {
    let p3 = DPHY_CFG_CLK_EN | DPHY_PLL_REFCLK_EN | DPICLK_EN;
    let dpi = (DPICLK_SRC_PLL_F240M << DPICLK_SRC_SHIFT) | (DPICLK_DIV_48MHZ << DPICLK_DIV_SHIFT);
    r.ref_clk_ctrl1 & REF_240M_EN != 0
        && (r.ref_clk_ctrl1 & REF_20M_DIV) >> REF_20M_DIV_SHIFT == REF_20M_DIV_RESET
        && r.ref_clk_ctrl2 & REF_20M_EN != 0
        && r.peri_clk_ctrl02 & DPHY_CLK_SRC == 0
        && r.peri_clk_ctrl03 & (p3 | DPICLK_SRC | DPICLK_DIV) == p3 | dpi
}

/// `mipi_dsi_hal_init` then `mipi_dsi_hal_configure_phy_pll`, then the bounded lock and stop-state waits.
fn phy_up(hw: &mut impl Hw) -> Result<PhyReport, Fail> {
    let fail = |step, value, waited_us| Fail { step, value, waited_us };
    let Some(pll) = pll::configure(pll::REF_MHZ, pll::LANE_MBPS) else { return Err(fail(Step::Host, 0, 0)) };
    modify(hw, PHY_IF_CFG, N_LANES, 1); // two data lanes
    hw.write(PWR_UP, 1);
    modify(hw, PHY_RSTZ, 0, PHY_SHUTDOWNZ);
    modify(hw, PHY_RSTZ, PHY_RSTZ_BIT, 0);
    modify(hw, PHY_RSTZ, 0, PHY_RSTZ_BIT);
    modify(hw, PHY_RSTZ, 0, PHY_ENABLECLK);
    modify(hw, PHY_RSTZ, 0, PHY_FORCEPLL);
    let phy_rstz = hw.read(PHY_RSTZ);
    for (a, v) in pll::writes(&pll, pll::LANE_MBPS) {
        phy_write(hw, a, v);
    }
    let (lock_us, _) = wait_bits(hw, PHY_STATUS, PHY_LOCK, PLL_LOCK_US).map_err(|(t, v)| fail(Step::PllLock, v, t))?;
    let (stop_us, status) =
        wait_bits(hw, PHY_STATUS, PHY_STOPSTATE_2LANES, STOP_STATE_US).map_err(|(t, v)| fail(Step::StopState, v, t))?;
    Ok(PhyReport { pll, phy_rstz, lock_us, stop_us, status })
}

/// One PHY register through the test interface (`mipi_dsi_hal_phy_write_register`): the address latches on the
/// falling edge of testclk, the data on the rising edge. testclr is never pulsed, as IDF.
pub fn phy_write(hw: &mut impl Hw, addr: u8, val: u8) {
    hw.write(PHY_TST_CTRL0, 0);
    hw.write(PHY_TST_CTRL1, TST_EN | addr as u32);
    hw.write(PHY_TST_CTRL0, TST_CLK);
    hw.write(PHY_TST_CTRL0, 0);
    hw.write(PHY_TST_CTRL1, val as u32);
    hw.write(PHY_TST_CTRL0, TST_CLK);
    hw.write(PHY_TST_CTRL0, 0);
}

/// Released, asserted (high), released. Some(level read back low), None if a delay failed.
fn panel_reset(hw: &mut impl Hw) -> Option<bool> {
    hw.gpio_out(PANEL_RESET_PIN, false);
    delay(hw, RESET_PRE_US).then_some(())?;
    hw.gpio_out(PANEL_RESET_PIN, true);
    let ok = delay(hw, RESET_PULSE_US);
    hw.gpio_out(PANEL_RESET_PIN, false); // released even when the delay failed
    (ok && delay(hw, RESET_POST_US)).then_some(())?;
    Some(!hw.gpio_in(PANEL_RESET_PIN))
}

/// Undo the bring-up in reverse (display-spec section 10) for a failure at `at`: scan-out stopped (DMA channel off,
/// bridge DPI output and bridge off, DW-GDMA in reset and unclocked), host to command mode and the PHY
/// and host powered down, the PHY and DPI clocks off, the bridge back in reset and the DSI APB clock off (review-684
/// L5: nothing reads the DSI registers after this), the LDO words as they were before, the panel reset pin low, or
/// held asserted (high) after a failed init (L7). Returns the channel stop when scan-out was running (`video::stop`),
/// None before it; a channel that did not stop ends the unwind there (the panel held in reset).
pub fn unwind(hw: &mut impl Hw, at: Step, saved_ldo: (u32, u32)) -> Option<video::Stop> {
    let mut chen = None;
    if at >= Step::Video {
        let c = video::stop(hw);
        // A channel that did not stop may hold an AXI burst open: resetting the controller, or the bridge it writes,
        // or gating the DSI clocks under it risks a bus hang (#689 L1, review-684-dsi M1). The whole video path is
        // left as it is; only the panel is held in reset. The caller reports it.
        if !c.stopped() {
            hw.gpio_out(PANEL_RESET_PIN, true);
            return Some(c);
        }
        video::power_off(hw);
        chen = Some(c);
    }
    if at >= Step::PllLock {
        hw.write(MODE_CFG, 1);
        hw.write(PHY_RSTZ, 0);
        hw.write(PWR_UP, 0);
    }
    if at >= Step::Clk {
        modify(hw, PERI_CLK_CTRL03, DPICLK_EN | DPHY_CFG_CLK_EN | DPHY_PLL_REFCLK_EN, 0);
        modify(hw, HP_RST_EN0, 0, RST_EN_DSI_BRG);
        modify(hw, SOC_CLK_CTRL1, DSI_SYS_CLK_EN, 0);
    }
    if at >= Step::Ldo {
        hw.write(LDO_VO3_ANA, saved_ldo.1);
        hw.write(LDO_VO3, saved_ldo.0);
    }
    // A failed init may have left the panel half-programmed or awake with no link: hold it in reset (review-684 L7).
    // Before the init it is released, as `up` left it.
    hw.gpio_out(PANEL_RESET_PIN, at >= Step::Init);
    chen
}
