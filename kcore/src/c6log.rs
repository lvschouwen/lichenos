//! The C6's UART output as console lines (#770): the bytes the P4 reads from UART1 become `c6log <text>` lines, so the
//! C6 side of a bench run is visible on the P4 console in every image with the C6 manager, not only in the c6-dev image.
//!
//! Rules:
//! - **Never a P4 line.** The text is printable ASCII only (anything else becomes `.`), and the kernel prefixes every
//!   line with `c6log `, so nothing the C6 prints can look like a P4 check, record or reply line.
//! - **Bounded.** A line is at most [`LINE_MAX`] bytes (a longer one is cut into several); the caller feeds a bounded
//!   number of bytes per pass, and a line the console has no room for is dropped and counted ([`LogLines::dropped`]),
//!   the count reported once with the next line that fits ([`LogLines::take_drop_note`]).
//! - **The ID line once per change.** The C6 repeats its ID line every second for good (#734); it is shown when it
//!   differs from the last one shown, and after every [`LogLines::reset`] (a C6 reset, a ROM session).
//! - **The C6's own stamp becomes a key.** The C6 stamps its lines as the P4 does (`[    55.249944] c6   <text>`, the
//!   #779 record prefix): that prefix is cut and its time kept as `up=55.249944 <text>`, so the console line carries
//!   one stamp (the P4's) and the ID line is compared on its text alone. Unstamped lines (the ROM's output) pass as
//!   they are.
//! - `\r` is dropped; `\n` ends a line; an empty line is not shown.

/// The longest line text: the C6's longest ID line (`boot_core::c6::ID_LINE_MAX`), so an ID line is never cut.
pub const LINE_MAX: usize = 192;

/// FNV-1a over the line: the last shown ID line is remembered by its hash (the line repeats verbatim).
fn fnv(b: &[u8]) -> u32 {
    b.iter().fold(0x811c_9dc5u32, |h, &c| (h ^ u32::from(c)).wrapping_mul(0x0100_0193))
}

pub struct LogLines {
    id_prefix: &'static [u8],
    line: [u8; LINE_MAX],
    n: usize,
    /// The length of the line `feed` last finished (valid until the next `feed`).
    done: usize,
    /// The last shown ID line's hash (None: none shown since the last reset).
    last_id: Option<u32>,
    /// Lines dropped since the last drop note, and in all.
    pending_drops: u32,
    pub dropped: u32,
    /// ID line repeats not shown.
    pub id_repeats: u32,
}

impl LogLines {
    /// `id_prefix` is the start of the C6's ID line (`boot_core::c6::ID_PREFIX`).
    pub const fn new(id_prefix: &'static [u8]) -> LogLines {
        LogLines {
            id_prefix,
            line: [0; LINE_MAX],
            n: 0,
            done: 0,
            last_id: None,
            pending_drops: 0,
            dropped: 0,
            id_repeats: 0,
        }
    }

    /// The C6 was reset or the ROM loader had the UART: a partial line is void, and the next ID line is shown.
    pub fn reset(&mut self) {
        self.n = 0;
        self.last_id = None;
    }

    /// One byte from the UART. True when it finished a line to show: [`LogLines::line`], read before the next `feed`.
    pub fn feed(&mut self, b: u8) -> bool {
        match b {
            b'\r' => false,
            b'\n' => self.finish(),
            _ => {
                if let Some(slot) = self.line.get_mut(self.n) {
                    *slot = if (0x20..0x7f).contains(&b) { b } else { b'.' };
                    self.n += 1;
                }
                self.n >= LINE_MAX && self.finish()
            }
        }
    }

    /// The line `feed` finished (the text, without the `c6log ` prefix): printable ASCII by construction.
    pub fn line(&self) -> &str {
        self.line.get(..self.done).and_then(|t| core::str::from_utf8(t).ok()).unwrap_or("")
    }

    /// The line `feed` finished could not be printed (no console room): counted.
    pub fn drop_line(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
        self.pending_drops = self.pending_drops.saturating_add(1);
    }

    /// Lines dropped since the last note, to report before the next line that fits (0: nothing to report).
    pub fn take_drop_note(&mut self) -> u32 {
        core::mem::take(&mut self.pending_drops)
    }

    fn finish(&mut self) -> bool {
        let n = core::mem::take(&mut self.n);
        let Some(text) = self.line.get(..n) else { return false };
        if text.is_empty() {
            return false;
        }
        let (n, body) = match stamp(text) {
            Some((num, rest)) => (self.restamp(num.clone(), rest, n), num.len() + 4),
            None => (n, 0),
        };
        let text = &self.line[..n];
        if text[body..].starts_with(self.id_prefix) {
            let h = fnv(&text[body..]);
            if self.last_id == Some(h) {
                self.id_repeats = self.id_repeats.saturating_add(1);
                return false;
            }
            self.last_id = Some(h);
        }
        self.done = n;
        true
    }

    /// `up=<num> <rest>` in place of the stamped line (the new prefix is never longer than the stamp it replaces);
    /// the new length.
    fn restamp(&mut self, num: core::ops::Range<usize>, rest: usize, n: usize) -> usize {
        let len = num.len();
        self.line.copy_within(num, 3);
        self.line[..3].copy_from_slice(b"up=");
        self.line[3 + len] = b' ';
        self.line.copy_within(rest..n, len + 4);
        len + 4 + (n - rest)
    }
}

