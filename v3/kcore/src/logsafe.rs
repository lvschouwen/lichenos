//! What the system service lets an app put on the console (#757): the line text with every byte that is not printable
//! ASCII escaped, and a per-pid rate limit. Without both an app could forge console lines (`CHECK ...`, `END ok`) the
//! bench and the gate parse, or move the cursor with an ESC sequence. Pure, so the host tests cover it.
use core::fmt::Write;

/// Longest escaped line handed to the host: `LOG_MAX` (200) plain bytes fit whole; escapes are cut at an escape
/// boundary, never in the middle of one.
pub const ESCAPED_MAX: usize = 256;
/// Lines one pid may log per window; the rest are dropped and counted.
pub const BUDGET: u16 = 8;
/// The window, in ms: a pid logs at most `BUDGET` lines per `WINDOW_MS`.
pub const WINDOW_MS: u32 = 1000;
/// Pids tracked at once; a ninth takes the slot with the oldest window (it loses at most its own drop count).
const SLOTS: usize = 8;

/// A fixed-size line buffer that implements `fmt::Write` and stops at its end.
pub struct Line<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Line<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], len: 0 }
    }
    pub fn as_str(&self) -> &str {
        // Only ASCII is ever pushed.
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
    /// Append `s` whole or not at all.
    fn push(&mut self, s: &str) -> bool {
        let b = s.as_bytes();
        if self.len + b.len() > N {
            return false;
        }
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        true
    }
}

impl<const N: usize> Default for Line<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Write for Line<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if self.push(s) {
            Ok(())
        } else {
            Err(core::fmt::Error)
        }
    }
}

/// `text` with every byte outside 0x20..=0x7E as `\xNN` (UTF-8 included: console lines are ASCII) and the backslash
/// as `\\`, so an escape in the output is never ambiguous.
pub fn escape(text: &str) -> Line<ESCAPED_MAX> {
    let mut out = Line::new();
    for &b in text.as_bytes() {
        let mut one = Line::<4>::new();
        let _ = match b {
            b'\\' => one.write_str("\\\\"),
            0x20..=0x7E => one.write_char(b as char),
            _ => write!(one, "\\x{b:02X}"),
        };
        if !out.push(one.as_str()) {
            break;
        }
    }
    out
}

#[derive(Clone, Copy)]
struct Slot {
    pid: u32,
    start: u32,
    sent: u16,
    dropped: u32,
    used: bool,
}

/// The verdict for one line.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// Pass, after a notice that this many lines were dropped in the window that closed.
    PassAfterDrops(u32),
    Drop,
}

pub struct Limiter {
    slots: [Slot; SLOTS],
}

impl Default for Limiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Limiter {
    pub const fn new() -> Self {
        Self { slots: [Slot { pid: 0, start: 0, sent: 0, dropped: 0, used: false }; SLOTS] }
    }

    /// Account one line of `pid` at `now` (ms, wrapping).
    pub fn check(&mut self, pid: u32, now: u32) -> Verdict {
        let i = self.slot(pid, now);
        let s = &mut self.slots[i];
        let mut notice = 0;
        if now.wrapping_sub(s.start) >= WINDOW_MS {
            notice = s.dropped;
            *s = Slot { pid, start: now, sent: 0, dropped: 0, used: true };
        }
        if s.sent >= BUDGET {
            s.dropped = s.dropped.saturating_add(1);
            return Verdict::Drop;
        }
        s.sent += 1;
        if notice > 0 {
            Verdict::PassAfterDrops(notice)
        } else {
            Verdict::Pass
        }
    }

    fn slot(&mut self, pid: u32, now: u32) -> usize {
        if let Some(i) = self.slots.iter().position(|s| s.used && s.pid == pid) {
            return i;
        }
        let i = self
            .slots
            .iter()
            .position(|s| !s.used)
            .unwrap_or_else(|| (0..SLOTS).max_by_key(|&i| now.wrapping_sub(self.slots[i].start)).unwrap_or(0));
        self.slots[i] = Slot { pid, start: now, sent: 0, dropped: 0, used: true };
        i
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;

    #[test]
    fn control_bytes_are_escaped() {
        assert_eq!(escape("a\nCHECK ok\r\x1b[2J").as_str(), "a\\x0ACHECK ok\\x0D\\x1B[2J");
        assert_eq!(escape("END ok\n").as_str(), "END ok\\x0A");
        assert_eq!(escape("\\x0A").as_str(), "\\\\x0A");
        assert_eq!(escape("é").as_str(), "\\xC3\\xA9");
        assert_eq!(escape("plain 100%~").as_str(), "plain 100%~");
    }

    #[test]
    fn a_full_line_passes_and_an_escaped_one_is_cut_whole() {
        let full: String = "a".repeat(200);
        assert_eq!(escape(&full).as_str(), full);
        let esc = escape(&std::format!("abc{}", "\n".repeat(197)));
        assert_eq!(esc.as_str().len(), 255); // 3 + 63 escapes, the 64th would not fit and is left out whole
        assert!(esc.as_str().ends_with("\\x0A"));
    }

    #[test]
    fn the_limiter_drops_then_reports() {
        let mut l = Limiter::new();
        for _ in 0..BUDGET {
            assert_eq!(l.check(7, 100), Verdict::Pass);
        }
        assert_eq!(l.check(7, 200), Verdict::Drop);
        assert_eq!(l.check(7, 900), Verdict::Drop);
        assert_eq!(l.check(8, 900), Verdict::Pass); // another pid has its own budget
        assert_eq!(l.check(7, 100 + WINDOW_MS), Verdict::PassAfterDrops(2));
        assert_eq!(l.check(7, 100 + WINDOW_MS), Verdict::Pass);
    }

    #[test]
    fn the_window_survives_a_clock_wrap() {
        let mut l = Limiter::new();
        let t = u32::MAX - 10;
        for _ in 0..BUDGET {
            assert_eq!(l.check(1, t), Verdict::Pass);
        }
        assert_eq!(l.check(1, t.wrapping_add(500)), Verdict::Drop);
        assert_eq!(l.check(1, t.wrapping_add(WINDOW_MS)), Verdict::PassAfterDrops(1));
    }

    #[test]
    fn many_pids_do_not_break_it() {
        let mut l = Limiter::new();
        for pid in 0..20 {
            assert_eq!(l.check(pid, 5), Verdict::Pass);
        }
    }
}
