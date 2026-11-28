//! The esptool allowlist (#661). Each [`Op`] owns its whole argv: there is no passthrough, because `write-flash`
//! itself takes `--erase-all`, `--encrypt` and `--force`. Every invocation names `--chip esp32p4`, so the chip check
//! is part of the same connection as the write, and every write and verify keeps the image header's flash mode,
//! frequency and size. [`audit`] is the last line: the renderer refuses any argv it does not pass.
//!
//! Never: eFuse, secure-boot or flash-encryption commands, `erase-region`, or `erase-flash` except an
//! [`EraseAllConfirmed`], which only `deploy --erase-all` constructs. The load-ram and console paths go through the
//! fixed flash-host helper (`remote/capture.py`), which uses only `detect_chip`, `load_ram` and `hard_reset`.
use crate::remote::RemoteFile;

pub const CHIP: &str = "esp32p4";
/// 921600 and up drop bytes on the CH340 (detected, not silent); 460800 is the measured maximum.
pub const BAUD: u32 = 460800;
/// The subcommands lichen-bench may run on the badge.
pub const ALLOWED: &[&str] = &["chip-id", "flash-id", "read-flash", "write-flash", "verify-flash", "erase-flash"];
/// Words no argv may contain, in any token.
const FORBIDDEN: &[&str] =
    &["efuse", "secure", "encrypt", "--force", "erase-all", "erase-region", "burn", "--no-verify"];

/// Proof that the owner asked for a whole-chip erase (`deploy --erase-all`); only that module constructs one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EraseAllConfirmed(());

