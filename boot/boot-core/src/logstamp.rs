//! The printk-style record prefix (#779): `[<s>.<us>] <cpu> ` before every human-readable log record, taken when the
//! record starts. No `core::fmt` (the stage has to fit 24 KB), no heap, no lock; the prefix is built in a caller's
//! stack buffer of `PREFIX_MAX` bytes. The stage, the P4 kernel and the C6 kernel share this one formatter.
//!
//! ```text
//! [     0.004512] p4.0 stage: ...
//! [    12.345678] p4.1 sched: ...
//! [     3.210004] c6   link: up
//! ```
//!
//! Seconds are right-aligned in a field of at least 6 columns that grows (never truncates), so a u64 microsecond count
//! always prints whole. Parsers strip the prefix with `strip`: anchored at the line start and applied once, never a
//! substring search (a record's text could carry bracketed text of its own).

/// The longest prefix: `[`, 14 digits of seconds (u64::MAX us), `.`, 6 digits, `] `, a 4 column cpu, a space. The
/// prefix is never held whole: `emit` hands the bytes to the console one at a time, so a record's stack cost is a few
/// words, and `write_prefix` (a buffer of this size) is for tests and tools.
pub const PREFIX_MAX: usize = 32;

/// Who stamped the record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cpu {
    /// The P4, by hart (0 or 1; any other value prints as `?`).
    P4(u8),
    /// The C6 (one hart, its own clock domain).
    C6,
}

/// `v` in decimal, right-aligned in `width` columns with `pad` on the left, growing past `width` (never truncating).
/// Out of line and u32 only: the 24 KB stage calls it twice per prefix and has no bytes for a 64-bit division.
#[inline(never)]
fn put_padded<F: FnMut(u8)>(put: &mut F, mut v: u32, width: usize, pad: u8) {
    let mut digits = [0u8; 10];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for _ in (digits.len() - i)..width {
        put(pad);
    }
    for &d in &digits[i..] {
        put(d);
    }
}

/// The part after the seconds: `.` six fraction digits `] ` cpu ` `.
fn tail<F: FnMut(u8)>(put: &mut F, frac: u32, cpu: Cpu) {
    put(b'.');
    put_padded(put, frac, 6, b'0');
    put(b']');
    put(b' ');
    let name: [u8; 4] = match cpu {
        Cpu::P4(h) => [b'p', b'4', b'.', if h < 2 { b'0' + h } else { b'?' }],
        Cpu::C6 => *b"c6  ",
    };
    for b in name {
        put(b);
    }
    put(b' ');
}

/// The prefix for `secs` whole seconds and `frac` microseconds, all u32 (the stage's: it lives seconds, so its
/// microsecond clock is a u32 split with `us / 1_000_000` and `us % 1_000_000`), handed to `put` byte by byte.
pub fn emit_u32<F: FnMut(u8)>(secs: u32, frac: u32, cpu: Cpu, mut put: F) {
    put(b'[');
    put_padded(&mut put, secs, 6, b' ');
    tail(&mut put, frac, cpu);
}

/// The 24 KB stage's prefix for `secs` and `frac` microseconds (hart 0): the same bytes as `emit_u32(.., Cpu::P4(0), ..)`,
/// written through the console's own `dec` so the stage carries one decimal routine, not two (#784: 128 B). `con.put`
/// must not stamp a byte of its own prefix (the stage's `Stamper` has marked the line started by then).
pub fn emit_stage<C: crate::console::Console>(con: &mut C, secs: u32, frac: u32) {
    // the columns `put_padded` fills: the seconds are at least 6 wide (spaces), the fraction exactly 6 (zeros)
    fn pad<C: crate::console::Console>(con: &mut C, v: u32, fill: u8) {
        let mut w = 100_000;
        while w > 1 && v < w {
            con.put(fill);
            w /= 10;
        }
    }
    con.put(b'[');
    pad(con, secs, b' ');
    con.dec(secs);
    con.put(b'.');
    pad(con, frac, b'0');
    con.dec(frac);
    con.puts("] p4.0 ");
}

/// The prefix for `us` microseconds of uptime, handed to `put` byte by byte.
pub fn emit<F: FnMut(u8)>(us: u64, cpu: Cpu, mut put: F) {
    let secs = us / 1_000_000;
    let frac = (us % 1_000_000) as u32;
    if let Ok(secs) = u32::try_from(secs) {
        return emit_u32(secs, frac, cpu, put);
    }
    // beyond 136 years of uptime: the seconds do not fit a u32, so they are spelled out in u64
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut s = secs;
    while s != 0 {
        i -= 1;
        digits[i] = b'0' + (s % 10) as u8;
        s /= 10;
    }
    put(b'[');
    for &d in &digits[i..] {
        put(d);
    }
    tail(&mut put, frac, cpu);
}

