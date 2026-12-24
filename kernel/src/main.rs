//! Lichen v3 kernel. One kernel, built per platform and profile (#659):
//! - `qemu-virt` (always `check`): the #607 feasibility harness (single hart, M-mode kernel, apps in U-mode behind
//!   PMP), 24 isolation cases on an emulator. Proves kernel logic only.
//! - `esp32p4` + `check`: the RAM-only bring-up run for the real chip (#611): banner, bench CHECK lines, END.
//!   M-mode traps, the tick, PMP and core 1 are #612; the run ends with the same 24 isolation cases as qemu-virt,
//!   apps in NOLOAD L2MEM slots (#613). It is loaded as two images (#659 phase 2, `bringup::PLATFORM_ROWS`):
//!   `check-a` the platform rows, `check-b` the process stages and the isolation harness.
//! - `esp32p4` without `check` (prod): the persistent kernel (`prod`): it boots, starts its apps on core 1, serves
//!   them from core 0 and runs for good. No row, harness or test stub is compiled in.
//!
//! Flash writes: only `bootstate` (bootstate A/B, #665). `perf` adds the scheduler's cycle samples to either profile.
//!
//! The crate is built for size (root Cargo.toml, #976). `#[optimize(speed)]` is for the functions every switch or service
//! call goes through, and only for those: measure kernel.ctx_switch and kernel.ipc.svc_rtt before adding or removing one.
#![no_std]
#![no_main]

#[cfg(all(feature = "qemu-virt", feature = "esp32p4"))]
compile_error!("enable exactly one platform feature: qemu-virt or esp32p4");

#[cfg(all(feature = "qemu-virt", not(feature = "check")))]
compile_error!("qemu-virt runs only the #607 harness: it is a check build");

#[cfg(all(feature = "check-a", feature = "check-b"))]
compile_error!("check-a and check-b are the two halves of the check image: enable one, or `check` for both");
// The display stop bench (#684) is prod plus one hook in the prod display service: with `check` that service is not
// built and the bench would vanish silently; next to another bench image the two hooks would mix (review-684-trunk L1).
#[cfg(all(feature = "display-bench", any(feature = "check", feature = "health-bench", feature = "crash-test")))]
compile_error!("display-bench is its own bench image: not with check, health-bench or crash-test");
// The compositor bench (#632) owns the framebuffer in place of the status screen; another bench's display hooks
// would draw into it too.
#[cfg(all(
    feature = "compositor-bench",
    any(feature = "check", feature = "gfx-bench", feature = "display-bench", feature = "health-bench")
))]
compile_error!("compositor-bench is its own bench image: not with check, gfx-bench, display-bench or health-bench");

mod console;
mod global;
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
#[allow(dead_code, reason = "the images with neither the card nor the Wi-Fi manager keep no sealed store")]
mod placeflash;
mod platform;
#[allow(dead_code)] // the boot path that reads it is #782 lane C; until then #[used] only keeps it in the image
mod sysimg_table;

// One kernel in every profile (#659): scheduler, loader, syscalls, PMP views and the trap vector.
mod csr;
mod ipc;
mod loader;
mod objects;
mod pmp;
mod sched;
mod shm;
mod syscall;
mod trap;
use lichen_kcore::handles;

// Bootstate writes (#665; with sysdata's places and the P4 update's armed slot, #640, the kernel's only flash writes): kmain (prod) and the check rows call
// on_boot; confirm_good is #659 phase 2's.
#[cfg(feature = "esp32p4")]
mod bootstate;
// The kernel's one DMA map (#622): no prod driver uses DMA yet, the check rows test it.
#[cfg(feature = "esp32p4")]
#[cfg_attr(not(feature = "check"), allow(dead_code))]
mod dma;
#[cfg(feature = "esp32p4")]
mod forward;
// #628: peripheral interrupts routed to core 0's services (wake and poll, no trap). prod runs the sweep and the
// dispatcher; no prod service claims a line yet (the first driver does), only check-a's bench rows.
#[cfg(feature = "esp32p4")]
#[cfg_attr(not(feature = "check"), allow(dead_code))]
mod irq;
// #629: the keyboard service on core 0 (I2C0 + TCA8418 + the raw key queue). No prod serve loop starts it yet (#633 does,
// with the input service); the check rows run it.
// Dead in prod and in the probe-622 image (no check rows there) until #633 starts it.
#[cfg(feature = "esp32p4")]
#[allow(dead_code)]
mod input;
// prod brings PSRAM up but loads no app there yet: the allocator's API (alloc, grant, load_code, release_owner) is
// what phase 2 of #659 puts the apps on (#621), and only the check rows call it until then.
#[cfg(feature = "esp32p4")]
#[cfg_attr(not(feature = "check"), allow(dead_code))]
mod psram;
#[cfg(feature = "esp32p4")]
mod services;
#[cfg(feature = "esp32p4")]
mod smp;
#[cfg(feature = "esp32p4")]
mod timebase;