impl EraseAllConfirmed {
    #[allow(dead_code)] // the deploy subcommand (next commit) is the only caller
    pub(crate) fn from_deploy_flag(erase_all: bool) -> Option<Self> {
        erase_all.then_some(EraseAllConfirmed(()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    ChipId,
    FlashId,
    ReadFlash { offset: u32, len: u32, file: RemoteFile },
    WriteFlash { offset: u32, file: RemoteFile },
    VerifyFlash { offset: u32, file: RemoteFile },
    EraseAll(EraseAllConfirmed),
}

/// What esptool does when it is done: `hard-reset` toggles EN (a system reset, never a power cycle: never call it a
/// cold boot); `no-reset` leaves the chip in the ROM download mode for the next step of the same job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    HardReset,
    NoReset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub port: String,
    pub baud: u32,
    pub op: Op,
    pub after: After,
}

const KEEP: [&str; 6] = ["--flash-mode", "keep", "--flash-freq", "keep", "--flash-size", "keep"];

impl Invocation {
    pub fn new(port: &str, op: Op, after: After) -> Self {
        Invocation { port: port.to_string(), baud: BAUD, op, after }
    }

    /// The argv after the esptool binary; the remote file names are filled in by `path`.
    pub fn argv(&self, path: impl Fn(RemoteFile) -> String) -> Vec<String> {
        let after = match self.after {
            After::HardReset => "hard-reset",
            After::NoReset => "no-reset",
        };
        let mut v: Vec<String> = ["--chip", CHIP, "--port", &self.port, "--baud", &self.baud.to_string()]
            .iter()
            .chain(&["--before", "default-reset", "--after", after])
            .map(|s| s.to_string())
            .collect();
        let hex = |n: u32| format!("0x{n:x}");
        match &self.op {
            Op::ChipId => v.push("chip-id".into()),
            Op::FlashId => v.push("flash-id".into()),
            Op::ReadFlash { offset, len, file } => {
                v.extend(["read-flash".into(), hex(*offset), hex(*len), path(*file)])
            }
            Op::WriteFlash { offset, file } => {
                v.push("write-flash".into());
                v.extend(KEEP.iter().map(|s| s.to_string()));
                v.extend([hex(*offset), path(*file)]);
            }
            Op::VerifyFlash { offset, file } => {
                v.extend(["verify-flash".into(), "--diff".into()]);
                v.extend(KEEP.iter().map(|s| s.to_string()));
                v.extend([hex(*offset), path(*file)]);
            }
            Op::EraseAll(_) => v.push("erase-flash".into()),
        }
        v
    }
}

/// The last check before an argv reaches the flash host: one allowlisted subcommand, the chip pinned, nothing
/// forbidden anywhere, `erase-flash` only with the confirmation.
pub fn audit(inv: &Invocation, argv: &[String]) -> Result<(), String> {
    let subs: Vec<&String> = argv.iter().filter(|a| ALLOWED.contains(&a.as_str())).collect();
    if subs.len() != 1 {
        return Err(format!("esptool argv must name exactly one allowed subcommand: {argv:?}"));
    }
    if argv.windows(2).filter(|w| w[0] == "--chip").count() != 1 || !argv.windows(2).any(|w| w == ["--chip", CHIP]) {
        return Err("esptool argv must pin --chip esp32p4".into());
    }
    if let Some(bad) = argv.iter().find(|a| FORBIDDEN.iter().any(|f| a.to_ascii_lowercase().contains(f))) {
        return Err(format!("esptool argv contains a forbidden word: {bad}"));
    }
    if subs[0] == "erase-flash" && !matches!(inv.op, Op::EraseAll(_)) {
        return Err("erase-flash without deploy --erase-all".into());
    }
    if matches!(inv.op, Op::WriteFlash { .. } | Op::VerifyFlash { .. })
        && argv.windows(2).filter(|w| w[0].starts_with("--flash-") && w[1] == "keep").count() != 3
    {
        return Err("write-flash and verify-flash must keep flash mode, frequency and size".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    fn all_ops() -> Vec<Op> {
        vec![
            Op::ChipId,
            Op::FlashId,
            Op::ReadFlash { offset: 0x8000, len: 0xC00, file: RemoteFile::Table },
            Op::WriteFlash { offset: 0x20000, file: RemoteFile::Write },
            Op::VerifyFlash { offset: 0x20000, file: RemoteFile::Write },
            Op::EraseAll(EraseAllConfirmed(())),
        ]
    }

    fn name(f: RemoteFile) -> String {
        f.name().to_string()
    }

    #[test]
    fn every_op_passes_its_own_audit_and_pins_the_chip() {
        for op in all_ops() {
            let inv = Invocation::new(P, op, After::NoReset);
            let argv = inv.argv(name);
            assert_eq!(audit(&inv, &argv), Ok(()), "{argv:?}");
            assert_eq!(&argv[..2], ["--chip", "esp32p4"]);
        }
    }

    #[test]
    fn write_keeps_the_header_and_ends_where_asked() {
        let inv = Invocation::new(P, Op::WriteFlash { offset: 0x20000, file: RemoteFile::Write }, After::HardReset);
        let argv = inv.argv(name).join(" ");
        assert!(argv.contains("--after hard-reset"), "{argv}");
        assert!(
            argv.ends_with("write-flash --flash-mode keep --flash-freq keep --flash-size keep 0x20000 write.bin"),
            "{argv}"
        );
        assert!(argv.contains("--baud 460800"));
    }

    #[test]
    fn audit_refuses_forbidden_words_and_extra_subcommands() {
        let inv = Invocation::new(P, Op::WriteFlash { offset: 0x20000, file: RemoteFile::Write }, After::NoReset);
        let good = inv.argv(name);
        for extra in ["--erase-all", "--encrypt", "--force", "burn-efuse", "--no-verify"] {
            let mut bad = good.clone();
            bad.insert(bad.len() - 2, extra.into());
            assert!(audit(&inv, &bad).is_err(), "{extra}");
        }
        let mut two = good.clone();
        two.push("read-flash".into());
        assert!(audit(&inv, &two).is_err());
        let mut chip = good.clone();
        chip[1] = "esp32c6".into();
        assert!(audit(&inv, &chip).is_err(), "the C6 is never a target");
        let mut lost_keep = good;
        lost_keep.retain(|a| a != "--flash-size" && a != "keep");
        assert!(audit(&inv, &lost_keep).is_err());
    }

    #[test]
    fn erase_flash_needs_the_deploy_confirmation() {
        assert_eq!(EraseAllConfirmed::from_deploy_flag(false), None);
        let fake = Invocation::new(P, Op::ChipId, After::NoReset);
        let mut argv = fake.argv(name);
        let last = argv.len() - 1;
        argv[last] = "erase-flash".into();
        assert!(audit(&fake, &argv).is_err());
    }
}