/// `emit` into a buffer; returns the length.
pub fn write_prefix(us: u64, cpu: Cpu, out: &mut [u8; PREFIX_MAX]) -> usize {
    let mut n = 0;
    emit(us, cpu, |b| {
        if let Some(slot) = out.get_mut(n) {
            *slot = b;
            n += 1;
        }
    });
    n
}

/// `line` without its leading prefix, if it starts with one; `line` itself otherwise. Strict: the shape must be
/// exactly what `write_prefix` writes (optional leading spaces in the seconds, six fraction digits, a known cpu).
pub fn strip(line: &str) -> &str {
    let b = line.as_bytes();
    if b.first() != Some(&b'[') {
        return line;
    }
    let mut i = 1;
    while b.get(i) == Some(&b' ') {
        i += 1;
    }
    let s0 = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == s0 || b.get(i) != Some(&b'.') {
        return line;
    }
    i += 1;
    let f0 = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i - f0 != 6 || b.get(i..i + 2) != Some(b"] ") {
        return line;
    }
    let rest = &line[i + 2..];
    for cpu in ["p4.0", "p4.1", "c6"] {
        if let Some(after) = rest.strip_prefix(cpu) {
            let trimmed = after.trim_start_matches(' ');
            if trimmed.len() < after.len() {
                return trimmed;
            }
        }
    }
    line
}

/// Line-start state for a console that stamps: tells `Stamper::begin` whether the next byte opens a record.
/// An empty line (`\n`, `\r`) never gets a prefix, so a blank line stays blank.
pub struct Stamper {
    /// True between a record's first byte and its newline. A static zero-initialised value means "at a line start".
    mid: core::sync::atomic::AtomicBool,
}

impl Stamper {
    pub const fn new() -> Self {
        Self { mid: core::sync::atomic::AtomicBool::new(false) }
    }

    /// Call for every byte about to go out. Returns true when a prefix must be written first (this byte opens a
    /// record); the state moves on either way.
    pub fn begin(&self, b: u8) -> bool {
        use core::sync::atomic::Ordering::Relaxed;
        let was_mid = self.mid.load(Relaxed);
        let opens = !was_mid && b != b'\n' && b != b'\r';
        let mid = if b == b'\n' { false } else { was_mid || opens };
        self.mid.store(mid, Relaxed);
        opens
    }
}

impl Default for Stamper {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;

    fn p(us: u64, cpu: Cpu) -> String {
        let mut b = [0u8; PREFIX_MAX];
        let n = write_prefix(us, cpu, &mut b);
        String::from_utf8(b[..n].to_vec()).unwrap()
    }

    struct Buf(String);
    impl crate::console::Console for Buf {
        fn put(&mut self, b: u8) {
            self.0.push(b as char);
        }
    }

    /// The stage's stamp as the stage printed it before #784 (golden lines: width, padding, separators, the `p4.0` tag).
    /// #784 L5: the contract `emit_stage` relies on, against the real `Stamper`: the console stamps from `put`, the stamp
    /// is written through that same `put`, and a record gets its prefix exactly once (the re-entered `put` finds the
    /// line already started).
    #[test]
    fn a_stamping_console_prefixes_each_record_once() {
        struct Stamped {
            out: String,
            stamper: Stamper,
            stamps: usize,
        }
        impl crate::console::Console for Stamped {
            fn put(&mut self, b: u8) {
                if self.stamper.begin(b) {
                    self.stamps += 1;
                    emit_stage(self, 12, 345_678);
                }
                self.out.push(b as char);
            }
        }
        let mut c = Stamped { out: String::new(), stamper: Stamper::new(), stamps: 0 };
        crate::console::Console::puts(&mut c, "hello 123\n\nworld\n");
        crate::console::Console::dec(&mut c, 7);
        crate::console::Console::line(&mut c, " x");
        assert_eq!(c.stamps, 3, "{}", c.out); // hello, world, the dec line; the blank line stays blank
        assert_eq!(c.out, "[    12.345678] p4.0 hello 123\n\n[    12.345678] p4.0 world\n[    12.345678] p4.0 7 x\n");
    }

    #[test]
    fn the_stage_prefix_golden_lines() {
        for (secs, frac, want) in [
            (0, 0, "[     0.000000] p4.0 "),
            (0, 4_512, "[     0.004512] p4.0 "),
            (12, 345_678, "[    12.345678] p4.0 "),
            (99_999, 999_999, "[ 99999.999999] p4.0 "),
            (100_000, 1, "[100000.000001] p4.0 "),
            (1_234_567, 10, "[1234567.000010] p4.0 "),
        ] {
            let mut b = Buf(String::new());
            emit_stage(&mut b, secs, frac);
            assert_eq!(b.0, want);
        }
    }

