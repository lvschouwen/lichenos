//! The closed set of commands lichen-bench runs on the flash host, and [`render`], the one place their shell text is
//! built. Remote files have fixed names under `~/badge/v3/`; no caller-supplied path reaches the remote shell, and the
//! port (the only free-form word) is validated again and quoted here.
use crate::esptool::{self, Invocation};
use crate::port::{shell_quote, validate_port};

/// esptool and python in the flash host's venv (v2's `~/badge-venv`).
pub const VENV: &str = "\"$HOME\"/badge-venv/bin";
pub const DIR: &str = "\"$HOME\"/badge/v3";

/// The serial logger (tools/serial_log.py) closes the port while `<log>.pause` exists and confirms with `.paused`.
/// Ported from v2's PORT_PAUSE with one change: when the logger does not let go within 5 s the command is refused
/// (exit 75) instead of running with a warning, because two openers of the CH340 can reset the badge mid-write. The
/// pause is removed when the remote shell exits; a stale one is ignored by the logger after 10 minutes.
pub const PORT_PAUSE: &str = "P=\"$HOME\"/badge-logs/badge-serial.log; if pgrep -f '[s]erial_log.py' >/dev/null; then \
: > \"$P.pause\"; trap 'rm -f \"$P.pause\"' EXIT; i=0; while [ ! -e \"$P.paused\" ] && [ $i -lt 50 ]; do sleep 0.1; \
i=$((i+1)); done; [ -e \"$P.paused\" ] || { echo 'refusing: the serial logger did not release the port' >&2; exit 75; }; fi; ";
/// The remote exit code of a refused pause.
pub const PAUSE_REFUSED: i32 = 75;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemoteFile {
    /// Bytes about to be written to flash.
    Write,
    /// The partition table read from 0x8000.
    Table,
    /// A region read back from flash.
    Readback,
    /// A RAM image for load-ram.
    Image,
    /// The flash-host helper script.
    Capture,
}

impl RemoteFile {
    pub fn name(self) -> &'static str {
        match self {
            RemoteFile::Write => "write.bin",
            RemoteFile::Table => "table.bin",
            RemoteFile::Readback => "readback.bin",
            RemoteFile::Image => "load-ram.bin",
            RemoteFile::Capture => "capture.py",
        }
    }
    pub fn path(self) -> String {
        format!("{DIR}/{}", self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Load a RAM image through the ROM download mode, print its output, hard-reset at the end.
    LoadRam,
    /// Hard-reset (EN) into the flashed image and print its output; no reset at the end.
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub port: String,
    pub mode: CaptureMode,
    /// The whole run is cut off after this many seconds.
    pub secs: u32,
    /// No `lichen-v3 ` banner within this many seconds ends the run (a boot that never came up).
    pub boot_secs: u32,
    /// esptool's rate for the download-mode part.
    pub baud: u32,
    /// The UART rate the badge prints at after a hard reset (the ROM and the v3 stage leave 115200).
    pub console_baud: u32,
    /// Ignore the END line and run to the time limit.
    pub follow: bool,
    /// Prod mode (#659): a prod kernel never prints END. 0 = end at END; N = end N seconds after `kernel ready`.
    pub ready_secs: u32,
}

/// The serial log the owner follows on the flash host (`tail -f`); the logger writes it, lichen-bench appends
/// its own `--- lichen-bench` lines to it.
pub const SERIAL_LOG: &str = "\"$HOME\"/badge-logs/badge-serial.log";
/// The serial logger's client (tools/serial_log.py, installed by `badge.sh logger install`).
pub const LOGGER_CLIENT: &str = "\"$HOME\"/badge/serial_log.py";

/// A line for the owner's serial log: printable ASCII only, at most 240 bytes (built by `benchlog::line`).
pub fn log_text_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 240 && s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// A diag console command line (v3/kcore/src/console.rs): lowercase words, digits, `_` and `-`, one space between.
pub fn console_line_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && !s.starts_with(' ')
        && !s.ends_with(' ')
        && !s.contains("  ")
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_- ".contains(&b))
        && CONSOLE_VERBS.contains(&s.split(' ').next().unwrap_or(""))
}

