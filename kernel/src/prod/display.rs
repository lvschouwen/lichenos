//! The display, a core-0 kernel service (#684 First Light). No syscall and no capability reaches it: apps never see the
//! panel. Stage 1: power, clocks, D-PHY up to stop state and the panel reset; stage 2: the host's command mode, BTA
//! reads of the panel's id and power mode, and DCS writes with readbacks; stage 3: the ST7703 init (BONO table) in
//! command mode up to sleep out (display on waits for scan-out, review-684 M3), then its power mode read back; stage 4:
//! DPI scan-out of the reserved framebuffer in DW-GDMA reload mode, display on behind it, and a 1 s frame count
//! (`hw::dsi::up`); stage 5: the frame holds the orientation pattern with a colour-bar band (lichen-gfx), drawn and
//! written back before the DMA starts. One CHECK row per fact so the bench can judge it without seeing the panel. A
//! failure is unwound by the platform sequence and ends here as `disp.state FAIL off (<step>)`; boot carries on
//! console-only.
use crate::global::Global;
use crate::platform::{self, hw};
use crate::{kcheck, kprintln};
use hw::dma::{FbAddr, ScanoutBuf};
use hw::dsi::{video, watch, Event, Hw};
use lichen_kcore::check::Verdict::{Fail, Info, Pass};
use lichen_kcore::dispsvc::FlipError;

