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
            let mut s = format!(
                "{PORT_PAUSE}{VENV}/python -I {} {mode} {} {} {} {} {} {}",
                RemoteFile::Capture.path(),
                shell_quote(&c.port),
                c.secs,
                c.boot_secs,
                c.baud,
                c.console_baud,
                u8::from(c.follow)
            );
            if c.mode == CaptureMode::LoadRam {
                s.push(' ');
                s.push_str(&RemoteFile::Image.path());
            }
            s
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
        };
        assert!(render(&Remote::Capture(c)).is_err());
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
        };
        let s = render(&Remote::Capture(c.clone())).unwrap();
        assert!(
            s.ends_with(&format!("capture.py load-ram {P} 20 10 460800 115200 1 \"$HOME\"/badge/v3/load-ram.bin")),
            "{s}"
        );
        let bad = Capture { boot_secs: 30, ..c };
        assert!(render(&Remote::Capture(bad)).is_err());
    }
}
