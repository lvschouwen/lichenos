//! The kernel console. `Console` writes log records: every record gets the `[<s>.<us>] <cpu> ` prefix of
//! `boot_core::logstamp` (#779), taken when its first byte is written, per hart (a hart's stamps never go backwards).
//! `Raw` writes replies to the diagnostic console and the bench (`tag key=value`, `ok`, `err reason=...`): those are
//! parsed as they are and stay byte-identical. No allocation and no lock; the prefix is handed to the UART byte by byte, never held whole.
use boot_core::logstamp::{emit, Cpu, Stamper};

/// One line-start state per hart: both print, and a record of one hart must not be taken for the other's line start.
static STAMPS: [Stamper; 2] = [Stamper::new(), Stamper::new()];

#[cfg(feature = "esp32p4")]
fn hart() -> usize {
    crate::smp::hartid().min(1)
}
#[cfg(not(feature = "esp32p4"))]
fn hart() -> usize {
    0
}

/// Microseconds since the chip reset (the SYSTIMER/mtime timeline of `timebase::log_us`); QEMU's mtime since start.
#[cfg(feature = "esp32p4")]
pub fn log_us() -> u64 {
    crate::timebase::log_us()
}
#[cfg(not(feature = "esp32p4"))]
pub fn log_us() -> u64 {
    crate::platform::now_us()
}

/// The prefix of a record starting now on this hart, as bytes handed to `out` one at a time.
pub fn prefix(out: impl FnMut(u8)) {
    emit(log_us(), Cpu::P4(hart() as u8), out);
}

/// Log records: stamped at each line start.
pub struct Console;
impl core::fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let stamper = &STAMPS[hart()];
        for b in s.bytes() {
            if stamper.begin(b) {
                prefix(put);
            }
            put(b);
        }
        Ok(())
    }
}

fn put(b: u8) {
    if b == b'\n' {
        crate::platform::putc(b'\r');
    }
    crate::platform::putc(b);
}

/// Replies: the bytes as given, no prefix.
#[allow(dead_code)] // the profiles without the diagnostic console or a dev command set have no reply writer
pub struct Raw;
impl core::fmt::Write for Raw {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        s.bytes().for_each(put);
        Ok(())
    }
}
#[macro_export]
macro_rules! kprint {
    ($($a:tt)*) => {{ let _ = core::fmt::Write::write_fmt(&mut $crate::console::Console, format_args!($($a)*)); }};
}
#[macro_export]
macro_rules! kprintln {
    ($($a:tt)*) => {{ $crate::kprint!($($a)*); $crate::kprint!("\n"); }};
}
/// A reply line (`tag key=value`, `ok`, `err reason=...`): raw, never stamped.
#[macro_export]
macro_rules! kreply {
    ($($a:tt)*) => {{ let _ = core::fmt::Write::write_fmt(&mut $crate::console::Raw, format_args!($($a)*)); }};
}
#[macro_export]
macro_rules! kreplyln {
    ($($a:tt)*) => {{ $crate::kreply!($($a)*); $crate::kreply!("\n"); }};
}
/// One bench protocol line: `CHECK <id> <PASS|FAIL|INFO> <detail>` (see lichen_kcore::check).
#[macro_export]
macro_rules! kcheck {
    ($id:expr, $v:expr, $($a:tt)*) => {{
        let _ = lichen_kcore::check::write_check(&mut $crate::console::Console, $id, $v, format_args!($($a)*));
    }};
}