/// The board behind `hw::dsi::Hw`: MMIO, the GPIO pads and the kernel's timebase (mtime, measured against SYSTIMER).
pub(super) struct Board;
impl Hw for Board {
    fn read(&mut self, addr: usize) -> u32 {
        // SAFETY: `hw::dsi` reads only the registers of its `regs` module (PMU, eFuse read data, HP_SYS_CLKRST, the DSI
        // host and bridge), all of them side-effect free on read, and the DSI ones only after their APB clock is on.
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
    fn rearm_ring(&mut self) {
        // SAFETY: core 0 (the display's callers: `up`'s measure, the frame counter in the serve loop); never during a
        // `write_ring` (same caller, sequential). A timed-out write-back latches the shared cache-sync failure, after
        // which later syncs fail and say so; a ring left unarmed then stops scan-out, which the watch reports.
        let _ = unsafe { hw::dma::rearm_ring() };
    }
}

/// The scan-out source, claimed once at boot; the renderer (stage 5) draws into it. Core 0 only.
static FB: Global<Option<ScanoutBuf>> = Global::new(None);
/// The second framebuffer (#632), claimed with FB0. The compositor image scans it out in turn with FB0 (the list-mode
/// ring); prod and the other bench images hold it unused.
static FB1: Global<Option<ScanoutBuf>> = Global::new(None);

/// Frames completed since `up` (#632), counted from the BLOCK_TFR_DONE latch by `frames` alone, the latch's one
/// owner after bring-up; the watch reads its `done` from here (`watch::sample_with`). Core 0 only.
static FRAMES: Global<u32> = Global::new(0);
/// `FRAMES` at the watch's last sample.
static WATCH_FRAMES: Global<u32> = Global::new(0);

/// The running display's watch and its next sample time (review-684 L9); None when the display is off. Core 0 only:
/// `up` sets it at boot, `poll` from the serve loop.
static WATCH: Global<Option<(watch::Watch, u64)>> = Global::new(None);

/// The bring-up scan's rate (`Scan::fps_x100`), for the status screen (stage 6). Core 0 only.
static BOOT_FPS: Global<Option<u32>> = Global::new(None);

/// Set while `with_live` runs its closure: a nested call gets None instead of a second `&mut` (review-684-s6b L1).
static IN_LIVE: Global<bool> = Global::new(false);

/// Run `f` on the framebuffer while scan-out runs; None (and `f` not run) before `up`, after a teardown, and when
/// nested inside another `with_live` (never nest it: the inner call does nothing). The status screen's (stage 6)
/// only way in, so it never draws into a display that is off. The borrow ends with `f` (review-684-s6 L1). Core 0's
/// thread context only: the serve loop, and the gfx-bench hammer pass at boot after `up` (#701).
#[cfg_attr(not(feature = "gfx-bench"), allow(dead_code))] // the status screen draws through `with_front` since #790
pub(super) fn with_live<R>(f: impl FnOnce(&mut ScanoutBuf) -> R) -> Option<R> {
    // SAFETY: core 0's thread context only (the serve loop; the gfx-bench hammer at boot, after `up`), never from a
    // trap, so nothing runs between these accesses but `f` itself. `IN_LIVE` refuses a nested call, `up` (which
    // writes FB and WATCH) has run before either caller, and `poll` (which clears WATCH) is not reachable from `f`'s caller (status::poll): the `&mut` handed to `f`
    // is the only reference to FB's buffer while `f` runs.
    unsafe {
        if *IN_LIVE.get() {
            return None;
        }
        let fb = WATCH.get().as_ref().and(FB.get().as_mut())?;
        *IN_LIVE.get() = true;
        let r = f(fb);
        *IN_LIVE.get() = false;
        Some(r)
    }
}

/// Frames completed since `up` (#632): takes the BLOCK_TFR_DONE latch (`video::take_frame`) and counts it. A latch
/// is one frame or more: a caller that polls slower than a frame (16 ms) undercounts, never overcounts, so a proof
/// built on "the count moved" stays sound. Core 0's thread context only.
pub(super) fn frames() -> u32 {
    // SAFETY: core 0's thread context only (the serve loop and the boot-time benches after `up`), never from a trap.
    let n = unsafe { FRAMES.get() };
    // SAFETY: as `with_live`: the display is up (WATCH set), so the channel's registers are clocked.
    if unsafe { WATCH.get().is_some() } && video::take_frame(&mut Board) {
        *n = n.wrapping_add(1);
    }
    *n
}

/// Run `f` on both framebuffers while scan-out runs (#632 ring probe, which owns both at boot). The same rules as
/// `with_live`.
pub(super) fn with_both<R>(f: impl FnOnce(&mut ScanoutBuf, &mut ScanoutBuf) -> R) -> Option<R> {
    // SAFETY: as `with_live`; FB and FB1 are two statics, so the two `&mut` are distinct.
    unsafe {
        if *IN_LIVE.get() || WATCH.get().is_none() {
            return None;
        }
        let (a, b) = (FB.get().as_mut()?, FB1.get().as_mut()?);
        *IN_LIVE.get() = true;
        let r = f(a, b);
        *IN_LIVE.get() = false;
        Some(r)
    }
}

/// The watch's underrun count (sample periods with an underrun latched), None with the display off. The graphics
/// bench reads it instead of the latches, which the watch alone samples and clears.
#[cfg(any(feature = "gfx-bench", feature = "compositor-bench"))]
pub(super) fn underruns() -> Option<u32> {
    // SAFETY: core 0's thread context only; written by `up` and `poll` on the same core.
    unsafe { WATCH.get().as_ref().map(|(w, _)| w.underruns) }
}

pub(super) fn boot_fps_x100() -> Option<u32> {
    // SAFETY: core 0's thread context only; written once in `up`.
    unsafe { *BOOT_FPS.get() }
}

/// Bring the display path up as far as this stage goes. Never stops the kernel. The bring-up, the first-light frame and
/// its drawing are cold code (#852): boot calls this after the KCOLD install. Without it (a refused install) the
/// display stays off and the console carries on, as after any bring-up failure.
pub fn up() {
    if up_cold().is_err() {
        kcheck!("disp.state", Fail, "off (no cold code), DSI untouched");
        kprintln!("kernel: display off (no cold code), console only");
        platform::flush();
    }
}

crate::kcold_fn!(15, __kcold_entry_15, up_cold() -> () { cold::up() });

/// The bring-up (KCOLD in a kcold image: kernel/build.rs, a module named `cold`), reached only through `up_cold`.
mod cold {
    use super::*;

