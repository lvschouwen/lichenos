//! Lichen v3 boot stage for the ESP32-C6 (#735, C2 of the 2026-12-07 C6 directive on #642; A/B since #734). The ROM
//! loads this stage from flash 0x0; it lights the display backlight, handles the ROM's watchdogs, brings the CPU to
//! 160 MHz and the flash to 80 MHz, reads the flash's JEDEC ID and status registers, switches to QIO only for a part
//! on boot_core::c6flash's allowlist, reads the slot selector (boot_core::c6sel) and verifies the kernel image in the
//! slot it names (SHA-256 required) while copying it into the kernel window, and jumps to it with a BootInfo. It never
//! switches slots on its own: a selected slot that fails parks the stage, the P4 decides. No writes to flash
//! other than the one quad-enable status write (cold boots only); of the eFuse controller only two read registers (the
//! regulator bias before 160 MHz), never a write. A kernel that fails is reported and
//! the stage parks with the RWDT off: the P4 sees no ID line and recovers the C6 through its ROM (directive §2).
#![no_std]
#![no_main]

mod clock;
mod flash;
mod hw;
mod xip;

use boot_core::c6::{self, BootInfo, FlashReason};
use boot_core::c6xip::{self, XipSeg};
use boot_core::console::Console;
use boot_core::image::{self, ImageError, Loader, VerifyOpts};
use boot_core::mem::SegClass;
use hw::Uart;

/// The diagnostic build (#784): the stack high-water report. Off in the production image.
const VERBOSE: bool = cfg!(feature = "verbose");

core::arch::global_asm!(include_str!("boot.S"));

/// The commit the stage is built from (v3/boot/check.sh exports LICHEN_STAGE_BUILD).
const STAGE_BUILD: u32 = c6::parse_build_id(match option_env!("LICHEN_STAGE_BUILD") {
    Some(s) => s,
    None => "0",
});

/// The BootInfo bytes the kernel reads (a1): in the stage's RAM, which the kernel window never covers.
static mut BOOTINFO: [u8; c6::BOOTINFO_LEN] = [0; c6::BOOTINFO_LEN];

#[unsafe(no_mangle)]
extern "C" fn stage_main() -> ! {
    if VERBOSE {
        hw::stack_paint(); // first, so the high water covers everything the stage runs
    }
    let t_entry = hw::now_us();
    let wdt_before = hw::wdt_state();
    hw::wdt_init();
    hw::backlight_on();
    let mut con = Uart;
    con.line("");
    con.puts("LC6 stage up build ");
    con.hex32(STAGE_BUILD);
    con.puts(" rst ");
    let rst = hw::reset_reason();
    con.dec(rst);
    con.puts(" t_us ");
    con.dec(t_entry);
    con.put(b'\n');
    con.puts("wdt as found: timg0 ");
    con.hex32(wdt_before[0]);
    con.puts(" timg1 ");
    con.hex32(wdt_before[1]);
    con.puts(" rwdt ");
    con.hex32(wdt_before[2]);
    con.puts(" swd ");
    con.hex32(wdt_before[3]);
    con.put(b'\n');
    con.line("backlight: gpio15 high");
    // rev-735 L5: a kernel that keeps dying to a watchdog after its ID line must not look alive to the P4
    let (rec, decision) = c6::next_boot(hw::boot_record_read(), rst);
    hw::boot_record_write(&rec);
    con.puts("boot record: watchdog resets in a row ");
    con.dec(rec.watchdog_resets);
    con.put(b'\n');
    if decision == c6::BootDecision::CrashLoop {
        con.line("END c6 stage: crash loop (watchdog resets in a row), not starting the kernel");
        con.line("LC6: parked, RWDT off (the P4 recovers the C6 through its ROM)");
        Uart::drain();
        hw::rwdt_off();
        park()
    }
    let (cpu_mhz, clock_ok) = clocks(&mut con);
    // SAFETY: PCR clock registers and SPI1's CLOCK register, reads.
    let flash_mhz = unsafe {
        boot_core::c6clock::flash_mhz(
            hw::rd(clock::PCR_SYSCLK_CONF),
            hw::rd(clock::PCR_MSPI_CLK_CONF),
            hw::rd(flash::SPI1_CLOCK),
        )
    };
    let (jedec, status, mut reason) = flash_id(&mut con);
    if reason == FlashReason::Qio && !(clock_ok && flash_mhz == boot_core::c6clock::FLASH_MHZ) {
        // rev-735 M1: no status write at a read timing the stage did not set up (a stable bit shift would pass every
        // agreement check)
        reason = FlashReason::ClockFailed;
    }
    if reason == FlashReason::Qio {
        // rev-735 L3: the non-volatile write only on a cold boot (power-on or the P4's EN reset: reason 1)
        reason = go_qio(&mut con, jedec, status, rst == 1);
    }
    let mut info = BootInfo {
        stage_build: STAGE_BUILD,
        reset_reason: rst,
        jedec: jedec.unwrap_or(0),
        status: status.unwrap_or(0),
        qio: reason == FlashReason::Qio,
        flash_mhz: flash_mhz as u8,
        reason,
        cpu_mhz: cpu_mhz as u8,
        t_entry_us: t_entry,
        t_jump_us: 0,
        kernel_len: 0,
        load_us: 0,
        slot: None,
        selector: None,
        trial: None,
    };
    let why = boot(&mut con, &mut info);
    con.puts("END c6 stage: no kernel: ");
    con.line(why);
    con.line("LC6: parked, RWDT off (the P4 recovers the C6 through its ROM)");
    Uart::drain();
    hw::rwdt_off();
    park()
}

