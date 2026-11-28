//! The flash host, the badge's port and shell quoting.
//!
//! The port is data for the remote shell and the only device lichen-bench ever opens: it must be a
//! `/dev/serial/by-id/` path (a ttyUSB number moves on re-enumeration), never an Espressif USB-JTAG device (that is
//! the C6, 303a:1001) or the CP2102 of the Heltec peer, and it must be the port the owner wrote down as the badge in
//! `~/.config/why2025-badge/port`. A CH340 has no serial number, so that file is the only proof it is the badge.
use crate::error::{refused, usage, Result};
use std::path::PathBuf;

pub const BY_ID: &str = "/dev/serial/by-id/";
/// Fragments of by-id names that are never the P4: the C6's USB-Serial-JTAG and other boards' bridges.
const NEVER: &[&str] = &["espressif", "303a", "jtag", "cp210", "silicon_labs"];

/// `~/.config/why2025-badge/<name>` (XDG_CONFIG_HOME respected).
pub fn config_file(name: &str) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
    base.join("why2025-badge").join(name)
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// The first line of a config file, trimmed; None when the file is missing or empty.
pub fn read_config_line(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_file(name)).ok()?;
    let line = text.lines().next()?.trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// A port is accepted only when it is a plain by-id path, not a known non-P4 device and equal to `configured`.
pub fn validate_port(port: &str, configured: Option<&str>) -> Result<()> {
    let Some(name) = port.strip_prefix(BY_ID) else {
        return refused(format!("port '{port}' is not a {BY_ID}<name> path"));
    };
    if name.is_empty()
        || name.contains("..")
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    {
        return refused(format!("port '{port}' has characters outside [A-Za-z0-9_.:-]"));
    }
    let lower = name.to_ascii_lowercase();
    if let Some(bad) = NEVER.iter().find(|n| lower.contains(*n)) {
        return refused(format!(
            "port '{port}' looks like a non-P4 device ('{bad}'): the C6 and other boards are never touched"
        ));
    }
    match configured {
        None => refused("no badge port configured: write the P4's by-id path to ~/.config/why2025-badge/port"),
        Some(c) if c != port => refused(format!("port '{port}' is not the badge port in ~/.config/why2025-badge/port")),
        Some(_) => Ok(()),
    }
}

/// The ssh host: a plain name, so a host file reading `-oProxyCommand=...` never becomes an ssh option.
pub fn validate_host(host: &str) -> Result<()> {
    let ok = host.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        refused(format!("badge host '{host}' is not a plain host name"))
    }
}

/// The flash host from BADGE_HOST or `~/.config/why2025-badge/host`, validated.
pub fn flash_host() -> Result<String> {
    let host = std::env::var("BADGE_HOST").ok().or_else(|| read_config_line("host"));
    let Some(host) = host.map(|h| h.split_whitespace().collect::<String>()) else {
        return usage("no badge host: put its ssh name in ~/.config/why2025-badge/host (or BADGE_HOST)");
    };
    validate_host(&host)?;
    Ok(host)
}

/// Quote one word for a POSIX shell (the remote side). Plain words stay as they are.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:=@%+-,".contains(&b)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    #[test]
    fn the_configured_ch340_by_id_port_is_accepted() {
        assert_eq!(validate_port(P, Some(P)), Ok(()));
    }

    #[test]
    fn a_tty_number_is_refused() {
        assert!(validate_port("/dev/ttyUSB0", Some("/dev/ttyUSB0")).is_err());
    }

    #[test]
    fn the_c6_jtag_port_is_refused_even_when_configured() {
        let c6 = "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_00:00-if00";
        assert!(validate_port(c6, Some(c6)).is_err());
        let cp = "/dev/serial/by-id/usb-Silicon_Labs_CP2102_USB_to_UART-if00-port0";
        assert!(validate_port(cp, Some(cp)).is_err());
    }

    #[test]
    fn shell_metacharacters_and_traversal_are_refused() {
        for p in [
            "/dev/serial/by-id/x;reboot",
            "/dev/serial/by-id/x y",
            "/dev/serial/by-id/$(id)",
            "/dev/serial/by-id/../../sda",
            "/dev/serial/by-id/",
        ] {
            assert!(validate_port(p, Some(p)).is_err(), "{p}");
        }
    }

    #[test]
    fn a_port_other_than_the_configured_one_or_none_configured_is_refused() {
        assert!(validate_port(P, None).is_err());
        assert!(validate_port(P, Some("/dev/serial/by-id/usb-1a86_other")).is_err());
    }

    #[test]
    fn host_must_be_a_plain_name() {
        assert!(validate_host("flashpi").is_ok());
        assert!(validate_host("pi-4.lan").is_ok());
        for h in ["-oProxyCommand=x", "", "a b", "a;b", "a/b", ".x"] {
            assert!(validate_host(h).is_err(), "{h}");
        }
    }

    #[test]
    fn quoting_survives_a_shell() {
        assert_eq!(shell_quote("plain/word-1"), "plain/word-1");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
        let out =
            std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote("a'b $x `c`"))).output();
        if let Ok(out) = out {
            assert_eq!(String::from_utf8_lossy(&out.stdout), "a'b $x `c`");
        }
    }
}
