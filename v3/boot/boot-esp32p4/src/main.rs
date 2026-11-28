//! Lichen v3 boot stage for the ESP32-P4 (#615). Loaded with load-ram (or, one day, by the ROM from flash 0x2000), it
//! prints, switches off the ROM's watchdogs, reads the partition table and otadata, and walks the boot order: each slot
//! is SHA-256-verified while it is staged, a failing slot falls back to the next, and the first good one is handed to
//! the trampoline, which copies it over the window (this stage included) and jumps to its header entry with a0 = hart
//! id, a1 = the BootInfo. No bootable slot: the reason, then park. It never writes flash, never touches the eFuse
//! controller and does no MMU, clock, PSRAM or C6-pin work. Feature `proof`: the step-1 read-only report, no jump.
#![no_std]
#![no_main]

mod hw;

use boot_core::console::Console;
use boot_core::mem::Range;
use hw::{Uart, MEMORY_MAP};

core::arch::global_asm!(include_str!("boot.S"));

/// Entry contract: a0 = hart id, a1 = junk under load-ram (the ROM leaves 0x14) and not used by this stage. The kernel
/// gets the same a0 and the BootInfo in a1.
#[no_mangle]
extern "C" fn stage_main(hart: u32, a1: u32) -> ! {
    // The ROM's watchdogs before the first print (review M2): a flash boot arms them, and printing takes time.
    let before = hw::wdt_state();
    hw::wdt_disable();
    let after = hw::wdt_state();
    let mut con = Uart;
    con.line("");
    con.line("LBOOT stage up");
    con.puts("a0 ");
    con.hex32(hart);
    con.puts(" a1 ");
    con.hex32(a1);
    con.put(b'\n');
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
    con.line("step: flash size");
    con.puts("config_param rc ");
    con.hex32(hw::flash_set_size() as u32);
    con.put(b'\n');
    let mut flash = hw::RomFlash;
    let cfg = boot_core::proof::ProofConfig {
        chip_id: boot_core::image::CHIP_ID_ESP32P4,
        table_offset: boot_core::partition::TABLE_OFFSET,
    };
    if cfg!(feature = "proof") {
        boot_core::proof::run(&mut flash, &mut con, &MEMORY_MAP, cfg, &mut || {});
    } else {
        let reason = boot(&mut flash, &mut con, cfg, hart);
        con.puts("END boot: no bootable slot: ");
        con.line(reason);
    }
    Uart::drain();
    park()
}

/// Select, stage and jump. Returns only the reason nothing was jumped to.
fn boot(flash: &mut hw::RomFlash, con: &mut Uart, cfg: boot_core::proof::ProofConfig, hart: u32) -> &'static str {
    use boot_core::handoff::{l2_carve_start, Layout, L2MEM_END};
    con.line("LBOOT boot v1: verify, stage, jump");
    con.line("step: layout");
    let reg = hw::l2_cachesize_reg();
    con.puts("l2 cache size reg ");
    con.hex32(reg);
    let Some(carve) = l2_carve_start(reg) else {
        con.put(b'\n');
        return "unknown L2 cache size, staging not safe";
    };
    con.puts(" carve ");
    con.hex32(carve);
    con.put(b'\n');
    let reserved = [hw::ROM_RESERVED, Range::new(carve, L2MEM_END)];
    let layout = Layout {
        window: hw::WINDOW,
        staging: hw::STAGING,
        handoff: hw::HANDOFF,
        stage: hw::stage_range(),
        reserved: &reserved,
    };
    for (name, r) in
        [("window", layout.window), ("staging", layout.staging), ("handoff", layout.handoff), ("stage", layout.stage)]
    {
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
    if let Err(e) = layout.validate(hw::tramp_len()) {
        con.puts("layout FAIL ");
        con.line(layout_err(e));
        return "layout refused";
    }
    con.line("layout ok");
    // SAFETY: validate passed, so STAGING is RAM nothing else uses; this is the only reference to it.
    let staging = unsafe { hw::staging() };
    let chosen = match boot_core::boot::select(flash, con, &MEMORY_MAP, &layout, cfg, staging, &mut || {}) {
        Ok(c) => c,
        Err(e) => return boot_core::boot::reason(e),
    };
    con.puts("jump: entry ");
    con.hex32(chosen.plan.entry);
    con.puts(" a0 ");
    con.hex32(hart);
    con.puts(" a1 ");
    con.hex32(chosen.plan.boot_info);
    con.puts(" copy ");
    con.hex32(chosen.plan.src);
    con.puts(" -> ");
    con.hex32(chosen.plan.dst);
    con.puts(" len ");
    con.hex32(chosen.plan.len);
    con.put(b'\n');
    hw::print_pmp_pma(con);
    Uart::drain();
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
        LayoutError::Overlap(Area::Staging, Area::Reserved) => "staging overlaps ROM memory or the L2 cache",
        LayoutError::Overlap(Area::Stage, _) | LayoutError::Overlap(_, Area::Stage) => {
            "the stage overlaps staging or the handoff page"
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

#[no_mangle]
extern "C" fn stage_trap(mcause: u32, mepc: u32, mtval: u32) -> ! {
    let mut con = Uart;
    con.puts("\nLBOOT TRAP mcause ");
    con.hex32(mcause);
    con.puts(" mepc ");
    con.hex32(mepc);
    con.puts(" mtval ");
    con.hex32(mtval);
    con.put(b'\n');
    Uart::drain();
    park()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    let mut con = Uart;
    con.line("\nLBOOT PANIC");
    Uart::drain();
    park()
}
