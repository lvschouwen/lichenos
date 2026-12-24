//! The noise source capture for SP 800-90B (#845, the `rng-dump` bench image only): the console words, the text lines the
//! codes leave the badge in, and the record that carries a run of restarts across its resets. Pure, so the format is
//! host-tested; `kernel/src/prod/entropydrv/rng_dump/capture.rs` reads the codes and prints. The host's end of the format is
//! `tools/rng_capture.py`; its test and the one below pin the same two lines. No other image calls this module.
//!
//! Words: `rng capture`, `rng lines <first> <last>`, `rng restarts [<starts>]`, `rng probe`, `rng stop`.
//!
//! Lines (each after `rngdump `, `<crc>` = CRC-32 as zlib, eight hex digits, over the text before its space):
//! - `n <line> <codes> <crc>`: codes `line * PER_LINE` and up of the one long capture;
//! - `s <start> <part> <codes> <crc>`: codes `part * PER_LINE` and up of the first `START_CODES` of start `start` (from 1).
//!
//! A code is one hex digit: its distance from `FIRST`. The 12-10 captures held seven codes, 0xF8..0xFE; fifteen fit, with
//! room on both sides. Any other code is `f` and its four hex digits, so none is lost: it only makes the line longer.
use crate::c6rom::crc32;

/// Codes of the long capture: what SP 800-90B section 3.1.1 asks, consecutive.
pub const CODES: usize = 1_000_000;
/// Codes of one start, and the starts the restart test (3.1.4) takes.
pub const START_CODES: usize = 1_000;
pub const STARTS: u32 = 1_000;
/// Starts of a run that names no number: some to spare, because the rows of a start that is gone cannot be asked for again.
pub const STARTS_DEFAULT: u32 = 1_020;
const STARTS_MAX: u32 = 9_999;
pub const PER_LINE: usize = 100;
pub const LINES: u32 = (CODES / PER_LINE) as u32;
/// The code of digit 0; digits 0..=14 are codes, 15 is the escape.
pub const FIRST: u16 = 0xF4;
const ESCAPE: u16 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    Capture,
    /// Lines `first..=last` of the capture in memory.
    Lines(u32, u32),
    /// Reset this many times, each start printing its first codes.
    Restarts(u32),
    /// Reset once and run the older probe of #773 (it starts with the source still off).
    Probe,
    /// End what runs, a run of restarts too, and behave like prod.
    Stop,
}

/// Whether `line` is ours (well formed or not): this image's console answers it, everything else goes to the #660 one.
pub fn is_rng(line: &str) -> bool {
    line.split(' ').next() == Some("rng")
}

fn num(s: &str) -> Result<u32, &'static str> {
    match s.bytes().all(|b| b.is_ascii_digit()) {
        true => s.parse().map_err(|_| "bad_number"),
        false => Err("bad_number"),
    }
}

/// The word in `line`, or the reason the console prints.
pub fn parse(line: &str) -> Result<Word, &'static str> {
    let mut it = line.split(' ').skip(1);
    let word = match (it.next(), it.next(), it.next()) {
        (Some("capture"), None, _) => Word::Capture,
        (Some("probe"), None, _) => Word::Probe,
        (Some("stop"), None, _) => Word::Stop,
        (Some("restarts"), None, _) => Word::Restarts(STARTS_DEFAULT),
        (Some("restarts"), Some(n), None) => Word::Restarts(num(n)?),
        (Some("lines"), Some(a), Some(b)) => Word::Lines(num(a)?, num(b)?),
        _ => return Err("bad_word"),
    };
    let ok = match word {
        Word::Lines(a, b) => a <= b && b < LINES,
        Word::Restarts(n) => (1..=STARTS_MAX).contains(&n),
        _ => true,
    };
    if ok && it.next().is_none() {
        Ok(word)
    } else {
        Err("bad_range")
    }
}

/// Which codes a line holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Capture { line: u32 },
    Start { start: u32, part: u32 },
}

/// Room for the longest line: every code an escape.
pub const LINE_MAX: usize = 32 + 5 * PER_LINE + 9;

/// Text built by hand: `core::fmt` would put a pointer to this module, which is cold code, in the kernel's resident data.
struct Text<'a> {
    buf: &'a mut [u8; LINE_MAX],
    len: usize,
}

impl Text<'_> {
    fn put(&mut self, s: &[u8]) {
        for &b in s {
            if let Some(slot) = self.buf.get_mut(self.len) {
                *slot = b;
                self.len += 1;
            }
        }
    }

    fn hex(&mut self, v: u32, digits: u32) {
        for i in (0..digits).rev() {
            self.put(&[b"0123456789abcdef"[(v >> (4 * i)) as usize & 15]]);
        }
    }

    fn number(&mut self, v: u32) {
        if v >= 10 {
            self.number(v / 10);
        }
        self.put(&[b'0' + (v % 10) as u8]);
    }
}

/// The line of up to `PER_LINE` codes, without its newline.
pub fn line<'a>(row: Row, codes: &[u16], buf: &'a mut [u8; LINE_MAX]) -> &'a str {
    let mut t = Text { buf, len: 0 };
    t.put(b"rngdump ");
    let summed = t.len;
    let (kind, first, second) = match row {
        Row::Capture { line } => (b"n ", line, None),
        Row::Start { start, part } => (b"s ", start, Some(part)),
    };
    t.put(kind);
    for n in [Some(first), second].into_iter().flatten() {
        t.number(n);
        t.put(b" ");
    }
    for &c in codes.iter().take(PER_LINE) {
        match c.wrapping_sub(FIRST) {
            d if d < ESCAPE => t.hex(d as u32, 1),
            _ => {
                t.put(b"f");
                t.hex(c as u32, 4);
            }
        }
    }
    let crc = crc32(0, &t.buf[summed..t.len]);
    t.put(b" ");
    t.hex(crc, 8);
    let Text { buf, len } = t;
    // ASCII only, by the lines above
    core::str::from_utf8(&buf[..len]).unwrap_or("")
}

