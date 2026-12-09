//! The regex subset the scenario files use (#809), so a new scenario needs no Rust and the bench takes no regex crate:
//! literals, `.`, `\d \s \w` and escaped metacharacters, `[a-z0-9_]` / `[^...]` classes, the quantifiers `* + ?`,
//! `^` and `$` at the ends, and top-level `|` alternatives. No groups: anything else is an error, never a guess.
//! A pattern matches when it matches anywhere in the line, as `grep` does.

#[derive(Debug, Clone, PartialEq)]
enum Atom {
    Lit(char),
    Any,
    Digit,
    Space,
    Word,
    Class(Vec<(char, char)>, bool),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Quant {
    One,
    Star,
    Plus,
    Opt,
}

#[derive(Debug, Clone, PartialEq)]
struct Alt {
    start: bool,
    end: bool,
    items: Vec<(Atom, Quant)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Regex {
    alts: Vec<Alt>,
}

fn escape_atom(c: char) -> Result<Atom, String> {
    Ok(match c {
        'd' => Atom::Digit,
        's' => Atom::Space,
        'w' => Atom::Word,
        'n' | 't' | 'r' => return Err(format!("\\{c} is not supported")),
        c if c.is_ascii_alphanumeric() => return Err(format!("unknown escape \\{c}")),
        c => Atom::Lit(c),
    })
}

fn class(chars: &mut std::iter::Peekable<std::str::Chars>) -> Result<Atom, String> {
    let neg = chars.next_if_eq(&'^').is_some();
    let mut ranges = Vec::new();
    loop {
        let c = chars.next().ok_or("unclosed [")?;
        if c == ']' && !ranges.is_empty() {
            return Ok(Atom::Class(ranges, neg));
        }
        let lo = if c == '\\' { chars.next().ok_or("dangling \\")? } else { c };
        let mut hi = lo;
        let mut look = chars.clone();
        if look.next() == Some('-') && look.peek().is_some_and(|&n| n != ']') {
            chars.next();
            hi = chars.next().ok_or("unclosed [")?;
        }
        if hi < lo {
            return Err(format!("range {lo}-{hi} is backwards"));
        }
        ranges.push((lo, hi));
    }
}

fn compile_alt(src: &str) -> Result<Alt, String> {
    let (start, body) = src.strip_prefix('^').map_or((false, src), |b| (true, b));
    let (end, body) = match body.strip_suffix('$') {
        Some(b) if !b.ends_with('\\') => (true, b),
        _ => (false, body),
    };
    let mut items: Vec<(Atom, Quant)> = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        let atom = match c {
            '.' => Atom::Any,
            '[' => class(&mut chars)?,
            '\\' => escape_atom(chars.next().ok_or("dangling \\")?)?,
            '(' | ')' | '{' | '}' | '^' | '$' => {
                return Err(format!("{c:?} is not supported (no groups, counts or inner anchors)"))
            }
            '*' | '+' | '?' => return Err(format!("{c:?} with nothing to repeat")),
            c => Atom::Lit(c),
        };
        let q = match chars.peek() {
            Some('*') => Quant::Star,
            Some('+') => Quant::Plus,
            Some('?') => Quant::Opt,
            _ => Quant::One,
        };
        if q != Quant::One {
            chars.next();
        }
        items.push((atom, q));
    }
    if items.is_empty() {
        return Err("an empty alternative matches everything".into());
    }
    Ok(Alt { start, end, items })
}

/// Split at `|` outside a class and not escaped.
fn split_alts(src: &str) -> Vec<&str> {
    let (mut out, mut from, mut in_class, mut esc) = (Vec::new(), 0, false, false);
    for (i, c) in src.char_indices() {
        match (esc, c) {
            (true, _) => esc = false,
            (false, '\\') => esc = true,
            (false, '[') => in_class = true,
            (false, ']') => in_class = false,
            (false, '|') if !in_class => {
                out.push(&src[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(&src[from..]);
    out
}

impl Regex {
    pub fn new(src: &str) -> Result<Regex, String> {
        if src.is_empty() {
            return Err("empty pattern".into());
        }
        let alts = split_alts(src).into_iter().map(compile_alt).collect::<Result<Vec<_>, _>>()?;
        Ok(Regex { alts })
    }

    pub fn is_match(&self, line: &str) -> bool {
        let s: Vec<char> = line.chars().collect();
        self.alts.iter().any(|a| {
            let last = if a.start { 0 } else { s.len() };
            (0..=last).any(|i| matches_at(a, 0, &s, i))
        })
    }
}

fn atom_ok(a: &Atom, c: char) -> bool {
    match a {
        Atom::Lit(l) => *l == c,
        Atom::Any => true,
        Atom::Digit => c.is_ascii_digit(),
        Atom::Space => c.is_whitespace(),
        Atom::Word => c.is_ascii_alphanumeric() || c == '_',
        Atom::Class(r, neg) => r.iter().any(|&(lo, hi)| (lo..=hi).contains(&c)) != *neg,
    }
}

fn matches_at(a: &Alt, k: usize, s: &[char], pos: usize) -> bool {
    let Some((atom, q)) = a.items.get(k) else { return !a.end || pos == s.len() };
    let one = |p: usize| s.get(p).is_some_and(|&c| atom_ok(atom, c));
    match q {
        Quant::One => one(pos) && matches_at(a, k + 1, s, pos + 1),
        Quant::Opt => (one(pos) && matches_at(a, k + 1, s, pos + 1)) || matches_at(a, k + 1, s, pos),
        Quant::Star | Quant::Plus => {
            let mut n = 0;
            while one(pos + n) {
                n += 1;
            }
            let min = usize::from(*q == Quant::Plus);
            (min..=n).rev().any(|m| matches_at(a, k + 1, s, pos + m))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, l: &str) -> bool {
        Regex::new(p).unwrap().is_match(l)
    }

    #[test]
    fn literals_classes_and_quantifiers() {
        assert!(m("svc: Home up", "[  1.2] svc: Home up (core app, process 0)"));
        assert!(m(r"process \d+\)", "(core app, process 0)"));
        assert!(m("c6link ev=up peer_build=0x[0-9a-f]+", "c6link ev=up peer_build=0x1f3a"));
        assert!(!m("c6link ev=up peer_build=0x[0-9a-f]+", "c6link ev=up peer_build=0xzz"));
        assert!(m("ab*c", "ac") && m("ab*c", "abbbc") && !m("ab+c", "ac") && m("ab?c", "ac"));
        assert!(m("a.c", "xabcx") && m(r"a\.c", "a.c") && !m(r"a\.c", "abc"));
        assert!(m("[^0-9]x", "ax") && !m("[^0-9]x", "1x"));
    }

    #[test]
    fn anchors_and_alternatives() {
        assert!(m("^END", "END ok") && !m("^END", " END ok"));
        assert!(m("ok$", "all ok") && !m("ok$", "ok then"));
        assert!(m("^END ok$|panicked", "thread panicked at x"));
        assert!(m("a|b", "xbx") && !m("a|b", "xcx"));
        assert!(m("[a|b]x", "|x"), "a | inside a class is a literal");
    }

    #[test]
    fn what_the_subset_does_not_take_is_an_error() {
        for bad in ["", "(a)", "a{2}", "*a", "[a", r"a\q", "a\\", "[z-a]", "a^b", r"\n", "a|", "^", "$", "|a"] {
            assert!(Regex::new(bad).is_err(), "{bad:?}");
        }
    }
}
