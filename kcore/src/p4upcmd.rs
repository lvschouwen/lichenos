//! The P4 slot update's console words (#640; a `sys-dev` image with the C6 manager: a person or the bench at the USB
//! console, the physical access the trust model allows). Below them is the transport-free writer (`p4up`) and the
//! kernel's update, which a later updater drives the same way.
//!
//! - `p4up put <hex>` (a chunk of at most `PUT_MAX` bytes, repeated) then `p4up verify`: the signed manifest (#866,
//!   `updsig`: the manifest then its Ed25519 signature) gathered and verified against the kernel's trusted keys and the
//!   installed version. It names the length and SHA-256 of the slot image, the C6 image and the C6 stage; no start
//!   below is accepted without a verified manifest. `p4up clear` drops a partial gathering;
//! - `p4up sd <path>`: write the slot image at `<path>` on the card into the P4 slot the kernel did not boot from;
//! - `p4up usb`: the same from a USB upload, in windows the badge asks for with `p4up want off=<n> len=<m>`, each sent
//!   as `fs data <base64>` lines and `fs commit <sha256 of the window>`;
//! - `p4up c6 sd <path>`, `p4up c6 usb <len>`: once the P4 slot is written, the C6 bundle its pair needs (the C6
//!   install, #734); TRIAL is set only when that install succeeded;
//! - `p4up abort`, `p4up status`.
use crate::jobpath::path_ok;

/// The most bytes one `put` line carries (a console line is 96 bytes: `p4up put ` and 2 hex digits per byte).
pub const PUT_MAX: usize = 40;

/// One decoded `put` chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub buf: [u8; PUT_MAX],
    pub n: usize,
}

impl Chunk {
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.n]
    }
}

fn chunk_hex(s: &str) -> Option<Chunk> {
    let b = s.as_bytes();
    if b.is_empty() || !b.len().is_multiple_of(2) || b.len() > 2 * PUT_MAX {
        return None;
    }
    let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut buf = [0u8; PUT_MAX];
    for (o, p) in buf.iter_mut().zip(b.chunks(2)) {
        *o = nib(p[0])? << 4 | nib(p[1])?;
    }
    Some(Chunk { buf, n: b.len() / 2 })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P4Up<'a> {
    /// One chunk of the signed manifest (bytes decoded into `buf`, `n` of them).
    Put(Chunk),
    Verify,
    Clear,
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
        [Some("put"), Some(h), None, None] => chunk_hex(h).map(P4Up::Put).ok_or("bad_hex"),
        [Some("verify"), None, None, None] => Ok(P4Up::Verify),
        [Some("clear"), None, None, None] => Ok(P4Up::Clear),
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

    #[test]
    fn the_words() {
        let line = std::format!("p4up put {}", "ab".repeat(PUT_MAX));
        assert!(line.len() <= crate::console::LINE_MAX);
        let Ok(P4Up::Put(c)) = parse(&line) else { panic!() };
        assert_eq!((c.n, c.bytes()[0], c.bytes()[PUT_MAX - 1]), (PUT_MAX, 0xab, 0xab));
        assert_eq!(parse("p4up verify"), Ok(P4Up::Verify));
        assert_eq!(parse("p4up clear"), Ok(P4Up::Clear));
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
            "p4up put",
            "p4up verify now",
            "p4up expect 10 00",
            "p4up c6",
            "p4up c6 usb 0",
            "p4up c6 sd",
            "p4up abort now",
            "p4up status x y z w",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse("p4up put abc"), Err("bad_hex"));
        assert_eq!(parse("p4up put zz"), Err("bad_hex"));
        assert_eq!(parse(&std::format!("p4up put {}", "00".repeat(PUT_MAX + 1))), Err("bad_hex"));
        assert!(is_p4up("p4up nonsense") && !is_p4up("c6up status") && !is_p4up("p4upx"));
    }
}