/// What the next boot does instead of waiting for a word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Print the rows of start `next`, then reset, until `last` is done.
    Restarts {
        next: u32,
        last: u32,
    },
    Probe,
}

const MAGIC: u32 = 0x524E_4738;

impl Plan {
    /// The words that outlive a reset, the check last.
    pub const fn encode(self) -> [u32; 4] {
        let (next, last) = match self {
            Plan::Restarts { next, last } => (next, last),
            Plan::Probe => (0, 0),
        };
        [MAGIC, next, last, !(MAGIC ^ next ^ last.rotate_left(16))]
    }

    /// None for a memory that lost its power, a torn write, or a run that is over.
    pub const fn decode(w: [u32; 4]) -> Option<Plan> {
        let (next, last) = (w[1], w[2]);
        if w[0] != MAGIC || w[3] != !(MAGIC ^ next ^ last.rotate_left(16)) {
            return None;
        }
        match (next, last) {
            (0, 0) => Some(Plan::Probe),
            _ if next >= 1 && next <= last && last <= STARTS_MAX => Some(Plan::Restarts { next, last }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    fn row(r: Row, codes: &[u16]) -> String {
        line(r, codes, &mut [0; LINE_MAX]).into()
    }

    /// The two lines `tools/test_rng_capture.py` reads (`PINNED`): both ends of the format change together.
    #[test]
    fn the_lines_are_the_ones_the_host_tool_reads() {
        let codes = [0xF4, 0xFB, 0xFC, 0x102, 0x103, 0xF3, 0x1FFF];
        assert_eq!(row(Row::Capture { line: 12 }, &codes), "rngdump n 12 078ef0103f00f3f1fff 18a5d2e6");
        assert_eq!(row(Row::Start { start: 1000, part: 9 }, &codes[..3]), "rngdump s 1000 9 078 bdf24882");
    }

    #[test]
    fn every_code_comes_back_from_its_text() {
        let all: Vec<u16> = (0..=0x1FFF).collect();
        let mut back = Vec::new();
        for codes in all.chunks(PER_LINE) {
            let s = row(Row::Start { start: u32::MAX, part: u32::MAX }, codes);
            let mut text = s.split(' ').nth(4).unwrap().chars();
            while let Some(c) = text.next() {
                let d = c.to_digit(16).unwrap() as u16;
                back.push(match d {
                    ESCAPE => (0..4).fold(0, |v, _| v << 4 | text.next().unwrap().to_digit(16).unwrap() as u16),
                    _ => FIRST + d,
                });
            }
            assert_eq!(s.split(' ').nth(5).unwrap().len(), 8, "the longest line keeps its checksum");
        }
        assert_eq!(back, all);
    }

    #[test]
    fn the_capture_is_a_whole_number_of_lines() {
        assert_eq!(LINES as usize * PER_LINE, CODES);
        assert_eq!(START_CODES % PER_LINE, 0);
        const { assert!(STARTS <= STARTS_DEFAULT && STARTS_DEFAULT <= STARTS_MAX) };
    }

    #[test]
    fn words() {
        assert!(is_rng("rng") && is_rng("rng capture") && !is_rng("rngx") && !is_rng("ps"));
        assert_eq!(parse("rng capture"), Ok(Word::Capture));
        assert_eq!(parse("rng probe"), Ok(Word::Probe));
        assert_eq!(parse("rng stop"), Ok(Word::Stop));
        assert_eq!(parse("rng lines 0 9999"), Ok(Word::Lines(0, 9999)));
        assert_eq!(parse("rng restarts"), Ok(Word::Restarts(STARTS_DEFAULT)));
        assert_eq!(parse("rng restarts 3"), Ok(Word::Restarts(3)));
        for bad in ["rng", "rng what", "rng capture 1", "rng lines", "rng lines 1", "rng restarts 1 2"] {
            assert_eq!(parse(bad), Err("bad_word"), "{bad}");
        }
        for bad in ["rng lines 5 4", "rng lines 0 10000", "rng lines 1 2 3", "rng restarts 0", "rng restarts 10000"] {
            assert_eq!(parse(bad), Err("bad_range"), "{bad}");
        }
        for bad in ["rng lines +1 2", "rng lines a 2", "rng restarts 99999999999"] {
            assert_eq!(parse(bad), Err("bad_number"), "{bad}");
        }
    }

    #[test]
    fn a_plan_survives_a_reset_and_nothing_else_reads_as_one() {
        for p in [Plan::Probe, Plan::Restarts { next: 1, last: 1020 }, Plan::Restarts { next: 1020, last: 1020 }] {
            let w = p.encode();
            assert_eq!(Plan::decode(w), Some(p));
            for i in 0..4 {
                for bit in 0..32 {
                    let mut bad = w;
                    bad[i] ^= 1 << bit;
                    assert_eq!(Plan::decode(bad), None, "{p:?} word {i} bit {bit}");
                }
            }
        }
        assert_eq!(Plan::decode([0; 4]), None, "a power-on");
        assert_eq!(Plan::decode([u32::MAX; 4]), None);
        assert_eq!(Plan::decode(Plan::Restarts { next: 1021, last: 1020 }.encode()), None, "a run that is over");
    }
}