/// MSPI_FAST's divider, the regulator bias, the CPU to 160, and only then the ROM's SPI divider 1 and the 80 MHz dummy
/// fix (rev-735 M1: a failed switch leaves the flash path as the ROM set it). Returns the CPU MHz the registers now
/// select and whether the whole switch worked.
fn clocks(con: &mut Uart) -> (u32, bool) {
    con.puts("step: clocks; uart0 sclk ");
    // SAFETY: PCR_UART0_SCLK_CONF, a read (its source must not be the CPU clock).
    con.hex32(unsafe { hw::rd(hw::PCR_UART0_SCLK_CONF) });
    con.puts(" mspi ");
    // SAFETY: PCR clock registers, reads.
    con.hex32(unsafe { hw::rd(clock::PCR_MSPI_CLK_CONF) });
    con.puts(" ahb ");
    // SAFETY: as above.
    con.hex32(unsafe { hw::rd(clock::PCR_AHB_FREQ_CONF) });
    con.puts(" sysclk ");
    // SAFETY: as above.
    con.hex32(unsafe { hw::rd(clock::PCR_SYSCLK_CONF) });
    con.puts(" i2c_mst_clk ");
    // SAFETY: a MODEM_LPCON clock register, a read.
    con.hex32(unsafe { hw::rd(clock::MODEM_LPCON_I2C_MST_CLK_CONF) });
    con.put(b'\n');
    Uart::drain();
    // IDF rtc_clk_init's order: the analog side, the regulator, the MSPI divider, then the CPU
    if let Err(e) = clock::analog_init() {
        clock_fail(con, e);
        // SAFETY: PCR clock registers, reads.
        let mhz =
            unsafe { boot_core::c6clock::cpu_mhz(hw::rd(clock::PCR_SYSCLK_CONF), hw::rd(clock::PCR_CPU_FREQ_CONF)) };
        return (mhz, false);
    }
    let bias = clock::regulator_for_160();
    con.puts("clock: hp regulator dbias ");
    con.dec(bias.0);
    con.puts(" lp ");
    con.dec(bias.1);
    con.puts(" (efuse sys2 ");
    con.hex32(bias.2);
    con.puts(" sys3 ");
    con.hex32(bias.3);
    con.line(", read only)");
    clock::mspi_80();
    match clock::cpu_160() {
        Ok(r) => {
            flash::clock_80();
            con.puts("clock: sysclk was ");
            con.hex32(r.sysclk_before);
            con.puts(" cpu_conf ");
            con.hex32(r.cpu_conf_before);
            con.line(if r.pll_configured { " (XTAL: BBPLL configured)" } else { " (already on the PLL)" });
            con.puts("clock: cpu ");
            con.dec(r.mhz);
            con.puts(" MHz, mspi_fast ");
            // SAFETY: a PCR clock register, a read.
            con.dec(boot_core::c6clock::mspi_fast_mhz(unsafe { hw::rd(clock::PCR_MSPI_CLK_CONF) }));
            con.line(" MHz");
            (r.mhz, true)
        }
        Err(e) => {
            clock_fail(con, e);
            // SAFETY: PCR clock registers, reads.
            let mhz = unsafe {
                boot_core::c6clock::cpu_mhz(hw::rd(clock::PCR_SYSCLK_CONF), hw::rd(clock::PCR_CPU_FREQ_CONF))
            };
            (mhz, false)
        }
    }
}

