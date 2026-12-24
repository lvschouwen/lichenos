//! Lichen v3 boot stage for the ESP32-P4 (#615). Loaded by the ROM from flash 0x2000 (or with load-ram), it prints,
//! handles the ROM's watchdogs, reads the partition table and bootstate, and chooses a kernel slot by the boot contract
//! (boot_core::select): each candidate is SHA-256-verified while it is staged, a failing slot falls back to the next,
//! and the first good one is handed to the trampoline, which copies it over the window (this stage included) and jumps
//! to its header entry with a0 = hart id, a1 = BootInfo v2. It never writes flash, never touches the eFuse controller
//! and does no MMU, clock-tree, PSRAM or C6-pin work. Its first act (boot.S, before the bss clear) holds HP core 1 in
//! reset and clears its ROM boot word (#695): no reset class may leave core 1 running the old kernel over the new one.
#![no_std]
#![no_main]

mod hw;

use boot_core::console::Console;
use boot_core::mem::Range;
use boot_core::select;
use hw::{Uart, MEMORY_MAP};

/// The diagnostic prints beyond the production lines (#784): the `verbose` feature, compiled out otherwise.
const VERBOSE: bool = cfg!(feature = "verbose");

core::arch::global_asm!(include_str!("boot.S"));

/// The public release keys (#886), for the kernel, which reads them from flash: nothing in the stage uses them. link.ld
/// puts the record first in the image, at `boot_core::fwkeys::FLASH_OFFSET`.
#[used]
#[unsafe(link_section = ".fwkeys")]
static FW_KEYS: [u8; boot_core::fwkeys::RECORD_LEN] = *include_bytes!(concat!(env!("OUT_DIR"), "/fwkeys.bin"));

/// Entry contract: a0 = hart id, a1 = junk under load-ram (the ROM leaves 0x14) and not used by this stage. The kernel
/// gets the same a0 and the BootInfo in a1. a2/a3 = RST_EN0 and core 1's boot word as `stage_core1_hold` found them.
#[unsafe(no_mangle)]
extern "C" fn stage_main(hart: u32, a1: u32, c1_rst_en0: u32, c1_boot: u32) -> ! {
    if VERBOSE {
        hw::stack_paint(); // first, so the high water covers everything the stage runs
    }
    // The ROM's watchdogs before the first print (review M2): a flash boot arms them, and printing takes time.
    let before = if VERBOSE { hw::wdt_state() } else { [0; 4] };
    hw::wdt_init();
    let after = if VERBOSE { hw::wdt_state() } else { [0; 4] };
    let mut con = Uart;
    let _ = (a1, c1_rst_en0, c1_boot); // printed only by the verbose build
    con.line("");
    con.line("LBOOT stage up");
    if VERBOSE {
        con.puts("a0 ");
        con.hex32(hart);
        con.puts(" a1 ");
        con.hex32(a1);
        con.put(b'\n');
        // What the reset left of core 1 (#695): bit 8 clear means it was out of reset and is now held.
        con.puts("core1 rst_en0 ");
        con.hex32(c1_rst_en0);
        con.puts(" boot ");
        con.hex32(c1_boot);
        con.line(if boot_core::esp32p4::core1_hold(c1_rst_en0).is_some() { " reset+held" } else { " held" });
        for (tag, w) in [("wdt before: ", before), ("wdt after:  ", after)] {
            con.puts(tag);
            con.puts("timg0 ");
            con.hex32(w[0]);
            con.puts(" timg1 ");
            con.hex32(w[1]);
            con.puts(" rwdt ");
            con.hex32(w[2]);
            con.puts(" swd ");
            con.hex32(w[3]);
            con.put(b'\n');
        }
    }
    let rc = hw::flash_set_size();
    if VERBOSE {
        con.line("step: flash size");
        con.puts("config_param rc ");
        con.hex32(rc as u32);
        con.put(b'\n');
    } else if rc != 0 {
        con.puts("config_param FAIL rc ");
        con.hex32(rc as u32);
        con.put(b'\n');
    }
    let mut flash = hw::RomFlash;
    let cfg = boot_core::boot::BootConfig {
        chip_id: boot_core::image::CHIP_ID_ESP32P4,
        table_offset: boot_core::layout::TABLE_OFFSET,
        // LP_STORE13 as the last boot left it: the trial backstop (review-615 H1; check.sh pins this line).
        backstop: hw::backstop_read(),
        // The kernel's crash record: its count drives the crash-loop policy (#681).
        crash: hw::crash_read(),
        reset_reason: hw::reset_reasons()[0],
        // Three agreeing RDID reads or none (review-681 M1): a misread must not refuse the table.
        jedec: boot_core::boot::jedec_agreed(&mut hw::jedec_id),
    };
    if VERBOSE {
        con.puts("backstop reg ");
        con.hex32(cfg.backstop);
        con.put(b'\n');
    }
    if cfg.backstop == select::BACKSTOP_WDTTEST_MARKER {
        con.line("backstop: wdttest marker found, LP_STORE13 survived the reset");
    }
    if cfg!(feature = "wdttest") {
        wdt_test(&mut con);
    }
    if cfg!(feature = "dltest") {
        dl_test(&mut con);
    }
    let reason = boot(&mut flash, &mut con, cfg, hart);
    con.puts("END boot: no bootable slot: ");
    con.line(reason);
    no_boot(&mut con)
}

