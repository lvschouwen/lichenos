//! kmain's prod path on core 0: boot info, PMA, clock, PSRAM, the APM seal, core 1 up, the degraded-boot gate (#682),
//! the apps handed over unless the boot is degraded, then `serve` for good.
use super::{after_ms, stop, BUILD_ID};
use crate::kprintln;
use crate::platform::{self, hw};
use crate::smp::{self, Link, Msg};
use lichen_kcore::gate;

/// The production clock (#645 owner decision: CPU 360, PSRAM 120 on rev 1.0).
const CPU_MHZ: u32 = 360;
const CPU_TOL_PCT: u32 = 1;
/// How long core 0 waits for core 1's UP.
const UP_MS: u64 = 2000;

/// kmain's prod path: boot, start the apps, then serve them for good.
pub fn run(hart: usize, boot_info: *const u8, writes: crate::bootstate::Boot, handoff: gate::Handoff) -> ! {
    let mut l = start(hart, boot_info, writes, handoff);
    super::serve::serve(&mut l)
}

/// Everything before core 0 serves. A function of its own, so that its 1.3 KB of stack end with it: `serve` never
/// returns, and what lies above it on the 16 KB stack is lost to every deep path for as long as the badge runs.
#[inline(never)]
fn start(hart: usize, boot_info: *const u8, writes: crate::bootstate::Boot, handoff: gate::Handoff) -> Link {
    platform::init();
    hw::uart::spin(2_000_000); // under load-ram esptool is still reading the MEM_END reply
    kprintln!("");
    kprintln!("lichen-v3 {BUILD_ID} platform {} abi {} prod", platform::NAME, lichen_abi::ABI_VERSION);
    if hart != 0 || smp::hartid() != 0 {
        stop("kmain off core 0", 2);
    }
    // kmain validated the BootInfo (#615) and did the bootstate writes before this ran (#665).
    kprintln!("kernel: boot info a1={boot_info:p}; bootstate: {writes}");
    let pma0 = pma();
    // Core 0's PMP: discovery and granularity before any view is planned (the apps' views are planned here).
    crate::pmp::report();
    let cpu_mhz = clock();
    let psram = match crate::psram::up() {
        Ok(i) => {
            let ecc = if i.ecc { "on" } else { "off" };
            kprintln!(
                "kernel: PSRAM up at 120 MHz, mapped, {} MB, ECC {ecc}, {} MB usable",
                i.size_bytes >> 20,
                i.usable_bytes >> 20
            );
            // the gate weighs what the kernel can address (7/8 of the chip with ECC, #917)
            Some(i.usable_bytes as usize)
        }
        Err(why) => {
            kprintln!("kernel: PSRAM not up ({why})");
            None
        }
    };
    // #622: every UM allow bit of both cores cleared and no pad on CORE_GPIO before any U code runs. The U entries
    // halt until this held (csr::require_sealed), so it comes before core 1 starts.
    if !hw::apm::lockdown().ok() {
        stop("APM lockdown did not hold (#622)", 4);
    }
    kprintln!("kernel: APM sealed for U on both cores, no pad on CORE_GPIO");
    // #689: PSRAM bandwidth with no scan-out and core 1 not started, then (below) with scan-out.
    #[cfg(feature = "gfx-bench")]
    super::gfxbench::bw(Some("psram.bw_idle"));
    // The C6 out of reset (backlight, #818 pulse) before anything that can stop the boot, as when display::up did it
    // first (review-852 L2: the display now comes after core 1 and the install). Resident: needs no cold code.
    crate::c6::boot_release();
    // Core 1 owns the console from its start until UP: nothing of core 0's may still be queued then.
    platform::flush();
    let mut l = start_core1();
    #[cfg(feature = "kcold")]
    crate::kcold::boot(&mut l, psram.is_some());
    // #684: core 0 owns the display; a failure leaves the console only. After the KCOLD install (#852): the bring-up
    // and the first-light frame are cold code.
    super::display::up();
    #[cfg(feature = "gfx-bench")]
    super::gfxbench::bw_scan();
    // #701 A: the PSRAM hammer on core 1 under scan-out, before any app is loaded.
    #[cfg(feature = "gfx-bench")]
    super::gfxhammer::run(&mut l);
    // #682 K1: the degraded-boot gate, before any app is loaded. A degraded boot keeps core 1 in its mailbox loop
    // (no OP_PROCS: no apps, no tick), core 0 serves the console, and the watch expects core 0's heartbeat only.
    let boot = match crate::health::bench_safe() {
        true => gate::Handoff::Stage { safe: true, trial: false, reset_reason: 0 },
        false => handoff,
    };
    let degraded = gate::gate(&gate::Facts { boot, pma: [pma0, smp::core1_pma() == smp::PMA_OK], psram_bytes: psram });
    crate::health::set_degraded(degraded);
    let n = match degraded {
        None => {
            let n = super::procmgr::load_apps();
            let seq = l.next_seq();
            if !l.send(Msg { op: smp::OP_PROCS, seq, a: [0; 6] }, after_ms(100)) {
                stop("core 1 took no OP_PROCS", 5);
            }
            n
        }
        Some(d) => {
            kprintln!("apps: none ({})", d.reason());
            0
        }
    };
    super::status::init(cpu_mhz, psram, n);
    // The bench's --send waits for the console's own line after this one (#844): `kernel ready` comes before it serves.
    #[cfg(feature = "sys-dev")]
    kprintln!("sysdev: dev console follows");
    kprintln!("kernel ready: {n} apps on core 1, core 0 serves");
    ready_perf();
    crate::health::ready();
    platform::flush();
    l
}