/// `clock: FAIL <which step>, cpu stays on the ROM clock`: the step names the regi2c block and register, or the
/// calibration with ANA_CONF0, so one bench run says which part of the analog sequence failed.
fn clock_fail(con: &mut Uart, e: clock::ClockError) {
    con.puts("clock: FAIL ");
    match e {
        clock::ClockError::RegI2c { block, reg } => {
            con.puts("analog i2c busy at block ");
            con.hex_bytes(&[block]);
            con.puts(" reg ");
            con.dec(reg as u32);
        }
        clock::ClockError::Readback { block, reg, read } => {
            con.puts("block ");
            con.hex_bytes(&[block]);
            con.puts(" reg ");
            con.dec(reg as u32);
            con.puts(" read back ");
            con.hex_bytes(&[read]);
        }
        clock::ClockError::PllCal { conf0 } => {
            con.puts("bbpll calibration timeout, ana_conf0 ");
            con.hex32(conf0);
        }
    }
    con.line(", cpu stays on the ROM clock");
}

/// Three agreeing RDIDs (boot_core::boot::jedec_agreed) and the status registers, read before anything is written. An XMC
/// part that lost its ID is started again first (#774). The reason is `Qio` when the part may be switched.
fn flash_id(con: &mut Uart) -> (Option<u32>, Option<u32>, FlashReason) {
    use boot_core::c6flash::{is_xmc, xmc_lost, xmc_start};
    con.line("step: flash id (dio 80)");
    let mut jedec = boot_core::boot::jedec_agreed(&mut flash::jedec_id);
    let table = flash::sfdp_mfg();
    con.puts("flash: table mfg ");
    con.hex32(table.map_or(0xFFFF_FFFF, u32::from));
    con.put(b'\n');
    if xmc_lost(jedec, table) {
        let sent = xmc_start(&mut flash::command, &mut hw::wait_us);
        con.line(if sent { "flash: xmc part without its id, started again" } else { "flash: xmc start broken off" });
        // an ID that still is not XMC's does not count: it could match another maker's part, whose status bits a cold
        // boot may write
        jedec = boot_core::boot::jedec_agreed(&mut flash::jedec_id).filter(|&id| is_xmc(id));
    }
    let status = flash::status();
    con.puts("flash: jedec ");
    match jedec {
        Some(j) => con.hex32(j),
        None => con.puts("unstable"),
    }
    con.puts(" sr1/2/3 ");
    match status {
        Some(s) => con.hex32(s),
        None => con.puts("unread"),
    }
    con.put(b'\n');
    flash::config_param(jedec.unwrap_or(0));
    let reason = match boot_core::c6flash::qe_part(jedec) {
        Ok(p) => {
            con.puts("flash: part ");
            con.line(p.name);
            FlashReason::Qio
        }
        Err(r) => r,
    };
    if cfg!(feature = "dio") {
        return (jedec, status, FlashReason::Forced);
    }
    (jedec, status, reason)
}