// The #659 phase 2 seams, in both esp32p4 profiles: each file gates its own contents (an inner `#![cfg]` or
// `#![allow]`), so the slices that fill them never edit these lines.
#[cfg(feature = "esp32p4")]
mod diag;
#[cfg(feature = "esp32p4")]
mod health;
#[cfg(feature = "esp32p4")]
mod reaper;

// prod (#659): the persistent kernel, by role: boot (core 0 up to `kernel ready`), serve (core 0 for good) and
// procmgr (the apps and core 1's supervisor).
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
mod prod;
// The C6's control lines, UART1 and SDIO (#720): prod releases the C6 at boot; the `c6-dev` image adds the console
// commands info, write c6img, status and sdio. Never in a check image.
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
mod c6;
#[cfg(any(feature = "blk", feature = "c6-dev", feature = "c6-link-bench"))]
mod sdhost;
// The sound output's machine (#874): the images with `prod::snddrv` (its cfg in prod/mod.rs), and check-c's rows.
#[cfg(any(
    all(feature = "esp32p4", feature = "check"),
    all(
        feature = "blk",
        not(any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"))
    )
))]
mod sndhost;
// The P4 slot update (#640): the inactive P4 slot, its C6 pair, TRIAL; started by the dev words in an image with the C6
// manager.
#[cfg(all(feature = "esp32p4", not(feature = "check"), feature = "c6-mgr"))]
mod p4up;
// The settings dev commands (#757, `sys-dev` image only; the file gates itself).
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
mod sysdev;
// The service-kill dev command (#797, `svc-kill` images only; the file gates itself).
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
mod svckill;

// check: the isolation harness (#607, #613) on both platforms, and the ESP32-P4 bring-up rows with their own trap
// path (mtrap), process stages and bench operations. Never in prod.
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_apm;
#[cfg(feature = "probe-622")]
mod bringup_apm_probe;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_apps;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_core1;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_flash;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_fwd;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_gate;
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "check-a")))]
mod bringup_ipc;
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "check-a")))]
mod bringup_ipi;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_log;
// #623: the hostile-app suite, check-b only (it runs in a lifecycle stage, which check-a has no room for).
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "check-a")))]
mod bringup_hostile;
// Not in the probe-622 image: it is check-a plus the APM probe rows and has no window left for these.
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "probe-622")))]
mod bringup_input;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_irq;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_iso;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_life;
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "probe-622")))]
mod bringup_sensors;
// #793: the KCOLD boot install and the cold-call table (slot-boot images).
mod kcold;
// #793: the KCOLD probe rows (check-a: they need the PSRAM rows' PSRAM and core 1 up).
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_kcold;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_map;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_pmp;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_procs;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_psram;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_shapes;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_sound;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_u;
// #976: words at odd addresses, in every memory and mode (check-a).
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod bringup_words;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod mtrap;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod procs;
#[cfg(all(feature = "esp32p4", feature = "check"))]
mod procs_apps;
#[cfg(feature = "check")]
mod tests;