/// The C6's record stamp at the start of `t` (`[ *<secs>.<6 digits>] c6 +`): the range of its time and where the text
/// after it starts. None for any other line.
fn stamp(t: &[u8]) -> Option<(core::ops::Range<usize>, usize)> {
    let close = t.iter().position(|&b| b == b']')?;
    let inner = t.get(1..close).filter(|_| t[0] == b'[')?;
    let a = 1 + inner.iter().position(|&b| b != b' ')?;
    let num = &t[a..close];
    let dot = num.iter().position(|&b| b == b'.')?;
    let digits = |d: &[u8]| !d.is_empty() && d.iter().all(u8::is_ascii_digit);
    if !digits(&num[..dot]) || num.len() - dot - 1 != 6 || !digits(&num[dot + 1..]) {
        return None;
    }
    let after = t.get(close + 1..)?.strip_prefix(b" c6 ")?;
    let pad = after.iter().take_while(|&&b| b == b' ').count();
    let rest = t.len() - after.len() + pad;
    (rest < t.len()).then_some((a..close, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::{String, ToString};
    use std::vec::Vec;

    const ID: &[u8] = b"lichen-c6 ";

    fn lines(l: &mut LogLines, bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in bytes {
            if l.feed(b) {
                out.push(l.line().to_string());
            }
        }
        out
    }

    #[test]
    fn lines_end_at_newline_and_carriage_returns_vanish() {
        let mut l = LogLines::new(ID);
        assert_eq!(lines(&mut l, b"c6 up s=10\r\n\nc6 wifi: off\n"), ["c6 up s=10", "c6 wifi: off"]);
    }

    #[test]
    fn only_printable_ascii_reaches_the_console() {
        let mut l = LogLines::new(ID);
        let got = lines(&mut l, b"a\x1b[31mb\x00\xffc\tz\n");
        assert_eq!(got, ["a.[31mb..c.z"]);
        assert!(got[0].bytes().all(|b| (0x20..0x7f).contains(&b)));
    }

    #[test]
    fn a_long_line_is_cut_into_bounded_pieces() {
        let mut l = LogLines::new(ID);
        let mut long = std::vec![b'x'; LINE_MAX * 2 + 5];
        long.push(b'\n');
        let got = lines(&mut l, &long);
        assert_eq!(got.iter().map(String::len).collect::<Vec<_>>(), [LINE_MAX, LINE_MAX, 5]);
    }

    #[test]
    fn the_repeated_id_line_shows_once_per_change_and_again_after_a_reset() {
        let mut l = LogLines::new(ID);
        let a = b"lichen-c6 fw=1 slot=a\n";
        let b = b"lichen-c6 fw=1 slot=b\n";
        assert_eq!(lines(&mut l, a).len(), 1);
        assert_eq!(lines(&mut l, a).len(), 0);
        assert_eq!(lines(&mut l, b"c6 other\n").len(), 1, "other lines in between do not re-arm it");
        assert_eq!(lines(&mut l, a).len(), 0);
        assert_eq!(l.id_repeats, 2);
        assert_eq!(lines(&mut l, b).len(), 1, "a changed ID line shows");
        l.reset();
        assert_eq!(lines(&mut l, b).len(), 1, "after a C6 reset it shows again");
    }

    /// #770 on the badge: the C6 stamps its lines, so its repeated ID line must be compared on its text, and the
    /// console line must not carry two stamps.
    #[test]
    fn a_stamped_line_keeps_its_time_as_a_key_and_its_id_line_repeats_unseen() {
        let mut l = LogLines::new(ID);
        let first = b"[    55.249944] c6   lichen-c6 fw=1 slot=a\n";
        let again = b"[    56.250101] c6   lichen-c6 fw=1 slot=a\n";
        assert_eq!(lines(&mut l, first), ["up=55.249944 lichen-c6 fw=1 slot=a"]);
        assert_eq!(lines(&mut l, again).len(), 0, "the same ID line a second later");
        assert_eq!(l.id_repeats, 1);
        assert_eq!(lines(&mut l, b"[123456.000001] c6 wifi: up\n"), ["up=123456.000001 wifi: up"]);
        // not the C6's stamp: unchanged
        for other in
            [&b"ESP-ROM:esp32c6-20220919"[..], b"[55.24] c6 x", b"[ 1.000000] p4.0 x", b"[ 1.000000] c6", b"[x"]
        {
            let mut line = other.to_vec();
            line.push(b'\n');
            assert_eq!(lines(&mut l, &line), [String::from_utf8(other.to_vec()).unwrap()]);
        }
    }

    #[test]
    fn a_reset_voids_a_partial_line() {
        let mut l = LogLines::new(ID);
        assert!(lines(&mut l, b"half a li").is_empty());
        l.reset();
        assert_eq!(lines(&mut l, b"whole\n"), ["whole"]);
    }

    #[test]
    fn dropped_lines_are_counted_and_noted_once() {
        let mut l = LogLines::new(ID);
        l.drop_line();
        l.drop_line();
        assert_eq!(l.take_drop_note(), 2);
        assert_eq!(l.take_drop_note(), 0);
        assert_eq!(l.dropped, 2);
    }
}