/// Quad-enable and the ROM's QIO mode. Returns `Qio`, or why the flash stays on DIO.
fn go_qio(con: &mut Uart, jedec: Option<u32>, status: Option<u32>, cold: bool) -> FlashReason {
    use boot_core::c6flash::QeOutcome;
    let Ok(part) = boot_core::c6flash::qe_part(jedec) else { return FlashReason::UnknownPart };
    let Some(before) = status else { return FlashReason::IdUnstable };
    con.line(if cold { "step: quad enable (cold boot: a write is allowed)" } else { "step: quad enable (read only)" });
    let outcome = flash::quad_enable(part.method, before, cold);
    con.puts("flash: qe ");
    con.line(match outcome {
        QeOutcome::AlreadySet => "already set",
        QeOutcome::Set => "set (status written once)",
        QeOutcome::Unstable => "status reads disagree: no write",
        QeOutcome::Mismatch => "status differs from the id step: no write",
        QeOutcome::WriteNotAllowed => "clear, not a cold boot: no write",
        QeOutcome::Failed => "write failed (WIP waited, WRDI sent)",
        QeOutcome::ClearReadOnly => "clear on a read-only part: no write",
    });
    match outcome {
        QeOutcome::AlreadySet | QeOutcome::Set => {}
        QeOutcome::Unstable | QeOutcome::Mismatch => return FlashReason::IdUnstable,
        QeOutcome::WriteNotAllowed => return FlashReason::QeNotCold,
        QeOutcome::Failed => return FlashReason::QeWriteFailed,
        QeOutcome::ClearReadOnly => return FlashReason::QeClearReadOnly,
    }
    con.line("step: qio mode");
    let rc = flash::set_mode(flash::MODE_QIO);
    con.puts("flash: qio readmode rc ");
    con.dec(rc);
    con.put(b'\n');
    if rc != 0 {
        flash::set_mode(flash::MODE_DIO);
        return FlashReason::QioModeFailed;
    }
    FlashReason::Qio
}

/// Verify and load the kernel, fill in the BootInfo and jump. Returns only why it did not.
fn boot(con: &mut Uart, info: &mut BootInfo) -> &'static str {
    let Some(mut sel) = select(con) else { return "selector corrupt" };
    let mut loaded = load(con, info.qio, sel.0);
    if let (Err(_), Some(why)) = (loaded, c6::dio_retry(info.qio)) {
        // The SHA-256 is the proof of the quad lines (#735: never fall back silently): retry on DIO and say so.
        con.line("flash: kernel failed over QIO, retrying on DIO");
        flash::set_mode(flash::MODE_DIO);
        info.qio = false;
        info.reason = why;
        // the selector again too: read over broken quad lines both records lack their magic and look absent, which
        // would boot slot A whatever the records say; the image SHA passing over DIO is what proves this read
        sel = match select(con) {
            Some(x) => x,
            None => return "selector corrupt",
        };
        loaded = load(con, false, sel.0);
    }
    let (slot, selector, trial) = sel;
    info.slot = Some(slot);
    info.selector = selector;
    info.trial = Some(trial);
    let (v, load_us, crcs) = match loaded {
        Ok(x) => x,
        Err(e) => return image_err(e),
    };
    let mut table = [0u32; c6xip::ENTRIES];
    let pages = match c6xip::check_kernel(&v, slot, &mut table) {
        Ok(p) => p,
        Err(e) => {
            con.puts("kernel: not loadable ");
            con.line(match e {
                c6xip::KernelError::Segment { .. } => "segment",
                c6xip::KernelError::Entry => "entry not in SRAM",
                c6xip::KernelError::Xip(_) => "xip segment off its page offset or outside the slot",
            });
            return "kernel not loadable";
        }
    };
    if pages > 0
        && let Err(why) = xip_on(con, &v, slot, &table, pages, &crcs, info)
    {
        return why;
    }
    info.kernel_len = v.image_len;
    info.load_us = load_us;
    if !info.qio {
        c6::write_flash_diag(con, info);
    }
    con.puts("kernel: ");
    con.dec(v.image_len);
    con.puts(" B in ");
    con.dec(load_us);
    con.puts(" us, entry ");
    con.hex32(v.entry);
    con.line(", RWDT 10 s for the kernel");
    if VERBOSE {
        hw::stack_report(con); // the bench row: the deepest the stage stack got, ROM calls included
    }
    Uart::drain();
    hw::rwdt_arm(hw::RWDT_HANDOVER_MS);
    info.t_jump_us = hw::now_us();
    // SAFETY: the only reference to BOOTINFO, written once right before the jump; the kernel only reads it.
    let bytes: &'static [u8; c6::BOOTINFO_LEN] = unsafe {
        let p = &raw mut BOOTINFO;
        *p = info.to_bytes();
        &*p
    };
    // SAFETY: check_kernel passed: every RAM segment is in the kernel window and was copied by the verified read, every
    // XIP segment is mapped and read back with the verified CRC, the entry is in RAM; interrupts are off (boot.S).
    unsafe { hw::jump(v.entry, bytes) }
}