    /// A word in the region's slack after the frame (never scanned out): written, written back and read through the
    /// uncached alias, it shows the write-back reaches PSRAM.
    const FB_MARK: u32 = 0x4C49_4348;

    /// Claim both framebuffers (PSRAM must be up: with it down the window may be unmapped and a store would fault).
    fn claim() -> Option<[ScanoutBuf; 2]> {
        if !crate::psram::is_up() {
            kcheck!("disp.fb", Fail, "PSRAM is not up: no framebuffer");
            return None;
        }
        match crate::dma::scanout() {
            Some(Ok(fb)) => Some(fb),
            Some(Err(e)) => {
                kcheck!("disp.fb", Fail, "the map refused the framebuffer: {e:?}");
                None
            }
            None => {
                kcheck!("disp.fb", Fail, "framebuffer already claimed or not on core 0");
                None
            }
        }
    }

    /// Clear the region, draw the orientation pattern with the colour-bar band across it (`render_first_light`), mark the
    /// slack and write it all back before any DMA reads it (display-spec 6a, step 6). Err: why the frame could not be
    /// drawn.
    fn paint(fb: &mut ScanoutBuf) -> Result<(), &'static str> {
        {
            // SAFETY: the ScanoutBuf is the kernel's reserved PSRAM region (#684 DISPLAY_FB), PSRAM is up (`claim`), and
            // no DMA reads it yet; the whole region is written back below.
            let w = unsafe { fb.region_words() };
            w.fill(0);
            if let Some(last) = w.last_mut() {
                *last = FB_MARK;
            }
        }
        // SAFETY: as above; the word view is gone. Written back below, before the DMA starts.
        let (px, _) = unsafe { fb.draw_parts() };
        lichen_gfx::render_first_light(px).ok_or("lichen-gfx refused the frame (Frame::new None)")?;
        crate::dma::fb_writeback(fb, 0, fb.region_len()).map_err(|_| "write-back failed")
    }

    /// The pixels the read-back checks (lichen-gfx's, host-tested against its renderer).
    const PROBES: [(usize, usize, u32); 6] = lichen_gfx::FIRST_LIGHT_PROBES;

    /// The chip read-back: the slack marker and `PROBES`; true when all match. `chip_word` (no write-back first, so a
    /// missing `fb_writeback` still fails here, review-917b M3; ECC-safe, #917).
    fn verify(fb: &ScanoutBuf) -> (bool, u32, [u32; PROBES.len()]) {
        // SAFETY: PSRAM is up (`claim`); words inside the region (checked by the callee), which `paint` wrote back whole.
        let rd = |off: usize| unsafe { fb.chip_word(off as u32) }.unwrap_or(0);
        let mark = rd(fb.region_len() as usize - 4);
        let mut got = [0u32; PROBES.len()];
        let mut ok = mark == FB_MARK;
        for (i, (x, y, word)) in PROBES.iter().enumerate() {
            got[i] = rd((y * lichen_gfx::WIDTH as usize + x) * 2);
            ok &= got[i] == *word;
        }
        (ok, mark, got)
    }

    /// Claim, draw and check the framebuffer; the scan-out source if all of it held.
    fn framebuffer() -> Option<video::Source> {
        let [mut fb, fb1] = claim()?;
        if let Err(why) = paint(&mut fb) {
            kcheck!("disp.fb", Fail, "{why}");
            return None;
        }
        let (ok, mark, got) = verify(&fb);
        kcheck!(
            "disp.fb",
            if ok { Pass } else { Fail },
            "addr={:#010x} phys={:#x} frame={} region={} orientation + bars, uncached mark={:#010x} probes={:08x?} (want f800f800 ffe0ffe0 ffffffff f800f800 00000000 0000ffff)",
            fb.addr(),
            fb.phys(),
            fb.len(),
            fb.region_len(),
            mark,
            got
        );
        if !ok {
            return None;
        }
        let src = ring(&mut fb)?;
        // SAFETY: core 0 at boot, the only access to FB and FB1 so far.
        unsafe {
            *FB.get() = Some(fb);
            *FB1.get() = Some(fb1);
        }
        Some(src)
    }