/// No bootable slot. The RWDT must not turn this into a reset loop: switch it off first (its config survives the
/// reset, and the ROM's download mode never feeds it, #669), then either go to ROM download mode (feature
/// `download-on-fail`, a default: pack.sh --dltest proved the register on the bench) or park.
fn no_boot(con: &mut Uart) -> ! {
    let off = hw::rwdt_off();
    if cfg!(feature = "download-on-fail") {
        con.line("LBOOT: RWDT off, forcing ROM download mode");
        Uart::drain();
        hw::download_reset(off);
    }
    con.line("LBOOT: parked, RWDT off (recover with the CH340 auto-reset into download mode)");
    Uart::drain();
    park()
}

/// Bench aid (pack.sh --dltest, #669): the RWDT armed as on every boot (re-armed here, so the test does not lean on
/// `wdt_init`), switched off, then the download-mode reset. A pass is a ROM that stays in download mode well past
/// `RWDT_STAGE_MS` (the host still connects after 10 s), and a later plain reset that boots normally.
fn dl_test(con: &mut Uart) -> ! {
    hw::rwdt_arm(hw::RWDT_STAGE_MS);
    con.puts("dltest: rwdt config armed ");
    con.hex32(hw::rwdt_config());
    let off = hw::rwdt_off();
    con.puts(" off ");
    con.hex32(hw::rwdt_config());
    con.put(b'\n');
    con.line("dltest: forcing download boot now; the ROM must stay in download mode for more than 10 s");
    Uart::drain();
    hw::download_reset(off)
}

/// Bench aid (pack.sh --wdttest): feed the RWDT for about 8 s, then stop and count until it resets the chip. A pass
/// is a reset roughly `RWDT_STAGE_MS` after the stop line, followed by the ROM banner and a flashed stage that prints
/// the marker line (`BACKSTOP_WDTTEST_MARKER`: LP_STORE13 survives the RWDT's RESET_SYSTEM, review-615b B1).
fn wdt_test(con: &mut Uart) {
    let t0 = hw::mtime();
    let mut last = 0;
    hw::backstop_write(select::BACKSTOP_WDTTEST_MARKER);
    con.puts("wdttest: marker ");
    con.hex32(hw::backstop_read());
    con.line(" in LP_STORE13; feeding the RWDT for 8 s");
    loop {
        let secs = ((hw::mtime() - t0) / 40_000_000) as u32; // mtime runs at 40 MHz on the ROM's clock (#608)
        if secs != last {
            last = secs;
            con.puts("wdttest t=");
            con.dec(secs);
            con.line(if secs < 8 { " fed" } else { " not fed" });
            if secs == 8 {
                con.puts("wdttest: stopped feeding, backstop reg ");
                con.hex32(hw::backstop_read());
                con.put(b'\n');
            }
        }
        if secs < 8 {
            hw::rwdt_feed();
        }
    }
}