/// CRC-32 per XIP segment, in image order, as the verified read streamed it.
type Crcs = [u32; image::MAX_SEGMENTS];

/// The slot selector's two records (boot_core::c6sel): the slot to boot and the record that named it, or None when no
/// record is valid and one is corrupt (park: the stage never guesses a slot). One line, `sel <r0> <r1> -> <slot>`, each
/// record `-` (absent), `!` (corrupt) or `<slot>:<seq>`.
fn select(con: &mut Uart) -> Option<(u8, Option<u8>, bool)> {
    use boot_core::c6sel::{self, Choice, Read};
    use boot_core::flash::FlashRead;
    let mut read = [Read::Absent; 2];
    con.puts("sel");
    for (i, at) in c6sel::RECORD_AT.iter().enumerate() {
        let mut b = [0u8; c6sel::LEN];
        // a read error reads as corrupt: the stage cannot tell what the sector holds
        read[i] = flash::RomFlash.read(*at, &mut b).map_or(Read::Corrupt, |()| c6sel::Record::decode(&b));
        con.put(b' ');
        match read[i] {
            Read::Absent => con.put(b'-'),
            Read::Corrupt => con.put(b'!'),
            Read::Valid(r) => {
                con.puts(c6::slot_name(r.slot));
                con.put(b':');
                con.dec(r.seq);
            }
        }
    }
    con.puts(" -> ");
    match c6sel::choose(read) {
        Choice::Boot { slot, from, state } => {
            con.puts(c6::slot_name(slot));
            con.put(b' ');
            con.line(state.word());
            Some((slot, from.map(|i| i as u8), state == c6sel::State::Trial))
        }
        Choice::Corrupt => {
            con.line("none");
            None
        }
    }
}

fn load(con: &mut Uart, qio: bool, slot: u8) -> Result<(image::Verified, u32, Crcs), ImageError> {
    con.puts("step: kernel verify+load ");
    con.puts(c6::slot_name(slot));
    con.put(b' ');
    con.line(if qio { "qio" } else { "dio" });
    let t0 = hw::now_us();
    let opts = VerifyOpts { chip_id: c6::CHIP_ID, require_hash: true };
    let mut loader = WindowLoader(c6xip::Stream::default());
    let r = c6::slot_range(slot);
    let r = image::verify_into(&mut flash::RomFlash, r.start, r.end - r.start, opts, &mut hw::rwdt_feed, &mut loader);
    let us = hw::now_us().wrapping_sub(t0);
    if let Err(e) = r {
        con.puts("kernel: FAIL ");
        con.line(image_err(e));
    }
    r.map(|v| (v, us, loader.0.crcs))
}