    /// The double-buffer ring (#632): every item on FB0; scan-out starts in list mode from it. The ring is in internal
    /// SRAM (#917: the engine cannot fetch list items from PSRAM under the ECC). The compositor flips by rewriting it
    /// (`ScanoutBuf::write_ring`).
    fn ring(fb: &mut ScanoutBuf) -> Option<video::Source> {
        let a = fb.addr();
        // SAFETY: core 0 at boot, no DMA reads the ring yet.
        if !unsafe { fb.write_ring(a) } {
            kcheck!("disp.fb", Fail, "the scan-out ring was not written back");
            return None;
        }
        Some(video::Source::ring(fb))
    }

    /// Bring the display path up as far as this stage goes. Never stops the kernel.
    pub(super) fn up() {
        let Some(src) = framebuffer() else {
            kcheck!("disp.state", Fail, "off (fb), DSI untouched");
            kprintln!("kernel: display off (fb), console only");
            platform::flush();
            return;
        };
        let r = hw::dsi::up(&mut Board, src, &mut |e| {
            row(&e);
            platform::flush();
        });
        match r {
            Ok(up) => {
                // Running either way (the display stays up for the owner's eyes); FAIL when the tier-2 reading is not
                // healthy, so the bench sees it in the verdict too.
                // SAFETY: core 0 at boot, before the serve loop polls it.
                unsafe { *WATCH.get() = Some((watch::Watch::new(up.saved_ldo), crate::timebase::now_us())) };
                // SAFETY: as WATCH.
                // No frame counted (BLOCK_TFR_DONE or a progress drop): no rate to show.
                unsafe { *BOOT_FPS.get() = (up.scan.counted() > 0).then_some(up.scan.fps_x100() as u32) };
                let v = if up.scan.healthy() { Pass } else { Fail };
                let how = if up.scan.healthy() { "healthy" } else { "scan unhealthy, see disp.scan" };
                kcheck!(
                    "disp.state",
                    v,
                    "scan-out running, display on, orientation + bars ({how}), stage 5, bring-up {} us",
                    up.took_us
                );
                #[cfg(feature = "display-bench")]
                stop_bench(up.saved_ldo);
            }
            Err(f) => {
                kcheck!(
                    "disp.state",
                    Fail,
                    "off ({}) value={:#010x} waited={} us",
                    f.step.name(),
                    f.value,
                    f.waited_us
                );
                kprintln!("kernel: display off ({}), console only", f.step.name());
            }
        }
        platform::flush();
    }

