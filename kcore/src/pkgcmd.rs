//! The app package console words (#640, a `sys-dev` image: a person or the bench at the USB console): the publisher
//! trust store the install checks signed packages against (`apppkg::TrustStore`).
//!
//! - `pkg list`: the trusted publishers' ids;
//! - `pkg add <64 hex>`: trust the Ed25519 public key (the id is the first 8 bytes of its SHA-256);
//! - `pkg remove <16 hex>`: stop trusting publisher `<id>`;
//! - `pkg clear`: trust nobody.
//! - `pkg app info <id>`: the installed app's record (versions, publisher, grants) and its ELF's length and CRC;
//! - `pkg app remove <id>`: write the tombstone record (the version floor stays), then remove the ELF (refused while the
//!   app runs); one whose record does not decode goes completely. `pkg app forget <id>` clears a tombstone, and with it the
//!   floor.
//!
//! Installing is `fs put <len> /apps/<id>/app.pkg` (then data, commit): the signature, version floor and publisher rule
//! decide, and the grants are printed before the install's first write.
//!
//! The store lives in memory (until reboot): a persistent store on the card is the user's to choose and is not written
//! here. These words only ever name publishers, never firmware keys: a firmware key is a kernel constant (`updsig`).
use crate::apppkg::ID_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PkgCmd<'a> {
    List,
    Add([u8; 32]),
    Remove([u8; ID_LEN]),
    Clear,
    AppInfo(&'a str),
    AppRemove(&'a str),
    /// Clears a removed app's tombstone (and with it the version floor): the dev console only.
    AppForget(&'a str),
}

pub fn is_pkg(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("pkg"))
}

/// `N` bytes from exactly `2 * N` hex digits (either case).
pub fn hex_bytes<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.as_bytes();
    if b.len() != 2 * N {
        return None;
    }
    let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; N];
    for (o, p) in out.iter_mut().zip(b.chunks(2)) {
        *o = nib(p[0])? << 4 | nib(p[1])?;
    }
    Some(out)
}

fn app_id(id: &str) -> Result<&str, &'static str> {
    (crate::procman::sd_name_ok(id) && !id.starts_with('.')).then_some(id).ok_or("bad_app_id")
}

/// One line that `is_pkg`; the error is the reply's `reason=`.
pub fn parse(line: &str) -> Result<PkgCmd<'_>, &'static str> {
    const BAD: &str = "bad_pkg_cmd";
    let mut w = line.split(' ');
    if w.next() != Some("pkg") {
        return Err(BAD);
    }
    let words = [w.next(), w.next(), w.next(), w.next()];
    if w.next().is_some() {
        return Err(BAD);
    }
    match words {
        [Some("list"), None, None, None] => Ok(PkgCmd::List),
        [Some("clear"), None, None, None] => Ok(PkgCmd::Clear),
        [Some("add"), Some(k), None, None] => hex_bytes::<32>(k).map(PkgCmd::Add).ok_or("bad_key"),
        [Some("remove"), Some(i), None, None] => hex_bytes::<ID_LEN>(i).map(PkgCmd::Remove).ok_or("bad_id"),
        [Some("app"), Some("info"), Some(id), None] => app_id(id).map(PkgCmd::AppInfo),
        [Some("app"), Some("remove"), Some(id), None] => app_id(id).map(PkgCmd::AppRemove),
        [Some("app"), Some("forget"), Some(id), None] => app_id(id).map(PkgCmd::AppForget),
        _ => Err(BAD),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn the_words() {
        let key = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
        let Ok(PkgCmd::Add(k)) = parse(&std::format!("pkg add {key}")) else { panic!() };
        assert_eq!((k[0], k[15], k[31]), (0x00, 0xff, 0xff));
        assert_eq!(parse("pkg list"), Ok(PkgCmd::List));
        assert_eq!(parse("pkg clear"), Ok(PkgCmd::Clear));
        assert_eq!(parse("pkg remove 0102030405060708"), Ok(PkgCmd::Remove([1, 2, 3, 4, 5, 6, 7, 8])));
        for bad in ["pkg", "pkg list now", "pkg add", "pkg remove", "pkg clear x", "pkg trust", "pkg add 00 11"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse("pkg add 00"), Err("bad_key"));
        assert_eq!(parse(&std::format!("pkg add {}g", &key[1..])), Err("bad_key"));
        assert_eq!(parse("pkg remove 01"), Err("bad_id"));
        assert_eq!(parse("pkg app info tetris"), Ok(PkgCmd::AppInfo("tetris")));
        assert_eq!(parse("pkg app remove tetris"), Ok(PkgCmd::AppRemove("tetris")));
        assert_eq!(parse("pkg app forget tetris"), Ok(PkgCmd::AppForget("tetris")));
        assert!(parse("pkg app forget").is_err());
        for bad in ["pkg app", "pkg app info", "pkg app info a b", "pkg app list", "pkg app remove"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(parse("pkg app info ../x"), Err("bad_app_id"));
        assert_eq!(parse("pkg app remove a/b"), Err("bad_app_id"));
        assert_eq!(parse("pkg app remove .."), Err("bad_app_id"));
        assert!(std::format!("pkg add {key}").len() <= crate::console::LINE_MAX);
        assert!(is_pkg("pkg x") && !is_pkg("pkgx") && !is_pkg("fs check"));
    }
}
