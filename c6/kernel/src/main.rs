//! Lichen v3 ESP32-C6 kernel (#735, C2 of the 2026-12-07 C6 directive on #642). The C6 stage (v3/boot/boot-esp32c6)
//! loads it from flash 0x10000 into SRAM and jumps here with its BootInfo.
//!
//! Boot: measure the CPU clock, print the UART ID line the P4's boot check reads (boot_core::c6::write_id_line) and
//! the flash diag line when the flash runs DIO, with interrupts still off. Then the threads (lichen_c6_sched: fixed
//! priorities, round robin among equals, 1 kHz timer preemption, sleep): idle (0), a 30 %-duty load thread (1) that
//! shows preemption, and the heartbeat (3) printing the scheduler's diag line every 10 s. MWDT0 resets the chip when
//! the idle thread starves (feature `starve`: the load thread never sleeps, for the bench). If the tick never goes
//! pending, the kernel says so and stays in the single-threaded loop of the first increment.
//!
//! Next (#735): esp-radio's SchedulerImplementation on top of this, the crash record in LP SRAM, the diag channel, XIP
//! for the radio blobs.
#![no_std]
#![no_main]

mod backlight;
mod hw;
mod sdio;
mod threads;
mod tick;

use boot_core::c6::{self, BootInfo, Ident};
use boot_core::console::Console;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use hw::Uart;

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
    // backlight first (v2's rule): the display at 30 % and the keyboard at 10 % from the first thing this kernel does
    backlight::init();
    let mut con = Uart;
    let id = Ident {
        fw_id: FW_ID,
        link_major: lichen_link::VERSION_MAJOR,
        link_minor: lichen_link::VERSION_MINOR,
        cpu_mhz: hw::measure_cpu_mhz(),
    };
    // SAFETY: written once here, before any thread runs; read only afterwards.
    unsafe {
        core::ptr::write(
            &raw mut BOOT,
            Boot {
                cpu_mhz: id.cpu_mhz,
                reset_reason: info.map(|b| b.reset_reason),
                flash: info.map(|b| (b.qio, b.flash_mhz)),
                wd_resets: hw::boot_record_read().map_or(0, |r| r.watchdog_resets),
            },
        );
    }
    con.put(b'\n');
    // the P4 matches these two lines by their first word: no prefix (#779)
    let mut raw = hw::RawUart;
    c6::write_id_line(&mut raw, &id, info.as_ref());
    match info {
        Some(b) => {
            c6::write_flash_diag(&mut raw, &b);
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
    // the memory-map record's two measured inputs (v3/docs/c6-memory.md)
    con.puts("c6 mem: sram_static ");
    con.dec((&raw const _stack_top as usize - SRAM_BASE) as u32);
    con.puts(" of 524288, cache_line ");
    con.dec(hw::cache_line_size());
    con.put(b'\n');
    xip_line(&mut con);
    // read back from the LEDC duty registers, not echoed from the request
    let (d, k) = <backlight::Ledc as lichen_c6_sdio::engine::Backlight>::level(&backlight::Ledc);
    con.puts("c6 backlight: display ");
    con.dec(u32::from(d));
    con.puts("% keyboard ");
    con.dec(u32::from(k));
    con.line("% (LEDC 25 kHz, GPIO15 and GPIO10)");
    // the SDIO slave: pins, registers, engine and the first buffers; IO ready last (#736)
    let sd =
        sdio::init(FW_ID, info.map_or(0, |b| b.t_entry_us ^ b.t_jump_us.rotate_left(11) ^ b.load_us.rotate_left(21)));
    // read back from the registers, not asserted: the host reads the same counters
    con.puts("c6 sdio: slave init, irq line ");
    con.dec(sdio::LINE);
    con.puts(" token ");
    con.dec(sd.token);
    con.puts(" of ");
    con.dec(lichen_c6_sdio::engine::RX_BUFS as u32);
    con.puts(" pkt_len ");
    con.dec(sd.pkt_len);
    con.puts(" apm ");
    con.hex32(sd.apm_was);
    con.puts(" -> ");
    con.hex32(sd.apm);
    con.put(b'\n');
    sched_start(&mut con)
}

/// What the diag line needs from the boot (kmain fills it before the threads start).
#[derive(Clone, Copy)]
struct Boot {
    cpu_mhz: u32,
    reset_reason: Option<u32>,
    flash: Option<(bool, u8)>,
    wd_resets: u32,
}
static mut BOOT: Boot = Boot { cpu_mhz: 0, reset_reason: None, flash: None, wd_resets: 0 };

unsafe extern "C" {
    /// link.ld: the end of the image, bss and the kernel stack (everything static in SRAM).
    static _stack_top: u8;
    /// link.ld: the flash-mapped (XIP) text and rodata.
    static _flash_text_start: u8;
    static _flash_text_end: u8;
    static _flash_rodata_start: u8;
    static _flash_rodata_end: u8;
}

/// `c6 xip: text <addr>+<B> rodata <addr>+<B>, ran from flash`. Printing it at all runs this code and reads these
/// strings through the cache (both are in the flash window), so the line is the bench's proof that XIP works.
fn xip_line(con: &mut Uart) {
    let span = |a: *const u8, b: *const u8| (a as u32, (b as usize - a as usize) as u32);
    let text = span(&raw const _flash_text_start, &raw const _flash_text_end);
    let rodata = span(&raw const _flash_rodata_start, &raw const _flash_rodata_end);
    con.puts("c6 xip: text ");
    con.hex32(text.0);
    con.put(b'+');
    con.dec(text.1);
    con.puts(" rodata ");
    con.hex32(rodata.0);
    con.put(b'+');
    con.dec(rodata.1);
    // the address of this very function: in the IROM half of the window when XIP is on
    con.puts(", this line runs at ");
    con.hex32(xip_line as fn(&mut Uart) as usize as u32);
    con.put(b'\n');
}
/// KERNEL_WINDOW's start (link.ld ORIGIN).
const SRAM_BASE: usize = 0x4080_0000;

/// A thread stack whose lowest `guard::GUARD` bytes are its PMP guard (#754): aligned to the guard so one NAPOT entry
/// covers them, and that much longer than the usable size so the threads keep the room they had.
#[repr(C, align(256))]
struct Stack<const W: usize>([u32; W]);
const _: () = assert!(core::mem::align_of::<Stack<1>>() == lichen_c6_sched::guard::GUARD as usize);
const GUARD_WORDS: usize = lichen_c6_sched::guard::GUARD as usize / 4;
const IDLE_WORDS: usize = 256 + GUARD_WORDS;
const HB_WORDS: usize = 1024 + GUARD_WORDS;
const LOAD_WORDS: usize = 256 + GUARD_WORDS;
const SDIO_WORDS: usize = 1024 + GUARD_WORDS;
static mut IDLE_STACK: Stack<IDLE_WORDS> = Stack([0; IDLE_WORDS]);
static mut HB_STACK: Stack<HB_WORDS> = Stack([0; HB_WORDS]);
static mut LOAD_STACK: Stack<LOAD_WORDS> = Stack([0; LOAD_WORDS]);
static mut SDIO_STACK: Stack<SDIO_WORDS> = Stack([0; SDIO_WORDS]);
static mut PING_STACK: Stack<LOAD_WORDS> = Stack([0; LOAD_WORDS]);
static mut PONG_STACK: Stack<LOAD_WORDS> = Stack([0; LOAD_WORDS]);
#[cfg(any(feature = "overflow", feature = "spi1"))]
static mut SMASH_STACK: Stack<LOAD_WORDS> = Stack([0; LOAD_WORDS]);

/// Bench build `spi1` (rev-735x M1): 200 ms after start this thread reads one SPI1 register, as a flash write or
/// erase would have to. Pass: `c6 FAULT spi1 access ... addr 0x60003014`, then a watchdog reset.
#[cfg(all(feature = "spi1", not(feature = "overflow")))]
fn smash() -> ! {
    threads::sleep_ms(200);
    // SPI_MEM_CLOCK_REG of SPI1: any SPI1 address would do; the PMP entry must fault the load
    // SAFETY: a read of a peripheral register, which the PMP turns into an access fault; it never returns data.
    let v = unsafe { core::ptr::read_volatile((lichen_c6_sched::guard::SPI1.0 + 0x14) as *const u32) };
    core::hint::black_box(v);
    loop {
        threads::sleep_ms(1000);
    }
}

/// Bench build `overflow` (#754): 200 ms after start this thread recurses with 64 B per frame until it runs into its
/// stack's guard. Pass: `c6 FAULT stack overflow thread=smash`, then a watchdog reset; never silent corruption.
#[cfg(feature = "overflow")]
fn smash() -> ! {
    #[inline(never)]
    fn deeper(n: u32) -> u32 {
        // a bound the compiler cannot see through: the recursion ends only at the guard
        if core::hint::black_box(n) == u32::MAX {
            return 0;
        }
        let mut buf = [0u32; 16];
        buf[(n % 16) as usize] = n;
        core::hint::black_box(&mut buf);
        buf[0].wrapping_add(deeper(n.wrapping_add(1))).wrapping_add(buf[15])
    }
    threads::sleep_ms(200);
    let n = deeper(0);
    core::hint::black_box(n);
    loop {
        threads::sleep_ms(1000);
    }
}

/// The wait-queue self-test (the primitive esp-radio's semaphores, queues and timers sit on): ping notifies pong's
/// queue every 100 ms and waits on its own with a 50 ms deadline; pong waits without one and answers. `IPC_SENT`,
/// `IPC_DONE` and `IPC_MISSED` go into the heartbeat line: done == sent and missed == 0 is the pass.
const Q_PING: u16 = 1;
const Q_PONG: u16 = 2;
/// The scheduler slot of the sdio thread, to label its stack high-water mark in the diag line.
static SDIO_SLOT: AtomicUsize = AtomicUsize::new(0);
static IPC_SENT: AtomicU32 = AtomicU32::new(0);
static IPC_DONE: AtomicU32 = AtomicU32::new(0);
static IPC_MISSED: AtomicU32 = AtomicU32::new(0);
static IPC_ANSWERED: AtomicU32 = AtomicU32::new(0);

fn ping() -> ! {
    loop {
        threads::sleep_ms(100);
        let n = IPC_SENT.fetch_add(1, Relaxed) + 1;
        threads::notify(Q_PONG);
        threads::wait(Q_PING, 50);
        // the deadline or a stray wake: count it only if pong has not answered this round
        if IPC_ANSWERED.load(Relaxed) == n {
            IPC_DONE.fetch_add(1, Relaxed);
        } else {
            IPC_MISSED.fetch_add(1, Relaxed);
        }
    }
}

fn pong() -> ! {
    loop {
        threads::wait(Q_PONG, 0);
        IPC_ANSWERED.store(IPC_SENT.load(Relaxed), Relaxed);
        threads::notify(Q_PING);
    }
}

/// # Safety
/// `p` is a static stack handed out once.
unsafe fn stack<const N: usize>(p: *mut Stack<N>) -> &'static mut [u32] {
    // SAFETY: as the caller promises: the only reference to that static, ever.
    unsafe { &mut (*p).0 }
}

