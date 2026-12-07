//! #648 P3b: the cache autoload (hardware prefetch) and manual preload of the ESP32-P4 rev 1.0 cache controller, as words and plans.
//! Registers from IDF `soc/esp32p4/register/hw_ver1/soc/cache_reg.h` (L1 data cache autoload CACHE+0x134, L2 CACHE+0x2b4, the two
//! L1 instruction caches +0xe4 and +0xf8, manual preload +0xd8 and +0x2a8). The probe (`probe-perf/src/autoload.rs`) does the
//! register access; everything it writes is built and tested here.
//!
//! The knob is compositional and canonical (`off` or tokens in this order, joined by a plus sign): `l1d-miss|l1d-both`,
//! `l2-miss|l2-both`, `ic-miss|ic-both`, `pre-l1d|pre-l2`. "Hit" alone is not a mode of the matrix.
use crate::window::{owned_with_guard, virt};
use core::fmt;

pub const CACHE: usize = 0x3FF1_0000;

/// Control register bits shared by the L1D, L2 and L1I autoload control words.
pub const CTRL_ENA: u32 = 1;
/// Read only: 1 when the autoload engine is idle (default 1).
pub const CTRL_DONE: u32 = 1 << 1;
pub const CTRL_TRIGGER_SHIFT: u32 = 3;
pub const CTRL_SCT_SHIFT: u32 = 8;
/// ENA, ORDER, trigger and section enables; the rest (DONE, the group id) is not ours.
pub const CTRL_WRITE_MASK: u32 = 0x5 | (3 << CTRL_TRIGGER_SHIFT) | (0xF << CTRL_SCT_SHIFT);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Off,
    /// Trigger mode 0: a miss in the section fetches the next line.
    Miss,
    /// Trigger mode 2: a miss or a hit does.
    Both,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pre {
    Off,
    /// Manual preload into the L1 data cache (14-bit size).
    L1d,
    /// Manual preload into the L2 cache (16-bit size).
    L2,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Knob {
    pub l1d: Level,
    pub l2: Level,
    pub ic: Level,
    pub pre: Pre,
}

impl Level {
    pub const fn trigger(self) -> u32 {
        match self {
            Level::Both => 2,
            _ => 0,
        }
    }
    const fn token(self) -> &'static str {
        match self {
            Level::Off => "",
            Level::Miss => "miss",
            Level::Both => "both",
        }
    }
}

impl Knob {
    pub const OFF: Knob = Knob { l1d: Level::Off, l2: Level::Off, ic: Level::Off, pre: Pre::Off };
    /// What the retention probe arms: the smallest setting that shows a retained prefetch (L2, miss, one 64 KB section).
    pub const RETAIN: Knob = Knob { l2: Level::Miss, ..Knob::OFF };
    pub const fn is_off(&self) -> bool {
        matches!((self.l1d, self.l2, self.ic, self.pre), (Level::Off, Level::Off, Level::Off, Pre::Off))
    }
    /// Does the knob turn an autoload engine on (manual preload is not an engine)?
    pub const fn has_engine(&self) -> bool {
        !matches!((self.l1d, self.l2, self.ic), (Level::Off, Level::Off, Level::Off))
    }
    /// `off`, or canonical tokens joined by a plus sign. `None` for an unknown token, a repeat, or tokens out of canonical order, so
    /// one setting has one name (the image tag and the banner can then not disagree).
    pub const fn parse(s: &str) -> Option<Knob> {
        let b = s.as_bytes();
        if matches!(b, b"off") {
            return Some(Knob::OFF);
        }
        let (mut k, mut i, mut last) = (Knob::OFF, 0, -1i32);
        while i <= b.len() {
            let start = i;
            while i < b.len() && b[i] != b'+' {
                i += 1;
            }
            let (tok, rank) = match token(b, start, i) {
                Some(t) => t,
                None => return None,
            };
            if rank <= last {
                return None;
            }
            last = rank;
            k = tok.apply(k);
            i += 1;
        }
        Some(k)
    }
}

