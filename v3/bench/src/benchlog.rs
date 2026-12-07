//! The `--- lichen-bench` lines in the owner's serial log (`tail -f ~/badge-logs/badge-serial.log` on the flash host):
//! a start and an end marker around every badge-touching command, one summary per esptool step and one line per loop
//! cycle. The serial output itself is mirrored there by the flash-host helper (`--- v3 <mode>` markers), as
//! `load_ram_run.py` does. Everything goes through [`log`], which builds the text; [`Transport::log_line`] is the only
//! writer.
//!
//! Never in a line: the port, host names, IP or MAC addresses, tokens. The text is the subcommand, flash offsets and
//! sizes, slot names, verdicts and timings; MAC-shaped tokens are masked and anything outside printable ASCII is
//! replaced, so a file name cannot smuggle a second line in.
use crate::transport::{mask_mac, Transport};

pub const PREFIX: &str = "--- lichen-bench ";

/// The sanitised line for `text`: prefixed, printable ASCII, MACs masked, at most 240 bytes.
pub fn line(text: &str) -> String {
    let masked = String::from_utf8_lossy(&mask_mac(text.as_bytes())).into_owned();
    let clean: String = masked.chars().map(|c| if (' '..='~').contains(&c) { c } else { '_' }).collect();
    let mut l = format!("{PREFIX}{clean}");
    l.truncate(240);
    l
}

/// Append `text` to the serial log. A failure is reported, never fatal: the bench job itself goes on.
pub fn log(t: &mut dyn Transport, text: &str) {
    if let Err(e) = t.log_line(&line(text)) {
        eprintln!("lichen-bench: could not write the serial log: {e}");
    }
}

/// A file named on the command line, as it may appear in the log: its base name only.
pub fn file_name(p: &std::path::Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "-".into())
}

/// Home-directory roots whose paths name the bench host's user; a saved log keeps only the file's base name.
const HOST_ROOTS: [&str; 3] = ["/home/", "/Users/", "/root/"];

/// The characters a path ends at.
const PATH_END: &str = "'\"`()[]{}<>|,;=";

/// Whether a home root at byte `i` starts a path: not preceded by a path character, so a root inside a longer path
/// (`/mnt/home/x`, `dir=/srv/root/x`) is not the host's home, while any other neighbour (`:`, `[`, `@`, ...) is a
/// boundary. A run of `/` before the root is judged by the character before the run (`file:///home/u/x`,
/// `'//home/u'`, ` //home/u` strip; `/mnt//home/x` stays).
fn root_at_boundary(log: &str, i: usize) -> bool {
    let before = &log[..i];
    let path_char = |c: char| c.is_alphanumeric() || "/._-".contains(c);
    let unslashed = before.trim_end_matches('/');
    if unslashed.len() < before.len() && unslashed.chars().next_back().is_none_or(|c| !path_char(c)) {
        return true;
    }
    before.chars().next_back().is_none_or(|c| !path_char(c))
}

/// A cargo registry's source dir: the path after it (crate, version, file) names no host and helps a panic report.
const REGISTRY: &str = "/.cargo/registry/src/";