/// Select, stage and jump. Returns only the reason nothing was jumped to.
fn boot(flash: &mut hw::RomFlash, con: &mut Uart, cfg: boot_core::boot::BootConfig, hart: u32) -> &'static str {
    use boot_core::esp32p4::{l2_carve_start, L2MEM_END};
    use boot_core::handoff::Layout;
    if VERBOSE {
        con.line("LBOOT boot v2: bootstate, verify, stage, jump");
        con.line("step: layout");
    }
    let reg = hw::l2_cachesize_reg();
    if VERBOSE {
        con.puts("l2 cache size reg ");
        con.hex32(reg);
    }
    let Some(carve) = l2_carve_start(reg) else {
        if VERBOSE {
            con.put(b'\n');
        }
        return "unknown L2 cache size, staging not safe";
    };
    if VERBOSE {
        con.puts(" carve ");
        con.hex32(carve);
        con.put(b'\n');
    }
    let reserved = [hw::ROM_RESERVED, Range::new(carve, L2MEM_END)];
    let layout = Layout {
        window: hw::WINDOW,
        staging: hw::STAGING,
        handoff: hw::HANDOFF,
        stage: hw::stage_range(),
        reserved: &reserved,
        legacy: Some(hw::LEGACY_HANDOFF),
    };
    if VERBOSE {
        for (name, r) in [
            ("window", layout.window),
            ("staging", layout.staging),
            ("handoff", layout.handoff),
            ("legacy", hw::LEGACY_HANDOFF),
            ("stage", layout.stage),
        ] {
            con.puts(name);
            con.put(b' ');
            con.hex32(r.start);
            con.puts("..");
            con.hex32(r.end);
            con.put(b'\n');
        }
        con.puts("trampoline ");
        con.dec(hw::tramp_len());
        con.line(" bytes");
    }
    if let Err(e) = layout.validate(hw::tramp_len()) {
        con.puts("layout FAIL ");
        con.line(layout_err(e));
        return "layout refused";
    }
    if VERBOSE {
        con.line("layout ok");
    }
    // SAFETY: validate passed, so STAGING is RAM nothing else uses; this is the only reference to it.
    let staging = unsafe { hw::staging() };
    let mut chosen = match boot_core::boot::select(flash, con, &MEMORY_MAP, &layout, cfg, staging, &mut hw::rwdt_feed) {
        Ok(c) => c,
        Err(e) => return boot_core::boot::reason(e),
    };
    if VERBOSE {
        con.puts("jump: entry ");
        con.hex32(chosen.plan.entry);
        con.puts(" a0 ");
        con.hex32(hart);
        con.puts(" a1 ");
        con.hex32(chosen.plan.boot_info);
        con.puts(" page ");
        con.hex32(chosen.plan.handoff);
        con.puts(" copy ");
        con.hex32(chosen.plan.src);
        con.puts(" -> ");
        con.hex32(chosen.plan.dst);
        con.puts(" len ");
        con.hex32(chosen.plan.len);
        con.put(b'\n');
    }
    let i = &mut chosen.info;
    i.stage_build = hw::STAGE_BUILD;
    i.reset_reason = hw::reset_reasons();
    i.l2_cache_reg = reg;
    if VERBOSE {
        con.puts("bootinfo: slot ");
        con.dec(i.slot as u32);
        con.puts(" flags ");
        con.hex_bytes(&[i.flags]);
        con.puts(" attempts ");
        con.dec(i.attempts as u32);
        con.puts(" skipped ");
        con.hex_bytes(&[i.skipped_slot, i.skip_reason]);
        con.puts(" seq ");
        con.dec(i.bootstate_seq);
        con.puts(" layout ");
        con.dec(i.layout_id);
        con.puts(" rst ");
        con.hex32(i.reset_reason[0]);
        con.put(b' ');
        con.hex32(i.reset_reason[1]);
        con.put(b'\n');
        con.puts("backstop -> ");
        con.hex32(chosen.backstop);
        con.put(b'\n');
    }
    // The production marker of the RWDT contract (check.sh greps it in the default and slice images).
    con.line(if cfg!(feature = "handover") { "kernel RWDT: 10 s" } else { "kernel RWDT: off" });
    if VERBOSE {
        hw::print_pmp_pma(con);
        hw::stack_report(con); // the bench row: the deepest the stage stack got, ROM calls included
    }
    Uart::drain();
    hw::backstop_write(chosen.backstop);
    if chosen.clear_crash {
        hw::crash_clear(); // a new run of crashes starts here (#681 crashloop::fresh)
    } else if let Some(w) = chosen.crash_write {
        hw::crash_write(w); // #696: an RWDT reset counted, or the boot before's this-boot mark cleared
    }
    // A default since the kernel feeds the RWDT (#659 phase 2, #681); pack.sh --no-handover for a kernel that does not.
    if cfg!(feature = "handover") {
        hw::rwdt_arm(hw::RWDT_HANDOVER_MS);
    } else {
        hw::rwdt_off();
    }
    // #917: every kernel starts with the PSRAM ECC registers at their reset values, an older one included
    hw::psram_ecc_off();
    let i = &mut chosen.info;
    i.mtime = hw::mtime();
    // SAFETY: the layout validated, `plan` came from select with it, interrupts are off (boot.S).
    let why = unsafe { hw::jump(hart, &chosen.plan, &chosen.info.to_bytes()) };
    con.puts("FAIL jump: ");
    con.line(why);
    "the jump failed"
}

