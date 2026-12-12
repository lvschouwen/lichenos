//! The absolute-path rule for the card's job paths (`[a-z0-9._-]` components, at most `JOB_PATH_MAX` bytes). A neutral
//! module: prod code (the updater's install request) validates paths with it, and the sys-dev image guard
//! (check.sh, #757) treats every `fscmd::` symbol in a prod image as a dev command leaking in.
use lichen_abi::svc::blk::JOB_PATH_MAX;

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
