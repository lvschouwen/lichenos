//! The display, a core-0 kernel service (#684 First Light). No syscall and no capability reaches it: apps never see
//! the panel. Stage 1: power, clocks, D-PHY up to stop state and the panel reset (`hw::dsi::up`), one CHECK row per
//! fact so the bench can judge it without seeing the panel. A failure is unwound by the platform sequence and ends
//! here as `disp.state FAIL off (<step>)`; boot carries on console-only.
use crate::platform::{self, hw};
use crate::{kcheck, kprintln};
use hw::dsi::{Event, Hw};
use lichen_kcore::check::Verdict::{Fail, Info, Pass};

/// The board behind `hw::dsi::Hw`: MMIO, the GPIO pads and the kernel's timebase (mtime, measured against SYSTIMER).
struct Board;
impl Hw for Board {
    fn read(&mut self, addr: usize) -> u32 {
        // SAFETY: `hw::dsi` reads only the registers of its `regs` module (PMU, eFuse read data, HP_SYS_CLKRST, the
        // DSI host and bridge), all of them side-effect free on read, and the DSI ones only after their APB clock is on.
        unsafe { hw::mmio::read32(addr) }
    }
    fn write(&mut self, addr: usize, v: u32) {
        // SAFETY: core 0 in M-mode during boot; `hw::dsi` writes only the display path's own registers (the VO3 LDO,
        // the SPLL power trigger, the DSI clocks and bridge reset, the DSI host).
        unsafe { hw::mmio::write32(addr, v) }
    }
    fn now_us(&mut self) -> Option<u64> {
        Some(crate::timebase::now_us())
    }
    fn gpio_out(&mut self, pin: u32, level: bool) {
        hw::gpio::output(pin, level)
    }
    fn gpio_in(&mut self, pin: u32) -> bool {
        hw::gpio::level_in(pin)
    }
}

/// Bring the display path up as far as this stage goes. Never stops the kernel.
pub fn up() {
    let r = hw::dsi::up(&mut Board, &mut |e| {
        row(&e);
        platform::flush();
    });
    match r {
        Ok(up) => kcheck!("disp.state", Pass, "phy-up stage 1 in {} us", up.took_us),
        Err(f) => {
            kcheck!("disp.state", Fail, "off ({}) value={:#010x} waited={} us", f.step.name(), f.value, f.waited_us);
            kprintln!("kernel: display off ({}), console only", f.step.name());
        }
    }
    platform::flush();
}

fn row(e: &Event) {
    match *e {
        Event::Ldo(l) => kcheck!(
            "disp.ldo",
            Pass,
            "vo3 2500 mV blk={} k={:#04x} vos={:#04x} c={:#04x} dref={} mul={} ldo={:#010x}->{:#010x} ana={:#010x}->{:#010x}",
            l.efuse.blk_version,
            l.efuse.k,
            l.efuse.vos,
            l.efuse.c,
            l.dref,
            l.mul,
            l.before.0,
            l.after.0,
            l.before.1,
            l.after.1
        ),
        Event::Spll => kcheck!("disp.spll", Info, "imm_hp_ck_power <- 0x11000000, 0x00040000 (write-trigger; lock is the proof)"),
        Event::Clk(c) => kcheck!(
            "disp.clk",
            Pass,
            "ref1={:#010x} ref2={:#010x} peri02={:#010x} peri03={:#010x} (240m on, 20m on div 23, dphy src f20m, dpi f240m/5 on)",
            c.ref_clk_ctrl1,
            c.ref_clk_ctrl2,
            c.peri_clk_ctrl02,
            c.peri_clk_ctrl03
        ),
        Event::Id(i) => {
            let want = i.version == hw::dsi::regs::VERSION_RESET
                && i.brg_dma_req_cfg & hw::dsi::regs::BRG_BURST_LEN == hw::dsi::regs::BRG_BURST_LEN_RESET;
            let v = if want { Pass } else { Info };
            kcheck!("disp.dsi.id", v, "version={:#010x} brg_dma_req_cfg={:#010x}", i.version, i.brg_dma_req_cfg)
        }
        Event::Phy(p) => kcheck!(
            "disp.phy",
            Pass,
            "pll m={} n={} hsfreq={:#04x} 1000 Mbps x2 phy_rstz={:#x} lock {} us stop {} us status={:#010x}",
            p.pll.m,
            p.pll.n,
            p.pll.hsfreq,
            p.phy_rstz,
            p.lock_us,
            p.stop_us,
            p.status
        ),
        Event::Reset { released, took_us } => {
            let v = if released { Pass } else { Fail };
            kcheck!("disp.rst", v, "gpio17 pulse 5/10/120 ms, reads {} after, {} us", if released { 0 } else { 1 }, took_us)
        }
        Event::Unwound(s) => kcheck!("disp.unwind", Info, "{} and everything before it undone", s.name()),
    }
}