/// Spawn the threads, arm the tick and MWDT0, and run them; without a working tick, the single-threaded loop.
fn sched_start(con: &mut Uart) -> ! {
    // SAFETY: before any thread runs, interrupts off; each static stack is handed out exactly once, here.
    let ok = unsafe {
        threads::spawn(stack(&raw mut IDLE_STACK), "idle", idle, None).is_some()
            && threads::spawn(stack(&raw mut LOAD_STACK), "load", load, Some(1)).is_some()
            && threads::spawn(stack(&raw mut HB_STACK), "hb", heartbeat, Some(3)).is_some()
            && threads::spawn(stack(&raw mut PING_STACK), "ping", ping, Some(2)).is_some()
            && threads::spawn(stack(&raw mut PONG_STACK), "pong", pong, Some(2)).is_some()
            && threads::spawn(stack(&raw mut SDIO_STACK), "sdio", sdio::thread, Some(4))
                .map(|t| SDIO_SLOT.store(t.0 as usize, Relaxed))
                .is_some()
    };
    #[cfg(any(feature = "overflow", feature = "spi1"))]
    // SAFETY: as above.
    let ok = ok && unsafe { threads::spawn(stack(&raw mut SMASH_STACK), "smash", smash, Some(2)).is_some() };
    // after every spawn (they fill the stacks, guards included), before the first thread runs
    // SAFETY: interrupts off, no thread started.
    let g = unsafe { threads::install_guards() };
    con.puts("c6 guards: pmpcfg as found ");
    for w in g.cfg_found {
        con.hex32(w);
        con.put(b' ');
    }
    match g.error {
        None => {
            con.dec(g.installed as u32);
            con.puts(" stacks guarded from pmp entry ");
            con.dec(g.first as u32);
            con.puts(", ");
            con.dec(lichen_c6_sched::guard::GUARD);
            con.puts(" B each, locked");
        }
        Some(e) => {
            con.puts("stack guards FAIL, none installed: ");
            con.puts(plan_error(e));
        }
    }
    match (g.spi1, g.spi1_error) {
        (Some(i), _) => {
            con.puts("; spi1 locked at pmp entry ");
            con.dec(i as u32);
        }
        (None, e) => {
            con.puts("; spi1 lock FAIL: ");
            con.puts(e.map_or("not planned", plan_error));
        }
    }
    con.put(b'\n');
    let t = tick::init();
    con.puts("c6 sched: tick ");
    con.dec(tick::HZ);
    con.puts(" Hz line ");
    con.dec(tick::LINE);
    con.puts(" mie ");
    con.hex32(t.mie);
    con.puts("->");
    con.hex32(t.mie_after);
    con.puts(" plic_en ");
    con.hex32(t.plic_enable);
    con.puts(" thresh ");
    con.dec(t.plic_thresh);
    con.puts(if t.raw_seen { " raw" } else { " no-raw" });
    con.line(if t.pending_seen { " pending ok" } else { " NOT pending" });
    if !ok || !t.pending_seen || t.mie_after & (1 << tick::LINE) == 0 {
        tick::stop();
        con.line("c6 sched: FAIL, staying single-threaded (no preemption, no MWDT0)");
        poll_loop(con)
    }
    con.puts("c6 sched: threads idle/0 load/1 ping/2 pong/2 hb/3 sdio/4, slice ");
    con.dec(lichen_c6_sched::SLICE_TICKS);
    con.puts(" ms, mwdt0 ");
    con.dec(lichen_c6_sched::wdt::MWDT0_TIMEOUT_MS);
    con.puts(" ms and rwdt 1000 ms from the first tick");
    if cfg!(feature = "overflow") {
        con.puts(", OVERFLOW build: expect c6 FAULT stack overflow thread=smash at about 200 ms");
    }
    if cfg!(feature = "spi1") {
        con.puts(", SPI1 build: expect c6 FAULT spi1 access ... addr 0x60003014 at about 200 ms");
    }
    con.line(if cfg!(feature = "starve") {
        ", STARVE build: expect an MWDT0 reset about 7 s from now, rst=7"
    } else {
        ""
    });
    // SAFETY: all threads spawned, the tick armed; this stack becomes the kernel's trap stack.
    unsafe { threads::start() }
}

