//! The settings dev commands' grammar (#757, the `sys-dev` image only; prod's console has no such verb): a line
//! `setting get <key> [caps=<hex>]` or `setting set <key> <value> [caps=<hex>]`. The kernel sends each as a system
//! service request from a synthetic connection holding `caps` (0 when not given), so the bench can show both a refused
//! caller and a permitted one. The value is one token of printable ASCII, stored as its bytes.
use lichen_abi::svc::system::{PowerOp, KEY_MAX, VALUE_MAX};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetCmd<'a> {
    Get { key: &'a str, caps: u32 },
    Set { key: &'a str, value: &'a str, caps: u32 },
}

/// Whether `line` is a settings dev command (well formed or not): the dev console answers it, nothing else does.
pub fn is_setting(line: &str) -> bool {
    line == "setting" || line.starts_with("setting ")
}

/// Whether `line` is a power dev command (`power off`, `power reboot`; well formed or not).
pub fn is_power(line: &str) -> bool {
    line == "power" || line.starts_with("power ")
}

/// The op of a `power off` / `power reboot` line, or `bad_power`. The kernel books it through the system service as a
/// client holding the POWER capability would (the `sys-dev` image only).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn parse_power(line: &str) -> Result<PowerOp, &'static str> {
    match line {
        "power off" => Ok(PowerOp::PowerOff),
        "power reboot" => Ok(PowerOp::Reboot),
        _ => Err("bad_power"),
    }
}

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn caps(t: Option<&str>) -> Result<u32, &'static str> {
    match t {
        None => Ok(0),
        Some(t) => {
            let hex = t.strip_prefix("caps=").ok_or("bad_arg")?;
            let hex = hex.strip_prefix("0x").unwrap_or(hex);
            if hex.is_empty() || hex.len() > 8 {
                return Err("bad_caps");
            }
            u32::from_str_radix(hex, 16).map_err(|_| "bad_caps")
        }
    }
}

/// The command, or the reason a dev console reply names (`err reason=...`).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn parse(line: &str) -> Result<SetCmd<'_>, &'static str> {
    let mut t = line.split_ascii_whitespace();
    if t.next() != Some("setting") {
        return Err("unknown");
    }
    let verb = t.next().ok_or("missing_arg")?;
    let key = t.next().ok_or("missing_arg")?;
    if key.len() > KEY_MAX {
        return Err("bad_key");
    }
    let cmd = match verb {
        "get" => SetCmd::Get { key, caps: caps(t.next())? },
        "set" => {
            let value = t.next().ok_or("missing_arg")?;
            if value.len() > VALUE_MAX || !value.bytes().all(|b| b.is_ascii_graphic()) {
                return Err("bad_value");
            }
            SetCmd::Set { key, value, caps: caps(t.next())? }
        }
        _ => return Err("unknown"),
    };
    if t.next().is_some() {
        return Err("bad_arg");
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn power_lines_parse_and_nothing_else_does() {
        assert!(is_power("power off") && is_power("power") && !is_power("powers"));
        assert_eq!(parse_power("power off"), Ok(PowerOp::PowerOff));
        assert_eq!(parse_power("power reboot"), Ok(PowerOp::Reboot));
        for bad in ["power", "power sleep", "power off now", "power  ", "power OFF"] {
            assert_eq!(parse_power(bad), Err("bad_power"), "{bad}");
        }
    }

    #[test]
    fn get_and_set_with_and_without_caps() {
        assert_eq!(parse("setting get ui.theme"), Ok(SetCmd::Get { key: "ui.theme", caps: 0 }));
        assert_eq!(parse("setting get net.wifi.psk caps=80"), Ok(SetCmd::Get { key: "net.wifi.psk", caps: 0x80 }));
        assert_eq!(
            parse("setting set display.brightness 70 caps=0x4"),
            Ok(SetCmd::Set { key: "display.brightness", value: "70", caps: 4 })
        );
        assert_eq!(parse("setting  set  a.b  v"), Ok(SetCmd::Set { key: "a.b", value: "v", caps: 0 }));
    }

    #[test]
    fn refusals() {
        for (l, why) in [
            ("setting", "missing_arg"),
            ("setting get", "missing_arg"),
            ("setting set a.b", "missing_arg"),
            ("setting del a.b", "unknown"),
            ("settings get a.b", "unknown"),
            ("setting get a.b caps=xyz", "bad_caps"),
            ("setting get a.b caps=", "bad_caps"),
            ("setting get a.b caps=123456789", "bad_caps"),
            ("setting get a.b 4", "bad_arg"),
            ("setting set a.b v caps=4 extra", "bad_arg"),
        ] {
            assert_eq!(parse(l), Err(why), "{l}");
        }
        let long = std::format!("setting get {}", "k".repeat(KEY_MAX + 1));
        assert_eq!(parse(&long), Err("bad_key"));
        assert!(is_setting("setting") && is_setting("setting get x") && !is_setting("settings") && !is_setting("ps"));
    }
}