    /// Row ids for the panel commands stage 2 sends.
    fn cmd_id(cmd: u8, write: bool) -> &'static str {
        match (cmd, write) {
            (0x04, false) => "disp.id.rddid",
            (0xDA, false) => "disp.id.rdid1",
            (0xDB, false) => "disp.id.rdid2",
            (0xDC, false) => "disp.id.rdid3",
            (0x0A, false) => "disp.pm",
            (0x0C, false) => "disp.rb.colmod",
            (0x0B, false) => "disp.rb.madctl",
            (0x3A, true) => "disp.wr.colmod",
            (0x36, true) => "disp.wr.madctl",
            (0x2A, true) => "disp.wr.caset",
            (_, false) => "disp.rd",
            (_, true) => "disp.wr",
        }
    }

    /// A read is evidence, never a failure (display-spec 4): INFO, except a readback that shows its write took.
    fn read_row(cmd: u8, r: &Result<hw::dsi::dcs::Read, hw::dsi::dcs::ReadFail>) {
        let id = cmd_id(cmd, false);
        match r {
            Ok(r) => {
                // RDDCOLMOD: bits 6:4 the DPI format, 101 = 16 bpp; the ST7703 answers 0x50 to COLMOD 0x55 (bench
                // 2026-12-03: it keeps no DBI format over DSI video), so only the DPI field is judged.
                let first = r.bytes[..r.n].first().copied();
                let ok = match cmd {
                    0x0C => first.is_some_and(hw::dsi::dcs::colmod_is_rgb565),
                    0x0B => first == Some(0x00),
                    _ => false,
                };
                let v = if ok { Pass } else { Info };
                kcheck!(
                    id,
                    v,
                    "{:#04x} -> {:02x?} in {} us st0={:#x} st1={:#x} stale={} extra={}",
                    cmd,
                    &r.bytes[..r.n],
                    r.us,
                    r.errs.st0,
                    r.errs.st1,
                    r.stale,
                    r.extra
                )
            }
            Err(f) => kcheck!(
                id,
                Info,
                "{:#04x} no answer ({}) in {} us status={:#x} st0={:#x} st1={:#x} stale={}",
                cmd,
                if f.fifo {
                    "fifo full"
                } else if f.lp_rx_timeout {
                    "lp rx timeout"
                } else {
                    "timebox"
                },
                f.us,
                f.status,
                f.errs.st0,
                f.errs.st1,
                f.stale
            ),
        }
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
            Event::Spll => kcheck!(
                "disp.spll",
                Info,
                "imm_hp_ck_power <- 0x11000000, 0x00040000 (write-trigger; lock is the proof)"
            ),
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
                let known = hw::dsi::regs::VERSIONS_KNOWN.contains(&i.version)
                    && i.brg_dma_req_cfg & hw::dsi::regs::BRG_BURST_LEN == hw::dsi::regs::BRG_BURST_LEN_RESET;
                let v = if known { Pass } else { Info };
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
                kcheck!(
                    "disp.rst",
                    v,
                    "gpio17 pulse 5/10/120 ms, reads {} after, {} us",
                    if released { 0 } else { 1 },
                    took_us
                )
            }
            Event::Host(w) => kcheck!(
                "disp.host",
                Pass,
                "mode={:#x} lpclk={:#x} tmr={:#010x} tmr_lpclk={:#010x} pckhdl={:#x} clkmgr={:#06x} to_cnt={:#x} rd_time={} if={:#06x} cmd_mode={:#010x}",
                w[0],
                w[1],
                w[2],
                w[3],
                w[4],
                w[5],
                w[6],
                w[7],
                w[8],
                w[9]
            ),
            Event::Read(cmd, ref r) => read_row(cmd, r),
            Event::Write(cmd, n, s) => {
                let v = if s.errs.st0 == 0 && s.errs.st1 == 0 { Pass } else { Info };
                kcheck!(
                    cmd_id(cmd, true),
                    v,
                    "{:#04x} {} params in {} us st0={:#x} st1={:#x}",
                    cmd,
                    n,
                    s.us,
                    s.errs.st0,
                    s.errs.st1
                )
            }
            Event::Init(r) => {
                let v = if r.errs.st0 == 0 && r.errs.st1 == 0 { Pass } else { Info };
                kcheck!(
                    "disp.init",
                    v,
                    "madctl 00, colmod 55, bono table to sleep out (display on waits for video): {} cmds in {} us (slowest {} us) st0={:#x} st1={:#x}",
                    r.cmds,
                    r.us,
                    r.max_us,
                    r.errs.st0,
                    r.errs.st1
                )
            }
            Event::PowerMode(ref r) => match r {
                Ok(r) => {
                    let pm = r.bytes[..r.n].first().copied();
                    let v = if pm == Some(hw::dsi::panel::PM_AFTER_INIT) { Pass } else { Info };
                    kcheck!(
                        "disp.pm.init",
                        v,
                        "rddpm {:02x?} (want 98) in {} us stale={}",
                        &r.bytes[..r.n],
                        r.us,
                        r.stale
                    )
                }
                Err(f) => {
                    kcheck!("disp.pm.init", Info, "rddpm no answer in {} us lp_rx_timeout={}", f.us, f.lp_rx_timeout)
                }
            },
            Event::Video(v) => kcheck!(
                "disp.dma",
                if v.sar_ok { Pass } else { Fail },
                "{} sar={:#010x} dar={:#010x} block_ts={} ctl={:#010x}/{:#010x} cfg={:#x}/{:#010x} chen={:#x} mode={} dpi_misc={:#x}",
                // List mode (#632) loads SAR, DAR, BLOCK_TS and CTL from the ring at the enable: zero here is expected.
                if v.cfg.0 & 0xF == video::CFG0_LIST { "list (registers from the ring)" } else { "reload" },
                v.sar,
                v.dar,
                v.block_ts,
                v.ctl.0,
                v.ctl.1,
                v.cfg.0,
                v.cfg.1,
                v.chen,
                v.mode_cfg,
                v.dpi_misc
            ),
            Event::DisplayOn(r) => {
                let v = if r.errs.st0 == 0 && r.errs.st1 == 0 { Pass } else { Info };
                kcheck!("disp.on", v, "0x29 in video mode in {} us st0={:#x} st1={:#x}", r.us, r.errs.st0, r.errs.st1)
            }
            Event::Scan(s) => {
                let fps = s.fps_x100();
                kcheck!(
                    "disp.scan",
                    if s.healthy() { Pass } else { Fail },
                    "fps={}.{:02} blocks={} wraps={} in {} us changes={} last={} fifo_changes={} max_gap={} us underrun={} (start {}) dsi_st1={:#x} (start {:#x}) dma_st={:#x} common={:#x} fifo={}",
                    fps / 100,
                    fps % 100,
                    s.blocks,
                    s.frames,
                    s.window_us,
                    s.changes,
                    s.last,
                    s.fifo_changes,
                    s.max_gap_us,
                    s.underrun as u8,
                    s.start_underrun as u8,
                    s.dsi_st1,
                    s.start_dsi_st1,
                    s.dma_st,
                    s.dma_common,
                    s.fifo_depth
                );
                if !s.healthy() {
                    ring_report();
                }
            }
            Event::Unwound(s, stop) => match stop {
                Some(st) if !st.stopped() => kcheck!("disp.unwind", Fail, "{}: {}", s.name(), StopText(&st)),
                Some(st) => {
                    kcheck!("disp.unwind", Info, "{} and everything before it undone, {}", s.name(), StopText(&st))
                }
                None => kcheck!("disp.unwind", Info, "{} and everything before it undone", s.name()),
            },
        }
    }
}