/// Map the kernel's XIP segments and check every byte through the cache against the CRC the verified read gave. A
/// mismatch over QIO maps again over DIO (`FlashReason::XipQioBad`); a mismatch over DIO unmaps and refuses the kernel.
fn xip_on(
    con: &mut Uart,
    v: &image::Verified,
    slot: u8,
    table: &[u32; c6xip::ENTRIES],
    pages: usize,
    crcs: &Crcs,
    info: &mut BootInfo,
) -> Result<(), &'static str> {
    let mut segs = [XipSeg::default(); image::MAX_SEGMENTS];
    let n = c6xip::xip_segments(v, slot, &mut segs);
    con.line("step: xip map");
    let mut bad = map_and_check(con, table, &segs[..n], &crcs[..n])?;
    if bad.is_some() && info.qio {
        con.line("xip: cached reads differ over QIO, mapping again over DIO");
        // nothing mapped while SPI0's read mode changes, so no cache fill can run half in one mode
        xip::unmap();
        flash::set_mode(flash::MODE_DIO);
        info.qio = false;
        info.reason = FlashReason::XipQioBad;
        bad = map_and_check(con, table, &segs[..n], &crcs[..n])?;
    }
    if let Some(i) = bad {
        xip::unmap();
        con.puts("xip: FAIL segment ");
        con.dec(i as u32);
        con.puts(" at ");
        con.hex32(segs[i].vaddr);
        con.line(" reads wrong through the cache");
        return Err("xip check failed");
    }
    con.puts("xip: ");
    con.dec(n as u32);
    con.puts(" segments, ");
    con.dec(pages as u32);
    con.puts(" pages of 64 KB mapped, crc ok over ");
    con.line(if info.qio { "qio" } else { "dio" });
    Ok(())
}

fn map_and_check(
    con: &mut Uart,
    table: &[u32; c6xip::ENTRIES],
    segs: &[XipSeg],
    crcs: &[u32],
) -> Result<Option<usize>, &'static str> {
    if let Err(xip::MapError::Readback { entry, read }) = xip::map(table) {
        con.puts("xip: FAIL mmu entry ");
        con.dec(entry as u32);
        con.puts(" read back ");
        con.hex32(read);
        con.put(b'\n');
        return Err("xip map failed");
    }
    Ok(xip::first_mismatch(segs, crcs))
}

fn image_err(e: ImageError) -> &'static str {
    match e {
        ImageError::Flash => "flash read",
        ImageError::BadMagic(0xFF) => "no kernel (erased)",
        ImageError::BadMagic(_) => "bad magic",
        ImageError::BadSegmentCount(_) => "segment count",
        ImageError::WrongChip(_) => "not an ESP32-C6 image",
        ImageError::SegmentUnaligned => "segment length",
        ImageError::TooLong => "longer than the slot",
        ImageError::BadChecksum => "checksum",
        ImageError::BadHashFlag(_) | ImageError::NoHash => "no SHA-256 appended",
        ImageError::BadHash => "SHA-256 mismatch",
        ImageError::NotLoadable { .. } => "a segment outside the kernel and flash windows",
    }
}

/// Copies verified bytes straight into the kernel window. Which segment is RAM, XIP or skipped, and the CRC of each
/// XIP segment, is `boot_core::c6xip::Stream` (host-tested, the same rule as `check_kernel`, rev-735x L2); this only
/// copies the RAM ranges it is handed, every write bounded by its segment.
struct WindowLoader(c6xip::Stream);

impl Loader for WindowLoader {
    fn segment(&mut self, _: usize, addr: u32, len: u32) -> Result<(), SegClass> {
        self.0.segment(addr, len)
    }
    fn data(&mut self, addr: u32, data: &[u8]) {
        let Some((s, e)) = self.0.data(data) else { return };
        let Some(end) = addr.checked_add(data.len() as u32) else { return };
        if addr < s || end > e {
            return;
        }
        // SAFETY: [addr, end) lies in a segment the map classified as kernel-window RAM, which nothing in the stage
        // uses (the window ends below STAGE_RAM).
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), addr as *mut u8, data.len()) }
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
    con.puts("\nLC6 TRAP mcause ");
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
    hw::rwdt_off();
    park()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    let mut con = Uart;
    con.line("\nLC6 PANIC");
    Uart::drain();
    hw::rwdt_off();
    park()
}