#[derive(Clone, Copy)]
enum Tok {
    L1d(Level),
    L2(Level),
    Ic(Level),
    Pre(Pre),
}
impl Tok {
    const fn apply(self, k: Knob) -> Knob {
        match self {
            Tok::L1d(l) => Knob { l1d: l, ..k },
            Tok::L2(l) => Knob { l2: l, ..k },
            Tok::Ic(l) => Knob { ic: l, ..k },
            Tok::Pre(p) => Knob { pre: p, ..k },
        }
    }
}
const fn is_tok(b: &[u8], from: usize, to: usize, t: &[u8]) -> bool {
    if t.len() != to - from {
        return false;
    }
    let mut j = 0;
    while j < t.len() {
        if b[from + j] != t[j] {
            return false;
        }
        j += 1;
    }
    true
}
const fn token(b: &[u8], from: usize, to: usize) -> Option<(Tok, i32)> {
    if is_tok(b, from, to, b"l1d-miss") {
        Some((Tok::L1d(Level::Miss), 0))
    } else if is_tok(b, from, to, b"l1d-both") {
        Some((Tok::L1d(Level::Both), 0))
    } else if is_tok(b, from, to, b"l2-miss") {
        Some((Tok::L2(Level::Miss), 1))
    } else if is_tok(b, from, to, b"l2-both") {
        Some((Tok::L2(Level::Both), 1))
    } else if is_tok(b, from, to, b"ic-miss") {
        Some((Tok::Ic(Level::Miss), 2))
    } else if is_tok(b, from, to, b"ic-both") {
        Some((Tok::Ic(Level::Both), 2))
    } else if is_tok(b, from, to, b"pre-l1d") {
        Some((Tok::Pre(Pre::L1d), 3))
    } else if is_tok(b, from, to, b"pre-l2") {
        Some((Tok::Pre(Pre::L2), 3))
    } else {
        None
    }
}

impl fmt::Display for Knob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_off() {
            return f.write_str("off");
        }
        let mut first = true;
        for (name, l) in [("l1d", self.l1d), ("l2", self.l2), ("ic", self.ic)] {
            if l != Level::Off {
                write!(f, "{}{name}-{}", if first { "" } else { "+" }, l.token())?;
                first = false;
            }
        }
        match self.pre {
            Pre::Off => Ok(()),
            Pre::L1d => write!(f, "{}pre-l1d", if first { "" } else { "+" }),
            Pre::L2 => write!(f, "{}pre-l2", if first { "" } else { "+" }),
        }
    }
}

/// One autoload engine's registers (offsets from `CACHE`).
#[derive(Clone, Copy, Debug)]
pub struct Unit {
    pub name: &'static str,
    pub ctrl: usize,
    /// (address, size) register offsets of each section.
    pub sct: &'static [(usize, usize)],
}
pub const IC0: Unit = Unit { name: "ic0", ctrl: 0xE4, sct: &[(0xE8, 0xEC), (0xF0, 0xF4)] };
pub const IC1: Unit = Unit { name: "ic1", ctrl: 0xF8, sct: &[(0xFC, 0x100), (0x104, 0x108)] };
pub const L1D: Unit =
    Unit { name: "l1d", ctrl: 0x134, sct: &[(0x138, 0x13C), (0x140, 0x144), (0x148, 0x14C), (0x150, 0x154)] };
pub const L2: Unit =
    Unit { name: "l2", ctrl: 0x2B4, sct: &[(0x2B8, 0x2BC), (0x2C0, 0x2C4), (0x2C8, 0x2CC), (0x2D0, 0x2D4)] };
pub const UNITS: [Unit; 4] = [L1D, L2, IC0, IC1];

/// A manual preload engine: control (ENA bit 0 cleared by hardware when done, DONE bit 1, ORDER bit 2), address, size.
#[derive(Clone, Copy, Debug)]
pub struct Preload {
    pub name: &'static str,
    pub ctrl: usize,
    pub addr: usize,
    pub size: usize,
    /// Largest size the register holds (14 bits for L1D, 16 for L2).
    pub max: u32,
}
pub const PRE_L1D: Preload = Preload { name: "l1d", ctrl: 0xD8, addr: 0xDC, size: 0xE0, max: 0x3FFF };
pub const PRE_L2: Preload = Preload { name: "l2", ctrl: 0x2A8, addr: 0x2AC, size: 0x2B0, max: 0xFFFF };
pub const PRE_IC0: Preload = Preload { name: "ic0", ctrl: 0xA8, addr: 0xAC, size: 0xB0, max: 0x3FFF };
pub const PRE_IC1: Preload = Preload { name: "ic1", ctrl: 0xB4, addr: 0xB8, size: 0xBC, max: 0x3FFF };
pub const PRELOADS: [Preload; 4] = [PRE_L1D, PRE_L2, PRE_IC0, PRE_IC1];
pub const PRE_ENA: u32 = 1;
pub const PRE_DONE: u32 = 1 << 1;
/// Preload logic reset (L1 at +0x250: ic0 bit 0, ic1 bit 1, l1d bit 4; L2 at +0x3B0 bit 5) and autoload buffer clear (+0x254, +0x3B4).
pub const OTHER: [(&str, usize); 4] =
    [("l1_pld_rst", 0x250), ("l1_ald_buf_clr", 0x254), ("l2_pld_rst", 0x3B0), ("l2_ald_buf_clr", 0x3B4)];