/// From core 0's serve loop (and the gfx-bench hammer pass at boot, #701): every `watch::PERIOD_US`, sample the
/// scan-out. A dead one is torn down (display off,
/// then the full unwind with the panel held in reset) and the display stays off; an underrun is reported once.
pub fn poll() {
    // The frame count first: `frames` reads WATCH itself, so it runs before the `&mut` below exists.
    let n = frames();
    // SAFETY: core 0 only (the serve loop, or the gfx-bench hammer after `up`), never from a trap; `up` set it before
    // either.
    let w = unsafe { WATCH.get() };
    let Some((watch, next)) = w else { return };
    let now = crate::timebase::now_us();
    if now < *next {
        return;
    }
    *next = now + watch::PERIOD_US;
    // SAFETY: core 0's thread context, as above.
    let seen = unsafe { core::mem::replace(WATCH_FRAMES.get(), n) };
    let s = watch::sample_with(&mut Board, n != seen);
    match watch.judge(s, || watch::still(&mut Board, &s)) {
        watch::Verdict::Ok | watch::Verdict::Underrun { first: false } => {
            // One proof of life for the bench (#632: the watch printed nothing while healthy): after 10 s.
            if watch.samples == HEALTH_ROW_AT {
                kcheck!(
                    "disp.health",
                    if watch.underruns == 0 { Pass } else { Info },
                    "watch running: {} samples, {} underrun periods, {} suspects, {} frames counted",
                    watch.samples,
                    watch.underruns,
                    watch.suspects,
                    n
                );
            }
        }
        watch::Verdict::Resume => {
            watch::resume(&mut Board);
            // the first one this boot, then every 16th: a ring that keeps running out says so without flooding the log
            if watch.resumed % 16 == 1 {
                kcheck!(
                    "disp.health",
                    Info,
                    "list item invalid at sample {} (the ring ran out: a core-0 stall over ~0.5 s): re-armed and resumed, {} so far",
                    watch.samples,
                    watch.resumed
                );
            }
        }
        watch::Verdict::Underrun { first: true } => {
            kcheck!("disp.health", Info, "underrun latched at sample {} (later ones counted only)", watch.samples)
        }
        watch::Verdict::Dead(why) => {
            let t = watch::teardown(&mut Board, watch.saved_ldo);
            kcheck!(
                "disp.health",
                Fail,
                "scan-out dead ({why:?}) at sample {}: chen={:#x} dma_st={:#x} status={} fifo={}; display off sent={} {}",
                watch.samples,
                s.chen,
                s.dma_st,
                s.status,
                s.depth,
                t.off_sent,
                StopText(&t.stop)
            );
            kprintln!("kernel: display off (scan-out died), console only");
            *w = None;
        }
    }
}

