//! The key-injection dev words' grammar (#844, the `sys-dev` image only; prod's console has no such verb):
//! `key <key> [down|up|tap]` (tap by default) and `keys <key> [<key> ...]` (up to `KEYS_MAX` taps in a row). A key is a
//! name (`esc enter space left right up down tab backspace fn shift square triangle cross circle cloud diamond`), one
//! character of the badge keyboard's unshifted text (`a`..`z`, `0`..`9`), or the chip's own key number as `k<1..=80>`.
//! Every byte is `[a-z0-9 ]`, which is all the bench's `--send` words allow. The kernel turns the edges into raw key
//! events marked `Origin::Injected`, so they reach the focused app and never a hand-only consumer (`input::Origin`).
use crate::inputsvc::Keymap;
use crate::keymap::Badge;

/// Taps one `keys` line takes.
pub const KEYS_MAX: usize = 8;
/// Edges one line yields (a tap is two).
pub const EDGES_MAX: usize = 2 * KEYS_MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    /// The chip's key number, 1..=80.
    pub code: u8,
    pub pressed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edges {
    e: [Edge; EDGES_MAX],
    n: usize,
}

impl Edges {
    const fn new() -> Self {
        Edges { e: [Edge { code: 0, pressed: false }; EDGES_MAX], n: 0 }
    }
    fn push(&mut self, code: u8, pressed: bool) {
        self.e[self.n] = Edge { code, pressed };
        self.n += 1;
    }
    pub fn as_slice(&self) -> &[Edge] {
        &self.e[..self.n]
    }
}

/// Whether `line` is a key dev command (well formed or not): the dev console answers it, nothing else does.
pub fn is_key(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("key" | "keys"))
}

const NAMED: [(&str, u8); 17] = [
    ("esc", 0x01),
    ("square", 0x02),
    ("triangle", 0x03),
    ("cross", 0x04),
    ("circle", 0x05),
    ("cloud", 0x06),
    ("diamond", 0x07),
    ("backspace", 0x08),
    ("tab", 0x15),
    ("fn", 0x1f),
    ("shift", 0x29),
    ("left", 0x33),
    ("down", 0x34),
    ("right", 0x35),
    ("up", 0x37),
    ("enter", 0x3b),
    ("space", 0x41),
];

/// The chip key number a token names, or `bad_key_cmd`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn key(t: &str) -> Result<u8, &'static str> {
    if let Some(&(_, c)) = NAMED.iter().find(|(n, _)| *n == t) {
        return Ok(c);
    }
    let b = t.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) {
        return (1..=80u8).find(|&c| Badge.map(c).text == b[0] as u32).ok_or("bad_key_cmd");
    }
    match t.strip_prefix('k').filter(|n| !n.is_empty() && !n.starts_with('0')).map(str::parse::<u8>) {
        Some(Ok(c)) if (1..=80).contains(&c) => Ok(c),
        _ => Err("bad_key_cmd"),
    }
}

/// The edges of one line, or the reason a dev console reply names (`key err reason=...`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn parse(line: &str) -> Result<Edges, &'static str> {
    let mut t = line.split(' ');
    let verb = t.next().unwrap_or("");
    let mut out = Edges::new();
    match verb {
        "key" => {
            let c = key(t.next().ok_or("missing_arg")?)?;
            let (down, up) = match t.next() {
                None | Some("tap") => (true, true),
                Some("down") => (true, false),
                Some("up") => (false, true),
                Some(_) => return Err("bad_action"),
            };
            if t.next().is_some() {
                return Err("too_many");
            }
            if down {
                out.push(c, true);
            }
            if up {
                out.push(c, false);
            }
        }
        "keys" => {
            let mut any = false;
            for tok in t {
                if out.n >= EDGES_MAX {
                    return Err("too_many");
                }
                let c = key(tok)?;
                out.push(c, true);
                out.push(c, false);
                any = true;
            }
            if !any {
                return Err("missing_arg");
            }
        }
        _ => return Err("unknown"),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(l: &str) -> std::vec::Vec<(u8, bool)> {
        parse(l).unwrap().as_slice().iter().map(|e| (e.code, e.pressed)).collect()
    }
    extern crate std;

    #[test]
    fn a_key_taps_by_default_and_presses_or_releases_on_request() {
        assert_eq!(edges("key enter"), [(0x3b, true), (0x3b, false)]);
        assert_eq!(edges("key enter tap"), edges("key enter"));
        assert_eq!(edges("key esc down"), [(1, true)]);
        assert_eq!(edges("key esc up"), [(1, false)]);
    }

    #[test]
    fn names_characters_and_chip_codes_resolve() {
        assert_eq!(key("left"), Ok(0x33));
        assert_eq!(key("q"), Ok(0x16), "the chip number whose unshifted text is q");
        assert_eq!(key("1"), Ok(0x0c));
        assert_eq!(key("k61"), Ok(61));
        assert_eq!(key("k80"), Ok(80));
        assert_eq!(key("k"), Ok(0x27), "the letter k, not a code");
        for bad in ["k0", "k81", "k05", "k255", "k1x", "", "enterr", "ENTER", "0x10"] {
            assert_eq!(key(bad), Err("bad_key_cmd"), "{bad}");
        }
    }

    #[test]
    fn a_batch_is_taps_in_order() {
        assert_eq!(
            edges("keys left left enter"),
            [(0x33, true), (0x33, false), (0x33, true), (0x33, false), (0x3b, true), (0x3b, false)]
        );
        let eight = "keys a a a a a a a a";
        assert_eq!(parse(eight).unwrap().as_slice().len(), EDGES_MAX);
        assert_eq!(parse("keys a a a a a a a a a"), Err("too_many"));
    }

    #[test]
    fn malformed_lines_are_refused_with_a_reason() {
        for (l, why) in [
            ("key", "missing_arg"),
            ("keys", "missing_arg"),
            ("key enter hold", "bad_action"),
            ("key enter tap x", "too_many"),
            ("key nokey", "bad_key_cmd"),
            ("keys left nokey", "bad_key_cmd"),
            ("keyx a", "unknown"),
        ] {
            assert_eq!(parse(l), Err(why), "{l}");
        }
        assert!(is_key("key a") && is_key("keys") && is_key("key") && !is_key("keyboard") && !is_key("ps"));
    }

    #[test]
    fn every_word_is_a_bench_send_word() {
        // the bench writes only [a-z0-9 ] words of at most 32 bytes to the badge's UART
        for l in ["key enter", "key backspace down", "keys left left enter", "key k61 up"] {
            assert!(
                l.len() <= 32 && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b' '),
                "{l}"
            );
        }
    }
}