impl Preload {
    /// The chunk to preload next: at most `max` bytes and `chunk_cap`, a multiple of `line`, none for a rest shorter than a line.
    pub const fn chunk(&self, remaining: u32, line: u32, chunk_cap: u32) -> u32 {
        let cap = if chunk_cap < self.max { chunk_cap } else { self.max };
        let n = if remaining < cap { remaining } else { cap };
        n / line * line
    }
}

/// The control word for an engine at `level` with the sections in `sct_mask`, group id 0, ascending: 0 for `Off`.
pub const fn ctrl_word(level: Level, sct_mask: u32) -> u32 {
    match level {
        Level::Off => 0,
        l => CTRL_ENA | (l.trigger() << CTRL_TRIGGER_SHIFT) | ((sct_mask & 0xF) << CTRL_SCT_SHIFT),
    }
}
/// Does the live control word hold `want` (everything but the read-only DONE bit)?
pub const fn ctrl_matches(want: u32, live: u32) -> bool {
    live & CTRL_WRITE_MASK == want
}
/// Is an engine off: ENA and every section enable clear? DONE is not part of it (the probe waits for it, bounded, when it turns an
/// engine off; whether an engine that never ran reads DONE = 1 is for the first live dump to show).
pub const fn engine_off(live_ctrl: u32) -> bool {
    live_ctrl & (CTRL_ENA | (0xF << CTRL_SCT_SHIFT)) == 0
}
/// A preload engine is idle: ENA clear (hardware clears it when the preload is done).
pub const fn preload_idle(live_ctrl: u32) -> bool {
    live_ctrl & PRE_ENA == 0
}

/// What the probe writes for one engine: section 0 over the window, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Words {
    pub ctrl: u32,
    pub addr0: u32,
    pub size0: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub l1d: Option<Words>,
    pub l2: Option<Words>,
    /// Both L1 instruction caches (one per core) get the same words.
    pub ic: Option<Words>,
    pub window: (u32, u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// The window is not mapped, touches the hole, or leaves no guard before and after it.
    Window,
    /// Not a multiple of 128 B (the larger L2 line), or empty, or beyond the 28-bit size field.
    Alignment,
}