/// #917: after a failed scan, the channel's list pointer and each ring item's valid word, cached and as the engine sees
/// it (L2MEM's uncached alias), and its SAR: whether the engine cleared the valid bits it consumed, the write-back never
/// reached memory, or the fetch went wrong.
fn ring_report() {
    let llp = Board.read(video::CH0_LLP0);
    kcheck!(
        "disp.ring",
        Info,
        "llp={llp:#010x} base={:#010x}{} (item: cached w9/uncached w9/uncached sar)",
        hw::dma::ring_base(),
        RingItems
    );
}

/// The ring's items for `ring_report`.
struct RingItems;
impl core::fmt::Display for RingItems {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        for k in 0..hw::dma::RING {
            // SAFETY: k < RING; reads only.
            let (c9, u9, u0) = unsafe { hw::dma::ring_item_words(k) };
            write!(f, " {k}:{c9:08x}/{u9:08x}/{u0:08x}")?;
        }
        Ok(())
    }
}

/// The watch sample after which a healthy display prints its one `disp.health` row (20 x 500 ms = 10 s).
const HEALTH_ROW_AT: u32 = 20;

/// A channel stop for a row: how it stopped, `chen0` after it, and what each escalation step took.
struct StopText<'a>(&'a video::Stop);
impl core::fmt::Display for StopText<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let s = self.0;
        write!(f, "stop via {:?} chen={:#x} disable {} us", s.via, s.chen, s.disable_us)?;
        if let Some(t) = s.suspend_us {
            let ack = if s.suspend_acked { "acked" } else { "not acked, second disable" };
            write!(f, ", suspend {t} us ({ack})")?;
        }
        if let Some(t) = s.abort_us {
            write!(f, ", abort {t} us")?;
        }
        if !s.stopped() {
            f.write_str(
                ": did not stop, video path left as it was (DW-GDMA, bridge, DSI clocks), panel held in reset",
            )?;
        }
        Ok(())
    }
}

/// The stop bench (feature `display-bench`, never prod): once scan-out is up and counted, tear it down through the
/// real path (`watch::teardown`: display off, the escalating channel stop, the unwind) and report each step's time
/// (review-684-dsi M3). The display is off afterwards; the rest of the boot carries on.
#[cfg(feature = "display-bench")]
#[inline(never)] // its symbol is check.sh's marker that the bench stays out of prod
fn stop_bench(saved_ldo: (u32, u32)) {
    // SAFETY: core 0 at boot, before the serve loop polls it: the watch must not see the torn-down engine.
    unsafe { *WATCH.get() = None };
    let t0 = crate::timebase::now_us();
    let t = watch::teardown(&mut Board, saved_ldo);
    let v = if t.stop.stopped() { Pass } else { Fail };
    let took = crate::timebase::now_us() - t0;
    kcheck!(
        "disp.stop",
        v,
        "display stop bench: display off sent={}, {}, teardown {} us",
        t.off_sent,
        StopText(&t.stop),
        took
    );
}