/// The v3 diag console's commands (v3/kcore/src/console.rs): no other first word ever reaches the console.
pub const CONSOLE_VERBS: &[&str] =
    &["ver", "boot", "up", "clk", "mem", "ps", "ipc", "faults", "wdt", "help", "run", "kill"];

/// Standard base64 (the console line travels so through the remote shell, as v2's badge.sh sends it).
pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// Create `~/badge/v3` and `~/badge-logs`.
    Prepare,
    /// Write stdin to the file.
    Put(RemoteFile),
    /// Print the file.
    Get(RemoteFile),
    /// `sha256sum` of the file.
    Sha256(RemoteFile),
    /// One allowlisted esptool run, logger paused.
    Esptool(Invocation),
    /// The helper script, logger paused.
    Capture(Capture),
    /// Append one `HH:MM:SS <text>` line to the owner's serial log.
    LogLine(String),
    /// One diag console command through the running serial logger's socket (the logger keeps the port; nothing is
    /// paused). The reply ends at its `ok` line or after 1 s of quiet (an `err` line), at most 5 s.
    Console { port: String, line: String },
}

impl Remote {
    /// Whether the transport should show the remote output live (long runs).
    pub fn live(&self) -> bool {
        matches!(self, Remote::Capture(_) | Remote::Esptool(_))
    }
}