#[cfg(feature = "qemu-virt")]
core::arch::global_asm!(include_str!("boot.S"));
// LICHEN_CHECK selects the profile's parts of the shared asm (#659): prod links one trap vector (task_trap_entry) and
// no task_leave; the bring-up vector and its U entry are boot_check_esp32p4.S's.
#[cfg(feature = "check")]
core::arch::global_asm!(".equ LICHEN_CHECK, 1", include_str!("trap.S"));
#[cfg(not(feature = "check"))]
core::arch::global_asm!(".equ LICHEN_CHECK, 0", include_str!("trap.S"));
#[cfg(all(feature = "esp32p4", feature = "check"))]
core::arch::global_asm!(".equ LICHEN_CHECK, 1", include_str!("boot_esp32p4.S"));
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
core::arch::global_asm!(".equ LICHEN_CHECK, 0", include_str!("boot_esp32p4.S"));
#[cfg(all(feature = "esp32p4", feature = "check"))]
core::arch::global_asm!(include_str!("boot_check_esp32p4.S"));

/// A kernel word that app tests try to read and overwrite; the harness checks it afterwards.
#[cfg(feature = "check")]
#[unsafe(no_mangle)]
pub static mut KCANARY: u32 = 0x5AFE_C0DE;
#[cfg(feature = "check")]
pub const KCANARY_VALUE: u32 = 0x5AFE_C0DE;

#[cfg(feature = "qemu-virt")]
#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    platform::init();
    sched::init();
    kprintln!("\nlichen-v3 poc kernel, platform {}, abi {}", platform::NAME, lichen_abi::ABI_VERSION);
    pmp::report();
    // SAFETY: called once, before any app runs and before interrupts are enabled; no other &mut Kernel exists.
    let k = unsafe { sched::this() };
    tests::boot(k)
}

/// Entry contract (same for the stage-booted and the load-ram route): M-mode, interrupts off, a0 = hart id, a1 = the
/// stage's BootInfo at exactly boot_core::bootinfo::ADDR_ESP32P4 (0x4FF00C00, #740). Anything but that exact address
/// is the load-ram dev path (the ROM leaves junk in a1, 0x14 was seen): no trial, no watchdog handover. bringup checks
/// it.
#[cfg(feature = "esp32p4")]
#[unsafe(no_mangle)]
extern "C" fn kmain(hart: usize, boot_info: *const u8) -> ! {
    // The console divider first (#823): a reset keeps what a load-ram session left in UART0, so a stage boot sets it
    // back; a load-ram boot keeps the rate the download path gave it, which the bench reads.
    if lichen_kcore::console::reinit_uart0(boot_info as usize, boot_core::bootinfo::ADDR_ESP32P4 as usize) {
        crate::platform::hw::uart::console_reinit();
    }
    // Before anything else (#692): core 1 back to its power-on state, so a software reset's leftovers cannot run.
    // SAFETY: core 0 (hart 1 parks in _start), the first statement of kmain: nothing holds C1_FOUND.
    unsafe { smp::reclaim_core1() };
    // Then, before anything can reuse the handoff page (DMA pool A, #662): copy the BootInfo out (review-615b L4).
    // SAFETY: recognise reads only when a1 is exactly ADDR_ESP32P4, the stage's handoff page in L2MEM, readable RAM.
    let info = unsafe { boot_core::bootinfo::recognise(boot_info as usize, boot_core::bootinfo::ADDR_ESP32P4) };
    sched::init();
    #[cfg(feature = "check")]
    bringup::run(hart, boot_info as usize, info);
    #[cfg(not(feature = "check"))]
    {
        // The trial bit (and the skipped slot's BAD) first, before platform init, PSRAM, the C6 and core 1 (#665): a
        // prod kernel that hangs later has already used its attempt. GOOD is #659 phase 2's: it calls
        // bootstate::confirm_good() once services have been stable for 10 s.
        let handoff = bootstate::handoff(&info);
        prod::note_boot(&info);
        let writes = bootstate::at_boot(info);
        prod::run(hart, boot_info, writes, handoff)
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // The panicking code may hold the console ring, or run on core 1 while core 0 prints: go raw first.
    #[cfg(feature = "esp32p4")]
    platform::enter_fatal();
    kprintln!("KERNEL PANIC: {info}");
    // prod: the crash record names the panic (exit's own record then keeps it), then exit resets or parks.
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    health::record_here(lichen_kcore::crash::Kind::Panic, 2);
    platform::exit(2)
}