/// Rewrite the scan-out ring so every item points at `addr` (a framebuffer's address) and write it back from the cache.
/// True when the write-back succeeded: the engine then reads `addr` on every frame from the next one.
fn ring_to(fb0: &mut ScanoutBuf, addr: FbAddr) -> bool {
    // SAFETY: core 0 (the display service).
    unsafe { fb0.write_ring(addr) }
}

/// Queue the flip to buffer `b` (#790): write back `span` (offset, bytes, whole cache lines inside the frame) of it, then
/// point the scan-out ring at it. The engine takes the new source at its next item fetch; `scanning` says when. Core 0's
/// serve loop only (the display service). Errno: ENODEV with the display not up, EIO when a write-back failed.
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))] // the bench images have their own display owner
pub(super) fn flip(b: usize, span: (usize, usize)) -> Result<(), FlipError> {
    use lichen_abi::err::{EIO, ENODEV};
    with_both(|fb0, fb1| {
        let (target, old) = ([fb0.addr(), fb1.addr()][b & 1], [fb0.addr(), fb1.addr()][(b & 1) ^ 1]);
        let fb = if b & 1 == 0 { &*fb0 } else { &*fb1 };
        // nothing has changed yet: a failure here is a plain refusal
        crate::dma::fb_writeback(fb, span.0 as u32, span.1 as u32).map_err(|_| FlipError::Refused(EIO))?;
        if ring_to(fb0, target) {
            return Ok(());
        }
        // the new items may still reach PSRAM by eviction: put the ring back on the buffer on the glass and write that
        // back too; if even that fails the engine may take either, so the flip counts as pending (rev-790 L1)
        if ring_to(fb0, old) {
            Err(FlipError::Refused(EIO))
        } else {
            Err(FlipError::Unsure(EIO))
        }
    })
    .unwrap_or(Err(FlipError::Refused(ENODEV)))
}

/// Point the ring wholly at buffer `b` and write it back (#795, rev-790 L8): after an uncertain flip the ring in PSRAM may mix
/// old and new items. False when the write-back failed or the display is down.
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))] // the bench images have their own display owner
pub(super) fn restore(b: usize) -> bool {
    with_both(|fb0, fb1| {
        let target = [fb0.addr(), fb1.addr()][b & 1];
        ring_to(fb0, target)
    })
    .unwrap_or(false)
}

/// Run `f` on framebuffer `b` while scan-out runs: the status screen draws into the buffer on the glass (#790), which is
/// FB0 until gfx has flipped. The same rules as `with_live`.
pub(super) fn with_front<R>(b: usize, f: impl FnOnce(&mut ScanoutBuf) -> R) -> Option<R> {
    with_both(|fb0, fb1| f(if b & 1 == 0 { fb0 } else { fb1 }))
}

/// Is the engine reading buffer `b` now (its live source address inside `b`'s frame)? False with the display down.
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))] // the bench images have their own display owner
pub(super) fn scanning(b: usize) -> bool {
    with_both(|fb0, fb1| video::Source::from([&*fb0, &*fb1][b & 1]).offset_of(video::sar(&mut Board)).is_some())
        .unwrap_or(false)
}

/// Draw the diagnostics frame (the status screen) whole into buffer `b` and flip to it (gfx failed for good).
#[cfg_attr(any(feature = "compositor-bench", feature = "gfx-bench"), allow(dead_code))] // the bench images have their own display owner
pub(super) fn show_diag(b: usize) -> Result<(), FlipError> {
    let drawn = with_front(b, super::status::draw_whole);
    if drawn != Some(true) {
        return Err(FlipError::Refused(lichen_abi::err::EIO));
    }
    flip(b, (0, lichen_kcore::palloc::FB_BYTES))
}
