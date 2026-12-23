//! Short texts from strangers (#953): a fixed-size string, what is made of hostile text before it is kept, and the break
//! into lines of a fixed width. Everything here takes any UTF-8 and never fails.

/// A string of at most `N` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Words<const N: usize> {
    buf: [u8; N],
    len: u8,
}

const DOTS: &str = "...";

impl<const N: usize> Words<N> {
    pub const EMPTY: Self = Words { buf: [0; N], len: 0 };

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.buf.get(..usize::from(self.len)).unwrap_or(&[])).unwrap_or("")
    }

    /// Append `c` when it fits.
    fn push(&mut self, c: char) -> bool {
        let at = usize::from(self.len);
        let Some(room) = self.buf.get_mut(at..at + c.len_utf8()) else { return false };
        c.encode_utf8(room);
        self.len += c.len_utf8() as u8;
        true
    }

    /// Drop characters from the end until at most `max` bytes are left and the last is not a space.
    fn cut_to(&mut self, max: usize) {
        while let Some(c) = self.as_str().chars().next_back()
            && (usize::from(self.len) > max || c == ' ')
        {
            self.len -= c.len_utf8() as u8;
            // two equal texts are equal bytes too: names are compared
            if let Some(rest) = self.buf.get_mut(usize::from(self.len)..) {
                rest.fill(0);
            }
        }
    }

    /// `s` as it may be kept and shown: one line, no control characters, nothing invisible that hides or turns the text
    /// around, single spaces, none at the ends. What does not fit is cut and "..." says so.
    pub fn clean(s: &str) -> Self {
        const { assert!(N > DOTS.len() && N <= u8::MAX as usize) }
        let mut out = Self::EMPTY;
        let mut gap = false;
        for c in s.chars() {
            match c {
                // a break or a blank of any kind is one space, and none at the start
                '\0'..=' '
                | '\u{7F}'..='\u{A0}'
                | '\u{2000}'..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{1680}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{2800}'
                | '\u{3000}' => {
                    gap = out.len > 0;
                    continue;
                }
                c if invisible(c) => continue,
                _ => {}
            }
            if (gap && !out.push(' ')) || !out.push(c) {
                out.cut_to(N - DOTS.len());
                DOTS.chars().for_each(|d| {
                    out.push(d);
                });
                break;
            }
            gap = false;
        }
        out
    }
}

/// Characters that show nothing but change what is read: bidirectional controls, joiners, tags, variation selectors.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}'
        | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}'
        | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}')
}

/// `s` split into its first line of at most `cols` characters and the rest: at the last space that fits, or in the
/// middle of a word longer than the line.
pub fn split_line(s: &str, cols: usize) -> (&str, &str) {
    let Some((end, _)) = s.char_indices().nth(cols) else { return (s, "") };
    let at = match s[..end].rfind(' ') {
        // the space after a word that just fits
        _ if s[end..].starts_with(' ') => end,
        Some(i) if i > 0 => i,
        _ => end,
    };
    (s[..at].trim_end_matches(' '), s[at..].trim_start_matches(' '))
}