/// Core 0's PMA: the kernel's entries (`kcore::pma::kernel_entries`: L2MEM, flash, PSRAM cacheable RWX, two fences,
/// the uncached PSRAM alias read-only, #662) over the ROM table, read back. A table that is not the ROM's is left
/// alone, as the check build does, and the boot is degraded (false: no apps, #682).
fn pma() -> bool {
    use lichen_kcore::pma as ka;
    let mut table = [ka::Entry::default(); ka::ENTRIES];
    for (i, e) in table.iter_mut().enumerate() {
        let (cfg, addr) = hw::pma::read(i);
        *e = ka::Entry { cfg, addr };
    }
    if !ka::programmable(&table) {
        kprintln!("kernel: PMA is not the ROM table, left untouched");
        return false;
    }
    for (i, e) in ka::kernel_entries() {
        hw::pma::write(i, e.cfg, e.addr);
    }
    hw::pma::fence();
    if !ka::kernel_entries().iter().all(|(i, e)| hw::pma::read(*i) == (e.cfg, e.addr)) {
        stop("PMA entries did not read back", 4);
    }
    true
}

/// The mtime rate, then the CPU to 360 MHz through `timebase::switch`. Fails closed: with the rate unknown or the CPU
/// not at its clock, PSRAM must not come up at 120 MHz and no tick can be trusted. Returns the measured CPU MHz.
fn clock() -> Option<u32> {
    let m = crate::timebase::boot();
    let Some(hz) = m.hz else { stop("mtime rate not measured", 4) };
    kprintln!("kernel: mtime {hz} Hz at boot ({} ticks over {} SYSTIMER ticks)", m.mtime_ticks, m.systimer_ticks);
    let sw = crate::timebase::switch(|| {
        let mut log = |a: core::fmt::Arguments| {
            kprintln!("{a}");
            platform::flush();
        };
        // SAFETY: core 0 with nothing else running (`switch` halts otherwise), a RAM-only image: nothing runs from
        // flash or PSRAM while the clock tree and the core supply change.
        unsafe { hw::clock::cpu_to_360(&mut log) }
    });
    let mhz = sw.out.ok().and_then(|(_, after)| after);
    if sw.m.hz.is_none() || !lichen_kcore::timebase::cpu_at(mhz, CPU_MHZ, CPU_TOL_PCT) {
        stop("CPU not at 360 MHz after the switch", 4);
    }
    kprintln!(
        "kernel: CPU {} MHz, mtime {} Hz (clock generation {} -> {}, switch {} us by SYSTIMER)",
        mhz.unwrap_or(0),
        crate::timebase::hz(),
        sw.old.gen_no,
        sw.new.gen_no,
        sw.sys_ticks / 16
    );
    super::status::note_epoch(&sw.old);
    mhz
}

/// #663: boot to kernel-ready, from the stage's jump (the BootInfo's mtime) to here. The jump to the first epoch is
/// counted at the boot clock's rate, the rest by the kernel clock (mtime changes rate at the 360 MHz switch). The
/// time before the jump (ROM, stage) is not in it: mtime's origin there is not known to be the reset.
fn ready_perf() {
    // Load-ram has no stage, so no number (and no note line: the image is small, #663).
    if let Some((jump, mtime0, hz)) = super::status::boot_stamp()
        && let Some(us) = lichen_kcore::perf::jump_to_ready_us(jump, mtime0, hz, crate::timebase::now_us())
    {
        kprintln!("PERF boot.kernel_ready ms={}", lichen_kcore::perf::Ms3(us));
    }
}

/// Start core 1 and wait for its UP (core 0 prints nothing meanwhile: core 1 owns the console until then).
fn start_core1() -> Link {
    kprintln!("kernel: core 1 at boot: {}", smp::FoundLine);
    platform::flush();
    let (mut l, started) = smp::start();
    let up = l.recv(after_ms(UP_MS));
    // After UP (or its deadline) the console is core 0's again.
    kprintln!("kernel: core 1 start: {}", smp::StartedLine(started));
    match up {
        Some(m) if m.op == smp::OP_UP && m.a[0] == 1 => l,
        _ => {
            kprintln!("kernel: core 1 now: {}", smp::NowLine);
            stop("no UP from core 1", 5)
        }
    }
}