fn plan_error(e: lichen_c6_sched::guard::PlanError) -> &'static str {
    use lichen_c6_sched::guard::PlanError;
    match e {
        PlanError::Layout(_) => "a stack is not guard-aligned",
        PlanError::Overlap(_) => "stacks overlap",
        PlanError::Entries => "no free pmp entries",
        PlanError::Shadowed(_) => "an active pmp entry below covers it",
        PlanError::Region => "the region is not napot",
    }
}

/// The first increment's loop: feed the RWDT, a line every 10 s.
fn poll_loop(con: &mut Uart) -> ! {
    let mut next = 10u64;
    loop {
        hw::rwdt_feed();
        let s = hw::systimer() / 16_000_000;
        if s >= next {
            if next == 10 {
                hw::boot_record_clear();
            }
            con.puts("c6 up s=");
            con.dec(s as u32);
            con.put(b'\n');
            next = s + 10;
        }
    }
}

fn idle() -> ! {
    loop {
        threads::idle_mark();
        // SAFETY: wfi has no memory effect; the tick wakes it.
        unsafe { core::arch::asm!("wfi") };
    }
}

/// 30 ms busy (SYSTIMER spin, preemptible), 70 ms asleep: the heartbeat preempts it, idle gets the rest. With
/// `starve` it never sleeps, so idle never runs and MWDT0 must reset the chip.
fn load() -> ! {
    loop {
        let t0 = hw::systimer();
        while hw::systimer().wrapping_sub(t0) < 30 * 16_000 {}
        if !cfg!(feature = "starve") {
            threads::sleep_ms(70);
        }
    }
}