/// `s` on two lines of `cols` characters: broken at a space when all of it then fits, else in the middle of a word. What
/// has at most `2 * cols` characters is shown whole.
pub fn two_lines(s: &str, cols: usize) -> (&str, &str) {
    let (one, rest) = split_line(s, cols);
    if rest.chars().nth(cols).is_none() {
        return (one, rest);
    }
    let end = s.char_indices().nth(cols).map_or(s.len(), |(i, _)| i);
    let (one, rest) = s.split_at(end);
    (one, split_line(rest, cols).0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::string::{String, ToString};
    use std::vec::Vec;

    /// Reproducible noise for the property tests: arbitrary bytes, and as text what a hostile sender could get past the
    /// wire (any UTF-8), rich in the characters that matter here.
    pub(crate) struct Noise(pub u64);

    impl Noise {
        pub(crate) fn next(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 20) as usize % n
        }
        pub(crate) fn text(&mut self, max: usize) -> String {
            if self.next(4) == 0 {
                let bytes: Vec<u8> = (0..self.next(max)).map(|_| self.next(256) as u8).collect();
                return String::from_utf8_lossy(&bytes).into_owned();
            }
            let odd = ['\n', '\0', '\x1b', ' ', ' ', '\u{202E}', '\u{200B}', '\u{e9}', '\u{1F600}', '\u{10FFFF}', '.'];
            let mut s = String::new();
            while s.len() < self.next(max) + 1 {
                s.push(match self.next(3) {
                    0 => odd[self.next(odd.len())],
                    1 => char::from_u32(self.next(0x11_0000) as u32).unwrap_or('x'),
                    _ => (b'a' + self.next(26) as u8) as char,
                });
            }
            s
        }
    }

    #[test]
    fn any_text_comes_out_clean_bounded_and_whole_on_its_lines() {
        let mut r = Noise(0x9E37_79B9_7F4A_7C15);
        for _ in 0..20_000 {
            let s = r.text(200);
            let w = Words::<80>::clean(&s);
            let t = w.as_str();
            assert!(t.len() <= 80 && t.trim() == t && !t.contains("  "), "{s:?}");
            assert!(!t.chars().any(|c| c.is_control() || invisible(c)), "{s:?}");
            assert_eq!(Words::<80>::clean(t), w);
            let cols = r.next(60) + 1;
            let (a, b) = two_lines(t, cols);
            assert!(a.chars().count() <= cols && b.chars().count() <= cols, "{t:?} at {cols}");
            if t.chars().count() <= 2 * cols {
                let bare = |s: &str| s.replace(' ', "");
                assert_eq!(bare(a) + &bare(b), bare(t), "nothing is lost at {cols}");
            }
        }
    }

    #[test]
    fn plain_text_is_kept_as_it_is() {
        for s in ["", "Ada: tea at the tent", "caf\u{e9} \u{2615}", "a", "-"] {
            assert_eq!(Words::<32>::clean(s).as_str(), s);
        }
    }

    #[test]
    fn control_and_invisible_characters_are_harmless() {
        let c = |s: &str| Words::<32>::clean(s).as_str().to_string();
        assert_eq!(c("a\nCHECK ok\r\x1b[2J"), "a CHECK ok [2J");
        assert_eq!(c("  a \t\u{a0}\u{2003}\u{2028} b  "), "a b");
        // a right-to-left override cannot turn the rest around, nor can joiners or tags hide in it
        assert_eq!(c("pay\u{202E}moc\u{200B}\u{FEFF}\u{E0041}\u{FE0F}"), "paymoc");
        for blank in ['\u{1680}', '\u{202F}', '\u{205F}', '\u{2800}', '\u{3000}'] {
            assert_eq!(c(&std::format!("{blank}a{blank}{blank}b{blank}")), "a b", "{blank:?}");
            assert_eq!(c(&std::format!("{blank}")), "");
        }
        for s in ["\u{202E}\u{200B}", "\n\n\t ", "\0"] {
            assert_eq!(c(s), "", "{s:?}: nothing is left");
        }
    }

    #[test]
    fn long_text_is_cut_on_a_character_and_says_so() {
        assert_eq!(Words::<8>::clean("12345678").as_str(), "12345678", "a whole fit is not cut");
        assert_eq!(Words::<8>::clean("123456789").as_str(), "12345...");
        assert_eq!(Words::<8>::clean("1234 6789").as_str(), "1234...", "no space before the dots");
        assert_eq!(Words::<8>::clean("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}").as_str(), "\u{e9}\u{e9}...");
        assert_eq!(Words::<8>::clean("12345678 \n ").as_str(), "12345678", "only blanks were left over");
        // whatever the text, the result fits and is clean
        for n in 0..40 {
            let s: String = "\u{1F600}x \u{e9}\n".chars().cycle().take(n).collect();
            let w = Words::<13>::clean(&s);
            assert!(w.as_str().len() <= 13 && !w.as_str().ends_with(' ') && !w.as_str().contains('\n'), "{s:?}");
            assert_eq!(Words::<13>::clean(w.as_str()), w, "cleaning twice changes nothing");
        }
    }

    #[test]
    fn lines_break_at_spaces_and_lose_nothing() {
        assert_eq!(split_line("tea at the tent", 10), ("tea at the", "tent"));
        assert_eq!(split_line("tea at the tent", 9), ("tea at", "the tent"));
        assert_eq!(split_line("short", 5), ("short", ""));
        assert_eq!(split_line("abcdefghij", 4), ("abcd", "efghij"));
        assert_eq!(split_line("\u{e9}\u{e9}\u{e9}", 2), ("\u{e9}\u{e9}", "\u{e9}"));
        assert_eq!(split_line("", 4), ("", ""));
    }
}
