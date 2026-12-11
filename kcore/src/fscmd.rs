//! The storage dev words' grammar (#836, the `sys-dev` image only; prod's console has no such verb):
//!
//! - `fs check [deep]`, `fs sum <path>`: read-only reports;
//! - `fs format blank|foreign|corrupt|ok`: destroys the card, naming the volume state it expects to destroy;
//! - `fs wipe blank|foreign|corrupt`: damages the card so that it is in that state (bench rows for "mount never writes");
//! - `fs rm <path>`: removes a file or an empty directory (an app is uninstalled file first);
//! - `fs put <len> <path>`, `fs data <base64> [<off>]` ..., `fs commit <sha256 hex>`, `fs abort`: an upload into the
//!   volume; a data line that names its offset may be sent again when its reply was lost (#734, #850);
//!   `fs append <len> <path>` in place of `put` adds the upload to the file's end (a file over the staging memory).
//!
//! A path is absolute, `[a-z0-9._-]` components: what an app id, the layout's directories and a test file need.
use lichen_abi::svc::blk::JOB_PATH_MAX;
use lichen_abi::svc::fs::Volume;

/// The most bytes one `fs data` line carries (its 88 base64 characters keep the line inside the console's 96).
pub const DATA_MAX: usize = 66;
/// The most bytes of a data line that names its offset (80 characters and up to 7 offset digits fit the 96).
pub const DATA_AT_MAX: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsCmd<'a> {
    Check {
        deep: bool,
    },
    Format(Volume),
    Wipe(Volume),
    Sum(&'a str),
    Remove(&'a str),
    Put {
        len: u32,
        path: &'a str,
    },
    /// `fs append <len> <path>` (#734): the upload goes at the end of the file, so a file larger than the staging
    /// memory arrives in pieces.
    Append {
        len: u32,
        path: &'a str,
    },
    /// `at`: the offset the line's bytes belong at, when it names one (a line sent twice then lands once).
    Data {
        bytes: [u8; DATA_MAX],
        len: usize,
        at: Option<u32>,
    },
    Commit([u8; 32]),
    Abort,
}

/// The id when `path` is where an app's image is installed (`/apps/<id>/app.elf`).
pub fn app_image(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/apps/")?.strip_suffix("/app.elf")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

/// The id when `path` is where a signed app package is uploaded (`/apps/<id>/app.pkg`, #640): its checked ELF is what
/// lands as `/apps/<id>/app.elf`.
pub fn app_package(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/apps/")?.strip_suffix("/app.pkg")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

/// `/apps/<id>/app.elf` into `out`; its length, None when it does not fit a job path.
pub fn elf_path(id: &str, out: &mut [u8; JOB_PATH_MAX]) -> Option<usize> {
    let mut n = 0;
    for part in ["/apps/", id, "/app.elf"] {
        out.get_mut(n..n + part.len())?.copy_from_slice(part.as_bytes());
        n += part.len();
    }
    Some(n)
}

/// Whether `line` is a storage dev command (well formed or not).
pub fn is_fs(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("fs"))
}

// No `&str` indexing here: its panic path would link the Debug formatting of strings, unicode tables and all, into a
// kernel image that has no room for them.
pub fn path_ok(p: &str) -> Result<&str, &'static str> {
    let rest = p.strip_prefix('/').filter(|_| p.len() <= JOB_PATH_MAX);
    let ok = rest.is_some_and(|r| {
        r.split('/').all(|c| {
            !matches!(c, "" | "." | "..")
                && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
        })
    });
    if ok {
        Ok(p)
    } else {
        Err("bad_path")
    }
}

fn volume(w: &str) -> Result<Volume, &'static str> {
    match w {
        "blank" => Ok(Volume::Blank),
        "foreign" => Ok(Volume::Foreign),
        "corrupt" => Ok(Volume::Corrupt),
        "ok" => Ok(Volume::Ok),
        _ => Err("bad_state"),
    }
}

fn sextet(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    }))
}