/// Once at start (`c6 sched: running`), then every 10 s the diag line (lichen_c6_diag, directive §7) and the
/// wait-queue self-test's `c6 ipc done=.. sent=.. miss=..`.
fn heartbeat() -> ! {
    // within milliseconds of start: the vector, the first switch, a sleep and its wake all worked
    threads::sleep_ms(5);
    let (_, _, ticks, _, _) = threads::snapshot();
    threads::irq_off(|| {
        let mut con = Uart;
        con.puts("c6 sched: running, first wake at tick ");
        con.dec(ticks as u32);
        con.put(b'\n');
    });
    let mut first = true;
    loop {
        threads::sleep_ms(10_000);
        if core::mem::take(&mut first) {
            hw::boot_record_clear(); // 10 s healthy: the stage's watchdog-reset count starts over
        }
        let (st, watch, ticks, stray, unused) = threads::snapshot();
        // SAFETY: BOOT was written before the threads started and is only read since.
        let boot = unsafe { core::ptr::read(&raw const BOOT) };
        let mut stack_free = [0u32; lichen_c6_sched::MAX_THREADS];
        let mut n = 0;
        for u in unused.iter().flatten() {
            stack_free[n] = *u as u32;
            n += 1;
        }
        let (mut tail, mut tail_n) = sdio::diag_tail();
        const _: () =
            assert!(lichen_c6_sdio::engine::DIAG_FIELDS + 2 <= lichen_c6_diag::TAIL_MAX, "the diag tail is full");
        // the SDIO thread's own free stack (stack_free lists the slots in spawn order), and whether SPI1 is locked
        let extra = [
            ("sd_stack", unused.get(SDIO_SLOT.load(Relaxed)).copied().flatten().unwrap_or(0) as u32),
            ("spi1_lock", u32::from(threads::spi1_locked())),
        ];
        for e in extra {
            if let Some(slot) = tail.get_mut(tail_n) {
                *slot = e;
                tail_n += 1;
            }
        }
        let snap = lichen_c6_diag::Snapshot {
            uptime_s: (ticks / tick::HZ as u64) as u32,
            fw_id: FW_ID,
            reset_reason: boot.reset_reason,
            cpu_mhz: boot.cpu_mhz,
            load_permille: st.load_permille(),
            flash: boot.flash,
            // the address of a linker symbol, never dereferenced
            sram_static: (&raw const _stack_top as usize - SRAM_BASE) as u32,
            switches: st.switches,
            preemptions: st.preemptions,
            wdt_miss: watch.missed,
            wd_resets: boot.wd_resets,
            stray,
            heap: None,
            stack_free: &stack_free[..n],
            guards: Some(threads::guards()),
            tail: &tail[..tail_n],
        };
        // formatted first, written with interrupts on (rev-735-r2 L1): a full line is ~17 ms at 115200, and masking
        // the tick that long lost ~17 ticks every 10 s. The heartbeat is the only thread that prints, so the bytes
        // cannot interleave with another line.
        let mut line =
            lichen_c6_diag::Line::<{ lichen_c6_diag::max_len(lichen_c6_sched::MAX_THREADS) + 256 }>::default();
        lichen_c6_diag::write_line(&mut line, &snap);
        // the link's diag channel carries exactly this line (without its newline), the SDIO counters at its tail
        sdio::publish(line.bytes().strip_suffix(b"\n").unwrap_or(line.bytes()));
        line.puts("c6 ipc done=");
        line.dec(IPC_DONE.load(Relaxed));
        line.puts(" sent=");
        line.dec(IPC_SENT.load(Relaxed));
        line.puts(" miss=");
        line.dec(IPC_MISSED.load(Relaxed));
        line.put(b'\n');
        let mut con = Uart;
        for &c in line.bytes() {
            con.put(c);
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // SAFETY: masks interrupts for good: the tick stops feeding the watchdogs and the chip resets.
    unsafe { core::arch::asm!("csrci mstatus, 8", options(nomem, nostack)) };
    let mut con = Uart;
    con.line("\nc6 PANIC");
    loop {
        // SAFETY: wfi has no memory effect.
        unsafe { core::arch::asm!("wfi") };
    }
}
