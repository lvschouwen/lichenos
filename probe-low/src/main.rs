//! #740 step 1: does the P4 ROM leave 0x4FF00000..0x4FF10000 alone? The mode is baked in at build time (build.rs):
//! - load: the ROM download mode loads a pattern over the whole range; every 4 KB page is read back (a word the ROM
//!   changed is a FAIL), then written inverted and back (the RAM itself works). The pattern is left in place.
//! - arm: writes the pattern at run time and reads it back (nothing loaded below 0x4FF10000).
//! - verify: reads the range only and reports per page how much of the pattern survived since the last arm or load
//!   run: a reset, the ROM boot, the flashed stage and kernel and the ROM download mode all ran in between. Survival
//!   is INFO: SRAM keeps its contents across a reset in practice, not by contract.
//!
//! Every line is `CHECK low.<id> <PASS|FAIL|INFO> ...`; the image ends with `END ok` (load-ram stops there) and parks.
#![no_std]
#![no_main]

use core::arch::global_asm;
use core::fmt::Write;
use core::ptr::{read_volatile, write_volatile};

global_asm!(include_str!("boot.S"));

const UART0: usize = 0x500C_A000; // DR_REG_UART0_BASE (hw_ver1 reg_base.h)
const UART_STATUS: usize = UART0 + 0x1C; // TXFIFO_CNT in [23:16]
const LOW: u32 = 0x4FF0_0000;
const WORDS: usize = 0x1_0000 / 4;
const PAGE_WORDS: usize = 0x1000 / 4;
const MODE: &str = env!("LICHEN_PROBE_LOW_MODE");

/// The word expected at `addr`: address-dependent, so a block the ROM copied or shifted shows up too.
const fn pat(addr: u32) -> u32 {
    let x = addr.wrapping_mul(0x9E37_79B9) ^ 0x740A_740A;
    x ^ (x >> 15)
}

#[cfg(low_load)]
const fn pattern() -> [u32; WORDS] {
    let mut a = [0u32; WORDS];
    let mut i = 0;
    while i < WORDS {
        a[i] = pat(LOW + 4 * i as u32);
        i += 1;
    }
    a
}

/// What the ROM loads (link.ld puts `.lowpat` at exactly 0x4FF00000..0x4FF10000).
#[cfg(low_load)]
#[used]
#[unsafe(link_section = ".lowpat")]
static LOWPAT: [u32; WORDS] = pattern();

struct Con;
impl Write for Con {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                put(b'\r');
            }
            put(b);
        }
        Ok(())
    }
}
fn fifo() -> u32 {
    // SAFETY: UART0 status register, a read without side effects.
    (unsafe { read_volatile(UART_STATUS as *const u32) } >> 16) & 0xFF
}
fn put(b: u8) {
    while fifo() >= 120 {}
    // SAFETY: UART0 TX FIFO; the ROM configured UART0 for download mode.
    unsafe { write_volatile(UART0 as *mut u32, b as u32) };
}
macro_rules! pl {
    ($($a:tt)*) => {{ let _ = writeln!(Con, $($a)*); }};
}

fn word(i: usize) -> *mut u32 {
    (LOW as usize + 4 * i) as *mut u32
}
fn rd(i: usize) -> u32 {
    // SAFETY: inside 0x4FF00000..0x4FF10000, internal SRAM this probe owns (nothing else runs).
    unsafe { read_volatile(word(i)) }
}
fn wr(i: usize, v: u32) {
    // SAFETY: as rd.
    unsafe { write_volatile(word(i), v) }
}
fn want(i: usize) -> u32 {
    pat(LOW + 4 * i as u32)
}

/// One 4 KB page: (bad words, first bad index).
fn scan(page: usize) -> (usize, Option<usize>) {
    let (mut bad, mut first) = (0, None);
    for i in page * PAGE_WORDS..(page + 1) * PAGE_WORDS {
        if rd(i) != want(i) {
            bad += 1;
            first = first.or(Some(i));
        }
    }
    (bad, first)
}

/// One line per page, a damaged page reported as `on_bad`; returns the total of bad words.
fn report_pages(on_bad: &str) -> usize {
    let ok = if on_bad == "FAIL" { "PASS" } else { "INFO" };
    let mut total = 0;
    for p in 0..WORDS / PAGE_WORDS {
        let (bad, first) = scan(p);
        total += bad;
        let base = LOW as usize + p * 0x1000;
        match first {
            None => pl!("CHECK low.p{p:02} {ok} page={base:#x} bad=0"),
            Some(f) => pl!(
                "CHECK low.p{p:02} {on_bad} page={base:#x} bad={bad} first={:#x} got={:#010x} want={:#010x}",
                LOW as usize + 4 * f,
                rd(f),
                want(f)
            ),
        }
    }
    total
}

/// Writes `f(i)` to every word and reads it back: the count of words that did not hold.
fn write_check(f: impl Fn(usize) -> u32) -> usize {
    (0..WORDS).for_each(|i| wr(i, f(i)));
    (0..WORDS).filter(|&i| rd(i) != f(i)).count()
}

fn verdict(bad: usize) -> &'static str {
    if bad == 0 {
        "PASS"
    } else {
        "FAIL"
    }
}

#[unsafe(no_mangle)]
extern "C" fn pmain() -> ! {
    pl!("probe-low #740 mode={MODE} range={LOW:#x}..{:#x}", LOW as usize + 4 * WORDS);
    match MODE {
        "load" => {
            let bad = report_pages("FAIL");
            pl!("CHECK low.load {} bad_words={bad} of {WORDS}", verdict(bad));
            let flip = write_check(|i| !want(i));
            let back = write_check(want);
            pl!("CHECK low.rw {} inverted_bad={flip} restored_bad={back}", verdict(flip + back));
        }
        "arm" => {
            let bad = write_check(want);
            pl!("CHECK low.arm {} bad_words={bad} of {WORDS}", verdict(bad));
        }
        _ => {
            let bad = report_pages("INFO");
            pl!("CHECK low.survive INFO bad_words={bad} of {WORDS}");
        }
    }
    pl!("END ok");
    park()
}

fn park() -> ! {
    while fifo() != 0 {}
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(i: &core::panic::PanicInfo) -> ! {
    pl!("probe-low: PANIC {i}");
    pl!("END panic");
    park()
}

#[unsafe(no_mangle)]
extern "C" fn ptrap() -> ! {
    let (c, e, t): (usize, usize, usize);
    // SAFETY: reads of M-mode trap CSRs.
    unsafe {
        core::arch::asm!("csrr {}, mcause", "csrr {}, mepc", "csrr {}, mtval", out(reg) c, out(reg) e, out(reg) t)
    };
    pl!("probe-low: TRAP mcause={c:#x} mepc={e:#x} mtval={t:#x}");
    pl!("END trap");
    park()
}