/// The words for `knob` with one section over the PSRAM window `[off, off + len)`.
pub fn plan(knob: Knob, off: usize, len: usize) -> Result<Plan, Refuse> {
    if len == 0 || len > 0x0FFF_FFFF || (off | len) & 127 != 0 {
        return Err(Refuse::Alignment);
    }
    if !owned_with_guard(off, len) {
        return Err(Refuse::Window);
    }
    let Some((addr, size)) = virt(off, len) else { return Err(Refuse::Window) };
    let w = |l: Level| match l {
        Level::Off => None,
        l => Some(Words { ctrl: ctrl_word(l, 1), addr0: addr, size0: size }),
    };
    Ok(Plan { l1d: w(knob.l1d), l2: w(knob.l2), ic: w(knob.ic), window: (addr, size) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::{AUTOLOAD_END, AUTOLOAD_START, RETAIN_LEN, RETAIN_START};
    use std::collections::BTreeSet;
    use std::string::ToString;

    #[test]
    fn knob_parsing_is_canonical() {
        assert_eq!(Knob::parse("off"), Some(Knob::OFF));
        assert_eq!(Knob::parse("l2-both"), Some(Knob { l2: Level::Both, ..Knob::OFF }));
        let all = Knob::parse("l1d-miss+l2-both+ic-miss+pre-l2").unwrap();
        assert_eq!((all.l1d, all.l2, all.ic, all.pre), (Level::Miss, Level::Both, Level::Miss, Pre::L2));
        assert_eq!(all.to_string(), "l1d-miss+l2-both+ic-miss+pre-l2");
        for bad in [
            "",
            "on",
            "l2",
            "l2-hit",
            "l2-both+l1d-miss",
            "l2-miss+l2-both",
            "l2-miss+",
            "+l2-miss",
            "L2-miss",
            "pre-l1d+pre-l2",
        ] {
            assert_eq!(Knob::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_name_round_trips_for_every_combination() {
        let (mut seen, mut n) = (BTreeSet::new(), 0);
        for l1d in [Level::Off, Level::Miss, Level::Both] {
            for l2 in [Level::Off, Level::Miss, Level::Both] {
                for ic in [Level::Off, Level::Miss, Level::Both] {
                    for pre in [Pre::Off, Pre::L1d, Pre::L2] {
                        let k = Knob { l1d, l2, ic, pre };
                        let name = k.to_string();
                        assert_eq!(Knob::parse(&name), Some(k), "{name}");
                        assert!(seen.insert(name), "two knobs with one name");
                        n += 1;
                    }
                }
            }
        }
        assert_eq!(n, 81);
    }

    #[test]
    fn control_words_follow_the_register_description() {
        // L2: ENA bit 0, trigger [4:3] (0 miss, 2 miss+hit), SCT0_ENA bit 8
        assert_eq!(ctrl_word(Level::Miss, 1), 0x101);
        assert_eq!(ctrl_word(Level::Both, 1), 0x111);
        assert_eq!(ctrl_word(Level::Off, 1), 0);
        assert_eq!(ctrl_word(Level::Miss, 0xFF), 0xF01, "only four sections exist");
        // DONE (bit 1) is read only and set when idle: the live word of an armed engine is ctrl | DONE
        assert!(ctrl_matches(0x101, 0x103));
        assert!(!ctrl_matches(0x101, 0x111));
        assert!(engine_off(0x2) && engine_off(0) && !engine_off(0x3) && !engine_off(0x102));
        assert!(preload_idle(0x2) && !preload_idle(0x3) && preload_idle(0x0));
    }

    #[test]
    fn register_offsets_are_distinct_aligned_and_in_the_block() {
        let mut all = BTreeSet::new();
        let mut put = |o: usize| {
            assert!(o.is_multiple_of(4) && o < 0x400, "{o:#x}");
            assert!(all.insert(o), "{o:#x} twice");
        };
        for u in UNITS {
            put(u.ctrl);
            for (a, s) in u.sct {
                put(*a);
                put(*s);
            }
        }
        for p in PRELOADS {
            put(p.ctrl);
            put(p.addr);
            put(p.size);
        }
        for (_, o) in OTHER {
            put(o);
        }
        // spot checks against cache_reg.h (hw_ver1)
        assert_eq!((L1D.ctrl, L2.ctrl, IC0.ctrl, IC1.ctrl), (0x134, 0x2B4, 0xE4, 0xF8));
        assert_eq!((L1D.sct[0], L2.sct[3]), ((0x138, 0x13C), (0x2D0, 0x2D4)));
        assert_eq!((PRE_L1D.ctrl, PRE_L2.size), (0xD8, 0x2B0));
    }

    #[test]
    fn plan_covers_only_the_probe_window() {
        let len = AUTOLOAD_END - AUTOLOAD_START;
        let p = plan(Knob::parse("l1d-both+l2-miss").unwrap(), AUTOLOAD_START, len).unwrap();
        assert_eq!(p.window, (0x4800_0000 + AUTOLOAD_START as u32, len as u32));
        let (l1d, l2) = (p.l1d.unwrap(), p.l2.unwrap());
        assert_eq!((l1d.addr0, l1d.size0), p.window);
        assert_eq!((l1d.ctrl, l2.ctrl), (0x111, 0x101));
        assert_eq!(p.ic, None);
        // the section is clear of the hole and of the chip end with the guard
        assert!(l1d.addr0 as usize - 0x4800_0000 >= 0x5C_0000 + (64 << 10));
        assert!((l1d.addr0 + l1d.size0) as usize - 0x4800_0000 + (64 << 10) <= 32 << 20);
        let off = plan(Knob::OFF, AUTOLOAD_START, len).unwrap();
        assert_eq!((off.l1d, off.l2, off.ic), (None, None, None));
    }

    #[test]
    fn a_window_that_strays_is_refused() {
        let k = Knob::RETAIN;
        assert!(plan(k, RETAIN_START, RETAIN_LEN).is_ok());
        assert_eq!(plan(k, 0x50_0000, 0x20_0000), Err(Refuse::Window), "touches the hole");
        assert_eq!(plan(k, 0x5C_0000, 1 << 20), Err(Refuse::Window), "no guard after the hole");
        assert_eq!(plan(k, (32 << 20) - (1 << 20), 1 << 20), Err(Refuse::Window), "chip end");
        assert_eq!(plan(k, 0x100_0000 + 4, 4096), Err(Refuse::Alignment));
        assert_eq!(plan(k, 0x100_0000, 100), Err(Refuse::Alignment));
        assert_eq!(plan(k, 0x100_0000, 0), Err(Refuse::Alignment));
        assert_eq!(plan(k, 0x100_0000, 0x1000_0000), Err(Refuse::Alignment), "beyond the 28-bit size field");
    }

    #[test]
    fn preload_chunks_respect_the_size_field_and_the_line() {
        assert_eq!(PRE_L1D.chunk(1 << 20, 64, 1 << 20), 0x3FFF / 64 * 64);
        assert_eq!(PRE_L2.chunk(1 << 20, 128, 1 << 20), 0xFFFF / 128 * 128);
        assert_eq!(PRE_L2.chunk(1 << 20, 128, 32 << 10), 32 << 10);
        assert_eq!(PRE_L2.chunk(300, 128, 1 << 20), 256, "the rest is a whole number of lines");
        assert_eq!(PRE_L2.chunk(100, 128, 1 << 20), 0, "less than a line is not preloaded");
    }
}
