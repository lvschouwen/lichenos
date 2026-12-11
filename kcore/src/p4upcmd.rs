//! The P4 slot update's console words (#640; a `sys-dev` image with the C6 manager: a person or the bench at the USB
//! console, the physical access the trust model allows). Below them is the transport-free writer (`p4up`) and the
//! kernel's update, which a later updater drives the same way.
//!
//! - `p4up expect <len> <sha256>`: the slot image's length and SHA-256 (64 hex digits), for the next start (a separate
//!   word: a card path and the digest do not fit one console line);
//! - `p4up sd <path>`: write the slot image at `<path>` on the card into the P4 slot the kernel did not boot from;
//! - `p4up usb`: the same from a USB upload, in windows the badge asks for with `p4up want off=<n> len=<m>`, each sent
//!   as `fs data <base64>` lines and `fs commit <sha256 of the window>`;
//! - `p4up c6 sd <path>`, `p4up c6 usb <len>`: once the P4 slot is written, the C6 bundle its pair needs (the C6
//!   install, #734); TRIAL is set only when that install succeeded;
//! - `p4up abort`, `p4up status`.
use crate::fscmd::path_ok;
use crate::p4up::Expect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P4Up<'a> {
    Expect(Expect),
    Sd(&'a str),
    Usb,
    C6Sd(&'a str),
    C6Usb(u32),
    Abort,
    Status,
}

/// Whether `line` is a P4 update word (well formed or not).
pub fn is_p4up(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("p4up"))
}

/// 64 hex digits, either case.
pub fn sha256_hex(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; 32];
    for (o, p) in out.iter_mut().zip(b.chunks(2)) {
        *o = nib(p[0])? << 4 | nib(p[1])?;
    }
    Some(out)
}

/// One line that `is_p4up`; the error is the reply's `reason=`.
pub fn parse(line: &str) -> Result<P4Up<'_>, &'static str> {
    const BAD: &str = "bad_p4up_cmd";
    let mut w = line.split(' ');
    if w.next() != Some("p4up") {
        return Err(BAD);
    }
    let words: [Option<&str>; 4] = [w.next(), w.next(), w.next(), w.next()];
    if w.next().is_some() {
        return Err(BAD);
    }
    let len = |n: &str| n.parse().ok().filter(|&n: &u32| n > 0).ok_or(BAD);
    match words {
        [Some("expect"), Some(n), Some(h), None] => {
            Ok(P4Up::Expect(Expect { len: len(n)?, sha256: sha256_hex(h).ok_or("bad_sha256")? }))
        }
        [Some("sd"), Some(p), None, None] => path_ok(p).map(P4Up::Sd),
        [Some("usb"), None, None, None] => Ok(P4Up::Usb),
        [Some("c6"), Some("sd"), Some(p), None] => path_ok(p).map(P4Up::C6Sd),
        [Some("c6"), Some("usb"), Some(n), None] => Ok(P4Up::C6Usb(len(n)?)),
        [Some("abort"), None, None, None] => Ok(P4Up::Abort),
        [Some("status"), None, None, None] => Ok(P4Up::Status),
        _ => Err(BAD),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    const SHA: &str = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";

    #[test]
    fn the_words() {
        let mut sha256 = [0u8; 32];
        for (i, b) in sha256.iter_mut().enumerate() {
            *b = (i as u8 % 16) * 0x11;
        }
        let line = std::format!("p4up expect 1869380 {SHA}");
        assert_eq!(parse(&line), Ok(P4Up::Expect(Expect { len: 1_869_380, sha256 })));
        assert!(line.len() <= crate::console::LINE_MAX);
        assert_eq!(parse("p4up sd /up/kernel.slot.bin"), Ok(P4Up::Sd("/up/kernel.slot.bin")));
        assert_eq!(parse("p4up usb"), Ok(P4Up::Usb));
        assert_eq!(parse("p4up c6 sd /up/fw.c6img"), Ok(P4Up::C6Sd("/up/fw.c6img")));
        assert_eq!(parse("p4up c6 usb 561712"), Ok(P4Up::C6Usb(561_712)));
        assert_eq!(parse("p4up abort"), Ok(P4Up::Abort));
        assert_eq!(parse("p4up status"), Ok(P4Up::Status));
        for bad in [
            "p4up",
            "p4up sd",
            "p4up sd up/k",
            "p4up sd /a/../b",
            "p4up usb 5",
            "p4up expect 0 00",
            "p4up expect 10",
            "p4up c6",
            "p4up c6 usb 0",
            "p4up c6 sd",
            "p4up abort now",
            "p4up status x y z w",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse(&std::format!("p4up expect 10 {}", &SHA[1..])), Err("bad_sha256"));
        assert_eq!(parse(&std::format!("p4up expect 10 {}g", &SHA[1..])), Err("bad_sha256"));
        assert!(is_p4up("p4up nonsense") && !is_p4up("c6up status") && !is_p4up("p4upx"));
    }
}
