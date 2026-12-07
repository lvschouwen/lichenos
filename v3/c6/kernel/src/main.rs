//! Lichen v3 ESP32-C6 kernel, skeleton (#735, C2 of the 2026-12-07 C6 directive on #642). The C6 stage
//! (v3/boot/boot-esp32c6) loads it from flash 0x10000 into SRAM and jumps here with its BootInfo. It measures the CPU
//! clock, prints the UART ID line the P4's boot check reads (boot_core::c6::write_id_line), and the flash diag line when
//! the flash runs DIO, then feeds the RWDT the stage handed over and prints one `c6 up` line every 10 s.
//!
//! Next (#735's remaining scope): threads with priorities and timer preemption implementing esp-radio's
//! SchedulerImplementation, MWDT0 under the scheduler, the crash record in LP SRAM, the diag channel, XIP for the
//! radio blobs.
#![no_std]
#![no_main]

mod hw;

use boot_core::c6::{self, BootInfo, Ident};
use boot_core::console::Console;
use hw::Uart;

core::arch::global_asm!(include_str!("start.S"));

/// The C6 firmware id: the commit this kernel is built from (check.sh exports LICHEN_C6_BUILD).
const FW_ID: u32 = c6::parse_build_id(match option_env!("LICHEN_C6_BUILD") {
    Some(s) => s,
    None => "0",
});

/// The stage's BootInfo, if a0 says there is one and a1 points into the stage's RAM; copied before anything else.
fn boot_info(magic: u32, at: u32) -> Option<BootInfo> {
    if magic != c6::ENTRY_MAGIC || !c6::STAGE_RAM.contains(at, c6::BOOTINFO_LEN as u32) {
        return None;
    }
    // SAFETY: `at` lies inside the stage's RAM (checked above), which this kernel's image, bss and stack never cover
    // (link.ld ASSERT), and nothing has written it since the stage did.
    let bytes = unsafe { core::slice::from_raw_parts(at as *const u8, c6::BOOTINFO_LEN) };
    BootInfo::from_bytes(bytes).ok()
}

#[no_mangle]
extern "C" fn kmain(magic: u32, info_at: u32) -> ! {
    let info = boot_info(magic, info_at);
    hw::rwdt_feed();
    let mut con = Uart;
    let id = Ident {
        fw_id: FW_ID,
        link_major: lichen_link::VERSION_MAJOR,
        link_minor: lichen_link::VERSION_MINOR,
        cpu_mhz: hw::measure_cpu_mhz(),
    };
    con.put(b'\n');
    c6::write_id_line(&mut con, &id, info.as_ref());
    match info {
        Some(b) => {
            c6::write_flash_diag(&mut con, &b);
            con.puts("c6 boot: stage ");
            con.hex32(b.stage_build);
            con.puts(" entry_us ");
            con.dec(b.t_entry_us);
            con.puts(" kernel ");
            con.dec(b.kernel_len);
            con.puts(" B load_us ");
            con.dec(b.load_us);
            con.puts(" jump_us ");
            con.dec(b.t_jump_us);
            con.puts(" sr ");
            con.hex32(b.status);
            con.put(b'\n');
        }
        None => con.line("c6 boot: no BootInfo from the stage"),
    }
    idle(&mut con)
}

/// Feed the RWDT and say so every 10 s (SYSTIMER seconds since reset). No interrupts yet: the scheduler brings them.
fn idle(con: &mut Uart) -> ! {
    let mut next = 10u64;
    loop {
        hw::rwdt_feed();
        let s = hw::systimer() / 16_000_000;
        if s >= next {
            con.puts("c6 up s=");
            con.dec(s as u32);
            con.put(b'\n');
            next = s + 10;
        }
    }
}

#[no_mangle]
extern "C" fn ktrap(mcause: u32, mepc: u32, mtval: u32) -> ! {
    let mut con = Uart;
    con.puts("\nc6 TRAP mcause ");
    con.hex32(mcause);
    con.puts(" mepc ");
    con.hex32(mepc);
    con.puts(" mtval ");
    con.hex32(mtval);
    con.put(b'\n');
    // The RWDT the stage armed is not fed any more: it resets the C6 within 10 s, and the P4 sees the ID line again.
    loop {
        // SAFETY: wfi has no memory effect.
        unsafe { core::arch::asm!("wfi") };
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    let mut con = Uart;
    con.line("\nc6 PANIC");
    loop {
        // SAFETY: wfi has no memory effect.
        unsafe { core::arch::asm!("wfi") };
    }
}
