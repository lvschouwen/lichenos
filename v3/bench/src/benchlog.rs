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
    fn only_the_base_name_of_a_file() {
        assert_eq!(file_name(std::path::Path::new("/home/someone/build/kernel.bin")), "kernel.bin");
    }
}
