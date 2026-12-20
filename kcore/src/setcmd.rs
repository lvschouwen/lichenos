//! The settings dev commands' grammar (#757, the `sys-dev` image only; prod's console has no such verb): a line
//! `setting get <key> [caps=<hex>]` or `setting set <key> <value> [caps=<hex>]`. The kernel sends each as a system
//! service request from a synthetic connection holding `caps` (0 when not given), so the bench can show both a refused
//! caller and a permitted one. The value is one token of printable ASCII, stored as its bytes.
use lichen_abi::svc::system::{PowerOp, TimeSource, KEY_MAX, VALUE_MAX};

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
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn parse_power(line: &str) -> Result<PowerOp, &'static str> {
    match line {
        "power off" => Ok(PowerOp::PowerOff),
        "power reboot" => Ok(PowerOp::Reboot),
        _ => Err("bad_power"),
    }
}

/// A wall clock dev command (#764): `time get` or `time set <unix seconds> <manual|net|netauth> [caps=<hex>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeCmd {
    Get,
    /// `time lp` / `time lp arm` (#764 spike): the LP SRAM and LP timer evidence for a clock that survives a reset; `arm`
    /// writes the store.
    Lp {
        arm: bool,
    },
    Set {
        utc_s: u64,
        source: TimeSource,
        uncertainty_us: u64,
        caps: u32,
    },
}

/// Whether `line` is a wall clock dev command (well formed or not).
#[inline]
pub fn is_time(line: &str) -> bool {
    line == "time" || line.starts_with("time ")
}

/// The command of a `time` line, or the reason. The uncertainty is the source's: what a person types is good to a few
/// seconds, a network answer to a fraction of one.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn parse_time(line: &str) -> Result<TimeCmd, &'static str> {
    let mut t = line.split_ascii_whitespace();
    if t.next() != Some("time") {
        return Err("unknown");
    }
    let cmd = match t.next().ok_or("missing_arg")? {
        "get" => TimeCmd::Get,
        "lp" => TimeCmd::Lp {
            arm: match t.next() {
                None => false,
                Some("arm") => true,
                Some(_) => return Err("bad_arg"),
            },
        },
        "set" => {
            let utc_s = t.next().ok_or("missing_arg")?.parse().map_err(|_| "bad_time")?;
            let (source, uncertainty_us) = match t.next().ok_or("missing_arg")? {
                "manual" => (TimeSource::Manual, 2_000_000),
                "net" => (TimeSource::Network, 500_000),
                "netauth" => (TimeSource::NetworkAuth, 100_000),
                _ => return Err("bad_source"),
            };
            TimeCmd::Set { utc_s, source, uncertainty_us, caps: caps(t.next())? }
        }
        _ => return Err("unknown"),
    };
    if t.next().is_some() {
        return Err("bad_arg");
    }
    Ok(cmd)
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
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
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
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
    fn the_lp_evidence_words() {
        assert_eq!(parse_time("time lp"), Ok(TimeCmd::Lp { arm: false }));
        assert_eq!(parse_time("time lp arm"), Ok(TimeCmd::Lp { arm: true }));
        assert_eq!(parse_time("time lp disarm"), Err("bad_arg"));
        assert_eq!(parse_time("time lp arm x"), Err("bad_arg"));
    }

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
    fn time_lines_parse_with_the_source_s_uncertainty() {
        assert!(is_time("time get") && is_time("time") && !is_time("times"));
        assert_eq!(parse_time("time get"), Ok(TimeCmd::Get));
        assert_eq!(
            parse_time("time set 1800000000 netauth caps=200"),
            Ok(TimeCmd::Set {
                utc_s: 1_800_000_000,
                source: TimeSource::NetworkAuth,
                uncertainty_us: 100_000,
                caps: 0x200
            })
        );
        for (l, why) in [
            ("time", "missing_arg"),
            ("time set", "missing_arg"),
            ("time set 1800000000", "missing_arg"),
            ("time set soon manual", "bad_time"),
            ("time set 1800000000 rtc", "bad_source"),
            ("time get now", "bad_arg"),
            ("time reset", "unknown"),
        ] {
            assert_eq!(parse_time(l), Err(why), "{l}");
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