    #[test]
    fn the_stage_prefix_is_the_kernel_prefix() {
        // every digit-count boundary of both fields, and a sweep
        let mut vals = std::vec![0u32, 1, 9, 10, 11, 99, 100, 101, 999, 1_000, 9_999, 10_000, 99_999, 100_000, 999_999];
        vals.extend((0..2000u32).map(|i| i.wrapping_mul(2_654_435_761) % 1_000_000));
        let secs_extra = [1_000_000u32, 4_294_967_295, 71 * 60];
        for &f in &vals {
            for &s in vals.iter().chain(secs_extra.iter()) {
                let mut want = [0u8; PREFIX_MAX];
                let mut n = 0;
                emit_u32(s, f, Cpu::P4(0), |b| {
                    want[n] = b;
                    n += 1;
                });
                let mut got = Buf(String::new());
                emit_stage(&mut got, s, f);
                assert_eq!(got.0.as_bytes(), &want[..n], "secs {s} frac {f}");
            }
        }
    }

    #[test]
    fn zero_and_sub_second() {
        assert_eq!(p(0, Cpu::P4(0)), "[     0.000000] p4.0 ");
        assert_eq!(p(4_512, Cpu::P4(0)), "[     0.004512] p4.0 ");
        assert_eq!(p(999_999, Cpu::P4(1)), "[     0.999999] p4.1 ");
    }

    #[test]
    fn seconds_grow_never_truncate() {
        assert_eq!(p(12_345_678, Cpu::P4(1)), "[    12.345678] p4.1 ");
        assert_eq!(p(999_999_999_999, Cpu::C6), "[999999.999999] c6   ");
        assert_eq!(p(1_000_000_000_000, Cpu::C6), "[1000000.000000] c6   ");
    }

    #[test]
    fn u64_max_fits_the_buffer() {
        let s = p(u64::MAX, Cpu::P4(0));
        assert_eq!(s, "[18446744073709.551615] p4.0 ");
        assert!(s.len() <= PREFIX_MAX);
    }

    #[test]
    fn the_u32_emitter_prints_what_the_u64_one_does() {
        for us in [0u32, 1, 4_512, 999_999, 1_000_000, 12_345_678, 4_294_967_295] {
            let (mut a, mut b) = (std::vec::Vec::new(), std::vec::Vec::new());
            emit(u64::from(us), Cpu::P4(1), |c| a.push(c));
            emit_u32(us / 1_000_000, us % 1_000_000, Cpu::P4(1), |c| b.push(c));
            assert_eq!(a, b, "{us}");
        }
    }

    #[test]
    fn cpu_ids() {
        assert_eq!(p(3_210_004, Cpu::C6), "[     3.210004] c6   ");
        assert_eq!(p(0, Cpu::P4(7)), "[     0.000000] p4.? ");
    }

    #[test]
    fn strip_round_trips_every_shape() {
        for us in [0u64, 1, 4_512, 999_999, 1_000_000, 12_345_678, 99_999_999_999_999, u64::MAX] {
            for cpu in [Cpu::P4(0), Cpu::P4(1), Cpu::C6] {
                let line = std::format!("{}CHECK a PASS x", p(us, cpu));
                assert_eq!(strip(&line), "CHECK a PASS x", "{line}");
            }
        }
    }

    #[test]
    fn strip_leaves_everything_else_alone() {
        for l in [
            "CHECK a PASS x",
            "[c1 app] hello",
            "[ 1.5] p4.0 x",
            "[     0.004512] p4.2 x",
            "[     0.004512]p4.0 x",
            "[     0.004512] p4.0x",
            "[0.0000001] p4.0 x",
            "x [     0.004512] p4.0 CHECK",
            "",
            "[",
        ] {
            assert_eq!(strip(l), l);
        }
        // applied once: a second prefix is the record's own text
        assert_eq!(strip("[     0.000001] p4.0 [     0.000002] p4.0 x"), "[     0.000002] p4.0 x");
    }

    #[test]
    fn stamper_opens_each_record_but_not_blank_lines() {
        let s = Stamper::new();
        let mut opened = std::vec::Vec::new();
        for &b in b"ab\n\ncd\r\nef" {
            opened.push(s.begin(b));
        }
        let want = [true, false, false, false, true, false, false, false, true, false];
        assert_eq!(opened, want);
    }
}