fn layout_err(e: boot_core::handoff::LayoutError) -> &'static str {
    use boot_core::handoff::{Area, LayoutError};
    match e {
        LayoutError::StagingTooSmall => "staging smaller than the window",
        LayoutError::Unaligned => "an area is empty or unaligned",
        LayoutError::HandoffTooSmall => "trampoline, stack and BootInfo do not fit the handoff page",
        LayoutError::Legacy => "the pre-#740 handoff page does not fit the window",
        LayoutError::Overlap(Area::Staging, Area::Reserved) => "staging overlaps ROM memory or the L2 cache",
        LayoutError::Overlap(Area::Stage, _) | LayoutError::Overlap(_, Area::Stage) => {
            "the stage overlaps staging or a handoff page"
        }
        LayoutError::Overlap(..) => "two areas overlap",
    }
}

fn park() -> ! {
    loop {
        // SAFETY: wfi has no memory effect.
        unsafe { core::arch::asm!("wfi") };
    }
}

#[unsafe(no_mangle)]
extern "C" fn stage_trap(mcause: u32, mepc: u32, mtval: u32) -> ! {
    let mut con = Uart;
    con.puts("\nLBOOT TRAP mcause ");
    con.hex32(mcause);
    con.puts(" mepc ");
    con.hex32(mepc);
    con.puts(" mtval ");
    con.hex32(mtval);
    con.put(b'\n');
    if VERBOSE {
        hw::stack_report(&mut con);
    }
    Uart::drain();
    hw::rwdt_off(); // park visibly instead of a reset loop that hides the trap line (review-615 M2)
    park()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    let mut con = Uart;
    con.line("\nLBOOT PANIC");
    Uart::drain();
    hw::rwdt_off();
    park()
}
