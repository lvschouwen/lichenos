//! The C6 install's console words (#734; a `sys-dev` image with the C6 manager, like the storage words: a person or
//! the bench at the USB console, the physical access #640 allows): the transport-free install below them is
//! `c6mgr::Manager::install`, which the updater (#640) drives the same way.
//!
//! - `c6up sd <path>`: install the C6 bundle at `<path>` on the card into the C6 slot the other P4 slot pairs with;
//! - `c6up usb <len>`: the same from a USB upload of the `<len>`-byte bundle, in windows the badge asks for with
//!   `c6up want off=<n> len=<m>`, each sent as `fs data <base64>` lines and `fs commit <sha256 of the window>`;
//! - `c6up abort`, `c6up status`.
use crate::jobpath::path_ok;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum C6Up<'a> {
    Sd(&'a str),
    Usb(u32),
    Abort,
    Status,
}

/// Whether `line` is a C6 install word (well formed or not).
pub fn is_c6up(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("c6up"))
}

/// One line that `is_c6up`; the error is the reply's `reason=`.
pub fn parse(line: &str) -> Result<C6Up<'_>, &'static str> {
    const BAD: &str = "bad_c6up_cmd";
    let mut w = line.split(' ');
    if w.next() != Some("c6up") {
        return Err(BAD);
    }
    let (verb, a) = (w.next().ok_or(BAD)?, w.next());
    if w.next().is_some() {
        return Err(BAD);
    }
    match (verb, a) {
        ("sd", Some(p)) => path_ok(p).map(C6Up::Sd),
        ("usb", Some(n)) => n.parse().ok().filter(|&n| n > 0).map(C6Up::Usb).ok_or(BAD),
        ("abort", None) => Ok(C6Up::Abort),
        ("status", None) => Ok(C6Up::Status),
        _ => Err(BAD),
    }
}

/// Why an install cannot begin now (#938: each its own reason, so a reply says which): `installing` while one runs
/// (a word sent twice, or the card repair), `fs_busy` while another storage job holds the card window, `busy` while the
/// manager is not at rest (its boot check, a re-handshake, a ROM job).
pub fn refusal(installing: bool, window_open: bool, at_rest: bool) -> Option<&'static str> {
    if installing {
        Some("installing")
    } else if window_open {
        Some("fs_busy")
    } else if !at_rest {
        Some("busy")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words() {
        assert_eq!(parse("c6up sd /c6/fw.c6img"), Ok(C6Up::Sd("/c6/fw.c6img")));
        assert_eq!(parse("c6up usb 561712"), Ok(C6Up::Usb(561_712)));
        assert_eq!(parse("c6up abort"), Ok(C6Up::Abort));
        assert_eq!(parse("c6up status"), Ok(C6Up::Status));
        for bad in ["c6up", "c6up sd", "c6up sd c6/fw", "c6up sd /a/../b", "c6up usb 0", "c6up usb x", "c6up abort now"]
        {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(is_c6up("c6up nonsense") && !is_c6up("c6 info") && !is_c6up("fs data AAAA"));
    }

    /// #938: a second `c6up sd` while the first one writes said `busy`, as a manager still checking does; each cause
    /// now has its own reason, the running install first.
    #[test]
    fn each_refusal_says_why() {
        assert_eq!(refusal(true, true, true), Some("installing"));
        assert_eq!(refusal(true, false, false), Some("installing"));
        assert_eq!(refusal(false, true, true), Some("fs_busy"));
        assert_eq!(refusal(false, false, false), Some("busy"));
        assert_eq!(refusal(false, false, true), None);
    }
}