/// `log` as a `--log` file may hold it (#711 L1): every path that starts with a home root (esptool's
/// `Loading '/home/...'`) cut down to its base name, or for a cargo registry source to its crate path, so a capture
/// committed as a fixture carries no host user or layout.
pub fn strip_host_paths(log: &str) -> String {
    let mut out = String::with_capacity(log.len());
    let mut i = 0;
    while i < log.len() {
        let rest = &log[i..];
        match HOST_ROOTS.iter().find(|r| rest.starts_with(*r) && root_at_boundary(log, i)) {
            Some(root) => {
                let end = rest.find(|c: char| c.is_whitespace() || PATH_END.contains(c)).unwrap_or(rest.len());
                out.push_str(&home_path_remainder(root, &rest[root.len()..end]));
                i += end;
            }
            None => {
                let c = rest.chars().next().expect("i < len");
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// What is kept of a path below a home root: the crate path for a registry source, else the base name; a bare root
/// (`/home/`) becomes `-`.
fn home_path_remainder(root: &str, tail: &str) -> String {
    // below /home/ and /Users/ the first segment is the user name: never kept, so a bare home dir (`/home/u/`) is `-`
    let tail = if root == "/root/" { tail } else { tail.split_once('/').map_or("", |(_, t)| t) };
    let reg = REGISTRY.trim_start_matches('/');
    if let Some(at) = tail.find(reg) {
        // skip the registry's index dir (`index.crates.io-<hash>/`): keep `<crate>-<version>/<file>:<line>`
        let after = &tail[at + reg.len()..];
        if let Some((_, krate)) = after.split_once('/') {
            if !krate.is_empty() {
                return krate.to_string();
            }
        }
    }
    tail.rsplit('/').find(|s| !s.is_empty()).unwrap_or("-").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_prefixed_clean_and_short() {
        assert_eq!(line("run start"), "--- lichen-bench run start");
        assert_eq!(line("x\ny\u{1b}z"), "--- lichen-bench x_y_z");
        assert_eq!(line("peer 00:11:22:33:44:55"), "--- lichen-bench peer xx:xx:xx:xx:xx:xx");
        assert_eq!(line(&"a".repeat(500)).len(), 240);
        assert!(crate::remote::log_text_ok(&line("\u{0}\u{7f}")));
    }

    #[test]
    fn saved_logs_keep_no_host_path() {
        let log = "Loading '/home/someone/badge/v3/image.bin' to RAM...\nfrom /Users/x/b/k.bin, /root/a/b\n";
        assert_eq!(strip_host_paths(log), "Loading 'image.bin' to RAM...\nfrom k.bin, b\n");
        assert_eq!(strip_host_paths("CHECK disp.fb PASS addr=0x48410000"), "CHECK disp.fb PASS addr=0x48410000");
        assert_eq!(strip_host_paths("at /home/"), "at -");
        assert_eq!(strip_host_paths("at /home/u"), "at -");
        assert_eq!(strip_host_paths("at /home/u/"), "at -");
        assert_eq!(strip_host_paths("HOME=/Users/u"), "HOME=-");
        assert_eq!(strip_host_paths("HOME=/home/u/ x"), "HOME=- x");
        assert_eq!(strip_host_paths("/home/u/k.bin start"), "k.bin start");
        assert_eq!(strip_host_paths("(/root/a/b)"), "(b)");
    }

    #[test]
    fn a_home_root_counts_only_at_the_start_of_a_path() {
        assert_eq!(strip_host_paths("/mnt/home/x"), "/mnt/home/x");
        assert_eq!(strip_host_paths("dir=/srv/root/x"), "dir=/srv/root/x");
        assert_eq!(strip_host_paths("dir=/root/x"), "dir=x");
        assert_eq!(strip_host_paths("a/home/b ü"), "a/home/b ü");
        assert_eq!(strip_host_paths("x.home/b _/root/c"), "x.home/b _/root/c");
    }

    #[test]
    fn any_other_neighbour_is_a_boundary() {
        assert_eq!(strip_host_paths("PATH=a:/home/u/b"), "PATH=a:b");
        assert_eq!(strip_host_paths("file:///home/u/x"), "file://x");
        assert_eq!(strip_host_paths("//home/u/x"), "/x");
        assert_eq!(strip_host_paths("a:/home/u/x"), "a:x");
        assert_eq!(strip_host_paths("/mnt//home/x"), "/mnt//home/x");
        assert_eq!(strip_host_paths(" //home/u/x"), " /x");
        assert_eq!(strip_host_paths("'//home/u/x'"), "'/x'");
        assert_eq!(strip_host_paths("[/home/u/x]"), "[x]");
        assert_eq!(strip_host_paths("{/Users/u/x} <@/root/u/y>|z"), "{x} <@y>|z");
    }

    #[test]
    fn a_registry_panic_keeps_its_crate_path() {
        let p =
            "panicked at /home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/serde-1.0.219/src/de.rs:12:5:";
        assert_eq!(strip_host_paths(p), "panicked at serde-1.0.219/src/de.rs:12:5:");
    }

    #[test]
    fn only_the_base_name_of_a_file() {
        assert_eq!(file_name(std::path::Path::new("/home/someone/build/kernel.bin")), "kernel.bin");
    }
}