/// The remote shell text for `cmd`, or why it is refused.
pub fn render(cmd: &Remote) -> Result<String, String> {
    let mkdir = format!("mkdir -p {DIR} \"$HOME\"/badge-logs");
    Ok(match cmd {
        Remote::Prepare => mkdir,
        Remote::Put(f) => format!("{mkdir} && cat > {}", f.path()),
        Remote::Get(f) => format!("cat {}", f.path()),
        Remote::Sha256(f) => format!("sha256sum {}", f.path()),
        Remote::Esptool(inv) => {
            validate_port(&inv.port, Some(&inv.port)).map_err(|e| e.to_string())?;
            let argv = inv.argv(|f| f.path());
            esptool::audit(inv, &argv)?;
            // the paths carry "$HOME" for the remote shell: quote every other word
            let words: Vec<String> =
                argv.iter().map(|a| if a.starts_with(DIR) { a.clone() } else { shell_quote(a) }).collect();
            format!("{PORT_PAUSE}{VENV}/esptool {}", words.join(" "))
        }
        Remote::Capture(c) => {
            validate_port(&c.port, Some(&c.port)).map_err(|e| e.to_string())?;
            if c.secs == 0 || c.secs > 3600 || c.boot_secs == 0 || c.boot_secs > c.secs {
                return Err(format!("capture times out of range: {} s, boot {} s", c.secs, c.boot_secs));
            }
            let mode = match c.mode {
                CaptureMode::LoadRam => "load-ram",
                CaptureMode::Reset => "reset",
            };
            if c.ready_secs > 3600 {
                return Err(format!("ready time out of range: {} s", c.ready_secs));
            }
            let mut s = format!(
                "{PORT_PAUSE}{VENV}/python -I {} {mode} {} {} {} {} {} {} {}",
                RemoteFile::Capture.path(),
                shell_quote(&c.port),
                c.secs,
                c.boot_secs,
                c.baud,
                c.console_baud,
                u8::from(c.follow),
                c.ready_secs
            );
            if c.mode == CaptureMode::LoadRam {
                s.push(' ');
                s.push_str(&RemoteFile::Image.path());
            }
            s
        }
        Remote::LogLine(text) => {
            if !log_text_ok(text) {
                return Err("a serial-log line must be 1..240 printable ASCII bytes".into());
            }
            format!(
                "mkdir -p \"$HOME\"/badge-logs && printf '%s %s\\n' \"$(date +%H:%M:%S)\" {} >> {SERIAL_LOG}",
                shell_quote(text)
            )
        }
        Remote::Console { port, line } => {
            validate_port(port, Some(port)).map_err(|e| e.to_string())?;
            if !console_line_ok(line) {
                return Err(format!("not a diag console line: {line:?}"));
            }
            format!(
                "{VENV}/python -I {LOGGER_CLIENT} --b64 --session {} {} 1 5 ok",
                shell_quote(port),
                base64(line.as_bytes())
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esptool::{After, Op};

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    #[test]
    fn esptool_runs_paused_from_the_venv_with_fixed_paths() {
        let inv =
            Invocation::new(P, Op::ReadFlash { offset: 0x8000, len: 0xC00, file: RemoteFile::Table }, After::NoReset);
        let s = render(&Remote::Esptool(inv)).unwrap();
        assert!(s.starts_with(PORT_PAUSE));
        assert!(
            s.ends_with(&format!(
                "{VENV}/esptool --chip esp32p4 --port {P} --baud 460800 --before default-reset \
             --after no-reset read-flash 0x8000 0xc00 \"$HOME\"/badge/v3/table.bin"
            )),
            "{s}"
        );
    }

    #[test]
    fn the_pause_refuses_when_the_logger_keeps_the_port() {
        assert!(PORT_PAUSE.contains("exit 75"));
        assert!(!PORT_PAUSE.contains("warning"));
    }

    #[test]
    fn a_bad_port_never_renders() {
        let inv = Invocation::new("/dev/serial/by-id/x;reboot", Op::ChipId, After::NoReset);
        assert!(render(&Remote::Esptool(inv)).is_err());
        let c = Capture {
            port: "/dev/ttyUSB0".into(),
            mode: CaptureMode::Reset,
            secs: 20,
            boot_secs: 10,
            baud: 460800,
            console_baud: 115200,
            follow: false,
            ready_secs: 0,
        };
        assert!(render(&Remote::Capture(c)).is_err());
    }

    #[test]
    fn log_lines_and_console_lines_are_validated() {
        let s = render(&Remote::LogLine("--- lichen-bench run start".into())).unwrap();
        assert!(s.ends_with(">> \"$HOME\"/badge-logs/badge-serial.log"), "{s}");
        assert!(s.contains("'--- lichen-bench run start'"));
        assert!(render(&Remote::LogLine("a\nb".into())).is_err());
        assert!(render(&Remote::LogLine(String::new())).is_err());
        let c = render(&Remote::Console { port: P.into(), line: "run heartbeat".into() }).unwrap();
        assert!(c.contains("serial_log.py --b64 --session") && c.contains(&base64(b"run heartbeat")), "{c}");
        assert!(!c.contains("pause"), "the console goes through the running logger");
        for bad in ["", "fw send x", "run Heartbeat", "ps; reboot", "ps  x", " ps"] {
            assert!(render(&Remote::Console { port: P.into(), line: bad.into() }).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"run heartbeat"), "cnVuIGhlYXJ0YmVhdA==");
    }

    #[test]
    fn capture_renders_its_arguments_in_order() {
        let c = Capture {
            port: P.into(),
            mode: CaptureMode::LoadRam,
            secs: 20,
            boot_secs: 10,
            baud: 460800,
            console_baud: 115200,
            follow: true,
            ready_secs: 0,
        };
        let s = render(&Remote::Capture(c.clone())).unwrap();
        assert!(
            s.ends_with(&format!("capture.py load-ram {P} 20 10 460800 115200 1 0 \"$HOME\"/badge/v3/load-ram.bin")),
            "{s}"
        );
        let bad = Capture { boot_secs: 30, ..c };
        assert!(render(&Remote::Capture(bad)).is_err());
    }
}