/// Standard base64 with padding.
fn base64(s: &str) -> Result<([u8; DATA_MAX], usize), &'static str> {
    const BAD: &str = "bad_data";
    let b = s.as_bytes();
    if b.is_empty() || !b.len().is_multiple_of(4) || b.len() / 4 * 3 > DATA_MAX {
        return Err(BAD);
    }
    let pad = b.iter().rev().take_while(|&&c| c == b'=').count();
    if pad > 2 {
        return Err(BAD);
    }
    let (mut out, mut n) = ([0u8; DATA_MAX], 0);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in &b[..b.len() - pad] {
        acc = acc << 6 | sextet(c).ok_or(BAD)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out[n] = (acc >> bits) as u8;
            n += 1;
        }
    }
    Ok((out, n))
}

fn digest(s: &str) -> Result<[u8; 32], &'static str> {
    const BAD: &str = "bad_digest";
    let b = s.as_bytes();
    if b.len() != 64 {
        return Err(BAD);
    }
    let nibble = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
        *o = nibble(pair[0]).ok_or(BAD)? << 4 | nibble(pair[1]).ok_or(BAD)?;
    }
    Ok(out)
}

/// One line that `is_fs`; the error is the reply's `reason=`.
pub fn parse(line: &str) -> Result<FsCmd<'_>, &'static str> {
    const BAD: &str = "bad_fs_cmd";
    let mut w = line.split(' ');
    if w.next() != Some("fs") {
        return Err(BAD);
    }
    let verb = w.next().ok_or(BAD)?;
    let (a, b) = (w.next(), w.next());
    if w.next().is_some() {
        return Err(BAD);
    }
    match (verb, a, b) {
        ("check", None, None) => Ok(FsCmd::Check { deep: false }),
        ("check", Some("deep"), None) => Ok(FsCmd::Check { deep: true }),
        ("format", Some(state), None) => volume(state).map(FsCmd::Format),
        ("wipe", Some(state), None) => match volume(state)? {
            Volume::Ok => Err("bad_state"),
            v => Ok(FsCmd::Wipe(v)),
        },
        ("sum", Some(p), None) => path_ok(p).map(FsCmd::Sum),
        ("rm", Some(p), None) => path_ok(p).map(FsCmd::Remove),
        ("put", Some(len), Some(p)) => {
            let len = len.parse().map_err(|_| BAD)?;
            Ok(FsCmd::Put { len, path: path_ok(p)? })
        }
        ("append", Some(len), Some(p)) => {
            let len = len.parse().map_err(|_| BAD)?;
            Ok(FsCmd::Append { len, path: path_ok(p)? })
        }
        ("data", Some(d), None) => base64(d).map(|(bytes, len)| FsCmd::Data { bytes, len, at: None }),
        ("data", Some(d), Some(at)) => {
            let at = at.parse().ok().filter(|_| at.len() <= 7).ok_or(BAD)?;
            match base64(d)? {
                (bytes, len) if len <= DATA_AT_MAX => Ok(FsCmd::Data { bytes, len, at: Some(at) }),
                _ => Err("bad_data"),
            }
        }
        ("commit", Some(d), None) => digest(d).map(FsCmd::Commit),
        ("abort", None, None) => Ok(FsCmd::Abort),
        _ => Err(BAD),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;

    #[test]
    fn the_words() {
        assert_eq!(parse("fs check"), Ok(FsCmd::Check { deep: false }));
        assert_eq!(parse("fs check deep"), Ok(FsCmd::Check { deep: true }));
        assert_eq!(parse("fs format foreign"), Ok(FsCmd::Format(Volume::Foreign)));
        assert_eq!(parse("fs wipe corrupt"), Ok(FsCmd::Wipe(Volume::Corrupt)));
        assert!(parse("fs wipe ok").is_err() && parse("fs wipe").is_err());
        assert_eq!(parse("fs sum /apps/a/app.elf"), Ok(FsCmd::Sum("/apps/a/app.elf")));
        assert_eq!(parse("fs put 900 /data/x"), Ok(FsCmd::Put { len: 900, path: "/data/x" }));
        assert_eq!(parse("fs append 900 /c6/fw.c6img"), Ok(FsCmd::Append { len: 900, path: "/c6/fw.c6img" }));
        assert!(parse("fs append x /a").is_err() && parse("fs append 9").is_err());
        assert_eq!(parse("fs abort"), Ok(FsCmd::Abort));
        assert_eq!(parse("fs rm /apps/a/app.elf"), Ok(FsCmd::Remove("/apps/a/app.elf")));
        assert!(parse("fs rm /").is_err() && parse("fs rm apps").is_err());
        for bad in [
            "fs",
            "fs format",
            "fs format failed",
            "fs format everything",
            "fs sum apps/a",
            "fs sum /",
            "fs sum /a/../b",
            "fs sum /a//b",
            "fs sum /A",
            "fs put x /a",
            "fs put 4294967296 /a",
            "fs check now",
            "fs put 1 /a b",
            "fs commit 00",
            "fsx check",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(is_fs("fs nonsense") && !is_fs("fsx") && !is_fs("setting get a"));
    }

    #[test]
    fn only_an_installed_image_path_names_an_app() {
        let mut out = [0u8; JOB_PATH_MAX];
        let n = elf_path("hello", &mut out).unwrap();
        assert_eq!(&out[..n], b"/apps/hello/app.elf");
        assert_eq!(app_image(core::str::from_utf8(&out[..n]).unwrap()), Some("hello"));
        assert_eq!(elf_path(&"x".repeat(JOB_PATH_MAX), &mut out), None);
        assert_eq!(app_package("/apps/hello/app.pkg"), Some("hello"));
        for other in ["/apps/app.pkg", "/apps//app.pkg", "/apps/a/b/app.pkg", "/apps/a/app.elf", "/data/a/app.pkg"] {
            assert_eq!(app_package(other), None, "{other}");
        }
        assert_eq!(app_image("/apps/hello/app.elf"), Some("hello"));
        for other in ["/apps/app.elf", "/apps//app.elf", "/apps/a/b/app.elf", "/apps/a/app.elf.new", "/data/a/app.elf"]
        {
            assert_eq!(app_image(other), None, "{other}");
        }
    }

    #[test]
    fn data_lines_decode_and_a_full_line_fits_the_console() {
        let data = |s: &str| match parse(s) {
            Ok(FsCmd::Data { bytes, len, .. }) => Ok(bytes[..len].to_vec()),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e),
        };
        assert_eq!(data("fs data Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(data("fs data Zm9vYg==").unwrap(), b"foob");
        assert_eq!(data("fs data Zm9vYmE=").unwrap(), b"fooba");
        assert_eq!(data("fs data +/8A").unwrap(), [0xFB, 0xFF, 0x00]);
        for bad in ["fs data Zm9", "fs data Zm9v!mFy", "fs data ====", "fs data Zm=v"] {
            assert_eq!(data(bad), Err("bad_data"), "{bad}");
        }
        let full: String = "fs data ".chars().chain(core::iter::repeat_n('A', DATA_MAX / 3 * 4)).collect();
        assert!(full.len() <= crate::console::LINE_MAX);
        assert_eq!(data(&full).unwrap().len(), DATA_MAX);
        let over: String = "fs data ".chars().chain(core::iter::repeat_n('A', DATA_MAX / 3 * 4 + 4)).collect();
        assert_eq!(data(&over), Err("bad_data"));
        assert_eq!(parse(&["fs commit ", &"0f".repeat(32)].concat()), Ok(FsCmd::Commit([0x0F; 32])));
        // #734: a data line with its offset fits the console's line at the largest offset an upload has
        let b64: String = core::iter::repeat_n('A', DATA_AT_MAX / 3 * 4).collect();
        let at = ["fs data ", &b64, " 5242880"].concat();
        assert!(at.len() <= crate::console::LINE_MAX);
        assert!(matches!(parse(&at), Ok(FsCmd::Data { len: DATA_AT_MAX, at: Some(5_242_880), .. })));
        assert_eq!(parse(&[&full, " 0"].concat()), Err("bad_data"), "66 bytes and an offset do not fit");
        assert!(parse("fs data Zm9v x").is_err() && parse("fs data Zm9v 12345678").is_err());
    }
}
