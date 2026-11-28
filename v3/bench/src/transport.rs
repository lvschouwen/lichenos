//! The hardware boundary: [`Transport`] runs a [`Remote`] on the flash host. [`Ssh`] is the real one; the tests use
//! [`fake::FakeBadge`], which emulates the flash, the chip answer and the capture helper behind the same calls.
use crate::error::{bench, io, Result};
use crate::remote::{render, Remote, RemoteFile};
use std::io::{Read, Write};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
}

/// Mask every MAC address (six hex pairs joined by `:` or `-`; esptool prints the chip's on connect) as
/// `xx:xx:xx:xx:xx:xx`, in place: the line stays (a CHECK line keeps its verdict), the address never reaches the
/// terminal, a saved log or a report.
pub fn mask_mac(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let hex = |b: u8| b.is_ascii_hexdigit();
    let mut i = 0;
    while i + 17 <= out.len() {
        let w = &out[i..i + 17];
        let sep = w[2];
        let is_mac = (sep == b':' || sep == b'-')
            && (0..6).all(|k| hex(w[3 * k]) && hex(w[3 * k + 1]) && (k == 5 || w[3 * k + 2] == sep));
        if is_mac {
            for k in 0..6 {
                out[i + 3 * k] = b'x';
                out[i + 3 * k + 1] = b'x';
            }
            i += 17;
        } else {
            i += 1;
        }
    }
    out
}

/// What of a command's output is masked: the badge's own text (esptool, the UART capture), never a file download.
pub fn shown(cmd: &Remote, data: &[u8]) -> Vec<u8> {
    match cmd {
        Remote::Esptool(_) | Remote::Capture(_) | Remote::Console { .. } => mask_mac(data),
        _ => data.to_vec(),
    }
}

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

pub trait Transport {
    /// Run one command; a non-zero remote exit is an `Output`, not an error (callers decide).
    fn run(&mut self, cmd: &Remote) -> Result<Output>;
    /// Store `data` in the fixed remote file `f`.
    fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()>;
    /// Read the fixed remote file `f`.
    fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>>;
    /// Upload the flash-host helper unless this transport did already.
    fn put_helper(&mut self, data: &[u8]) -> Result<()> {
        self.put(data, RemoteFile::Capture)
    }
    /// Append one line to the owner's serial log on the flash host. The only writer of `--- lichen-bench` lines:
    /// callers go through `benchlog::log`, which builds and sanitises the text.
    fn log_line(&mut self, text: &str) -> Result<()> {
        let out = self.run(&Remote::LogLine(text.to_string()))?;
        if out.code != 0 {
            return bench(format!("appending to the serial log failed (exit {})", out.code));
        }
        Ok(())
    }
}

/// ssh to the flash host. The host is validated by `cli::badge` (`port::validate_host`); `--` ends ssh's options before it, and the
/// command is one argument, the text [`render`] built.
pub struct Ssh {
    pub host: String,
    /// Echo the remote stdout of long commands as it arrives.
    pub live: bool,
    /// The helper was uploaded by this command already (one upload per command, not per loop cycle).
    pub helper_sent: bool,
}

impl Ssh {
    fn command(&self, script: &str) -> Command {
        let mut c = Command::new("ssh");
        c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", &self.host, script]);
        c
    }
}

impl Transport for Ssh {
    fn put_helper(&mut self, data: &[u8]) -> Result<()> {
        if !self.helper_sent {
            self.put(data, RemoteFile::Capture)?;
            self.helper_sent = true;
        }
        Ok(())
    }

    fn run(&mut self, cmd: &Remote) -> Result<Output> {
        let script = render(cmd).map_err(crate::error::BenchError::Refused)?;
        let mut child = self
            .command(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| io("ssh", e))?;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let live = self.live && cmd.live();
        let mut shown = 0; // bytes of `out` up to the last whole line already echoed
        if let Some(mut so) = child.stdout.take() {
            loop {
                let n = so.read(&mut buf).map_err(|e| io("ssh read", e))?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
                if live {
                    // whole lines only, so the MAC filter sees each line complete
                    if let Some(end) = out.iter().rposition(|&b| b == b'\n').map(|i| i + 1).filter(|&e| e > shown) {
                        let mut o = std::io::stdout().lock();
                        let _ = o.write_all(&mask_mac(&out[shown..end]));
                        let _ = o.flush();
                        shown = end;
                    }
                }
            }
        }
        if live && shown < out.len() {
            let _ = std::io::stdout().lock().write_all(&mask_mac(&out[shown..]));
        }
        let out = self::shown(cmd, &out);
        let status = child.wait().map_err(|e| io("ssh", e))?;
        // ssh's own failures are 255; a signal has no code
        match status.code() {
            Some(255) => bench("ssh to the flash host failed (exit 255)"),
            Some(code) => Ok(Output { code, stdout: out }),
            None => bench("ssh was killed by a signal"),
        }
    }

    fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()> {
        let script = render(&Remote::Put(f)).map_err(crate::error::BenchError::Refused)?;
        let mut child = self
            .command(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| io("ssh", e))?;
        if let Some(mut si) = child.stdin.take() {
            si.write_all(data).map_err(|e| io("ssh upload", e))?;
        }
        let status = child.wait().map_err(|e| io("ssh", e))?;
        if !status.success() {
            return bench(format!("upload of {} failed ({status})", f.name()));
        }
        Ok(())
    }

    fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>> {
        let out = self.run(&Remote::Get(f))?;
        if out.code != 0 {
            return bench(format!("download of {} failed (exit {})", f.name(), out.code));
        }
        Ok(out.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esptool::{After, Invocation, Op};

    #[test]
    fn macs_are_masked_in_place_and_the_line_stays() {
        let got = mask_mac(b"MAC: 00:11:22:aa:BB:55\nCHECK x FAIL peer 0a-1b-2c-3d-4e-5f\nCHECK hmac PASS 12:34\n");
        assert_eq!(got, b"MAC: xx:xx:xx:xx:xx:xx\nCHECK x FAIL peer xx-xx-xx-xx-xx-xx\nCHECK hmac PASS 12:34\n");
        let r = crate::logparse::parse(&String::from_utf8_lossy(&got));
        assert_eq!(r.checks[0].verdict, "FAIL", "a masked line keeps its verdict");
    }

    #[test]
    fn a_file_download_is_never_masked() {
        let bin = b"\x0011:22:33:44:55:66\xff".to_vec();
        assert_eq!(shown(&Remote::Get(RemoteFile::Table), &bin), bin);
        let inv = Invocation::new("/dev/serial/by-id/usb-1a86_x", Op::ChipId, After::NoReset);
        assert_ne!(shown(&Remote::Esptool(inv), &bin), bin);
    }
}

#[cfg(test)]
pub mod fake {
    //! A badge on a flash host, in memory: 16 MB of flash, a chip name, the logger pause, the capture helper.
    use super::*;
    use crate::esptool::Op;
    use crate::remote::{CaptureMode, PAUSE_REFUSED};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    pub struct FakeBadge {
        pub flash: Vec<u8>,
        pub chip: String,
        pub files: HashMap<RemoteFile, Vec<u8>>,
        /// Every rendered command, in order (render must succeed, so the audit runs).
        pub log: Vec<String>,
        pub ops: Vec<Remote>,
        /// The logger never lets go of the port.
        pub logger_stuck: bool,
        /// Flip one bit of what is written (a bad write the verify must catch).
        pub corrupt_write: bool,
        /// Flip one bit of an upload (a bad transfer the sha256 must catch).
        pub corrupt_upload: bool,
        /// What the capture helper prints, and its exit code.
        pub capture_output: Vec<u8>,
        pub capture_code: i32,
        /// Number of hard resets the badge saw.
        pub resets: u32,
        /// After this many verified writes the chip answers as another one (a refusal halfway through a job).
        pub chip_after_writes: Option<(usize, String)>,
        writes: usize,
        /// Every `--- lichen-bench` line written to the serial log, in order.
        pub serial_log: Vec<String>,
        /// Console replies, one per Console command, in order.
        pub console: Vec<String>,
        /// After this many captures the helper fails (exit 1: a bench error, e.g. ssh or esptool trouble).
        pub fail_capture_after: Option<u32>,
        captures: u32,
    }

    impl FakeBadge {
        pub fn new(table: &[u8]) -> Self {
            let mut flash = vec![0xFF; crate::region::FLASH_SIZE as usize];
            flash[0x8000..0x8000 + table.len()].copy_from_slice(table);
            FakeBadge {
                flash,
                chip: "ESP32-P4".into(),
                files: HashMap::new(),
                log: Vec::new(),
                ops: Vec::new(),
                logger_stuck: false,
                corrupt_write: false,
                corrupt_upload: false,
                capture_output: Vec::new(),
                capture_code: 0,
                resets: 0,
                chip_after_writes: None,
                writes: 0,
                serial_log: Vec::new(),
                console: Vec::new(),
                fail_capture_after: None,
                captures: 0,
            }
        }

        /// Whether anything was written to flash (a write-flash or erase-flash ran).
        pub fn wrote(&self) -> bool {
            self.ops
                .iter()
                .any(|o| matches!(o, Remote::Esptool(i) if matches!(i.op, Op::WriteFlash { .. } | Op::EraseAll(_))))
        }

        fn esptool(&mut self, inv: &crate::esptool::Invocation) -> Output {
            let fail = |m: &str| Output { code: 2, stdout: m.as_bytes().to_vec() };
            if self.chip != "ESP32-P4" {
                return fail("A fatal error occurred: This chip is not ESP32-P4. Wrong --chip argument?");
            }
            let out = match &inv.op {
                Op::ChipId => Output {
                    code: 0,
                    stdout: format!("Chip type:          {} (revision v1.0)\n", self.chip).into_bytes(),
                },
                Op::FlashId => Output { code: 0, stdout: b"Detected flash size: 16MB\n".to_vec() },
                Op::ReadFlash { offset, len, file } => {
                    let (o, l) = (*offset as usize, *len as usize);
                    self.files.insert(*file, self.flash[o..o + l].to_vec());
                    Output::default()
                }
                Op::WriteFlash { offset, file } => {
                    let mut data = self.files.get(file).cloned().unwrap_or_default();
                    if self.corrupt_write && !data.is_empty() {
                        data[0] ^= 1;
                    }
                    let o = *offset as usize;
                    // erase whole sectors, then write
                    let end = o + data.len().div_ceil(0x1000) * 0x1000;
                    self.flash[o..end].fill(0xFF);
                    self.flash[o..o + data.len()].copy_from_slice(&data);
                    Output::default()
                }
                Op::VerifyFlash { offset, file } => {
                    let data = self.files.get(file).cloned().unwrap_or_default();
                    let o = *offset as usize;
                    if self.flash[o..o + data.len()] == data[..] {
                        self.writes += 1;
                        Output { code: 0, stdout: b"-- verify OK (digest matched)\n".to_vec() }
                    } else {
                        fail("Verification failed")
                    }
                }
                Op::EraseAll(_) => {
                    self.flash.fill(0xFF);
                    Output::default()
                }
            };
            if inv.after == crate::esptool::After::HardReset && out.code == 0 {
                self.resets += 1;
            }
            out
        }
    }

    impl Transport for FakeBadge {
        fn run(&mut self, cmd: &Remote) -> Result<Output> {
            let script = render(cmd).map_err(crate::error::BenchError::Refused)?;
            self.log.push(script);
            self.ops.push(cmd.clone());
            if let Some((n, chip)) = &self.chip_after_writes {
                if self.writes >= *n {
                    self.chip = chip.clone();
                }
            }

            let paused = matches!(cmd, Remote::Esptool(_) | Remote::Capture(_));
            if paused && self.logger_stuck {
                return Ok(Output { code: PAUSE_REFUSED, stdout: Vec::new() });
            }
            Ok(match cmd {
                Remote::Prepare | Remote::Put(_) => Output::default(),
                Remote::Get(f) => Output { code: 0, stdout: self.files.get(f).cloned().unwrap_or_default() },
                Remote::Sha256(f) => {
                    let d = Sha256::digest(self.files.get(f).cloned().unwrap_or_default());
                    let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
                    Output { code: 0, stdout: format!("{hex}  {}\n", f.name()).into_bytes() }
                }
                Remote::Esptool(inv) => self.esptool(inv),
                Remote::LogLine(_) => Output::default(),
                Remote::Console { .. } => {
                    let reply = if self.console.is_empty() {
                        "err reason=no_reply".to_string()
                    } else {
                        self.console.remove(0)
                    };
                    Output { code: 0, stdout: reply.into_bytes() }
                }
                Remote::Capture(c) => {
                    if self.chip != "ESP32-P4" {
                        return Ok(Output { code: 4, stdout: Vec::new() });
                    }
                    self.captures += 1;
                    if self.fail_capture_after.is_some_and(|n| self.captures > n) {
                        return Ok(Output { code: 1, stdout: b"Traceback: serial exception".to_vec() });
                    }
                    if c.mode == CaptureMode::Reset || c.mode == CaptureMode::LoadRam {
                        self.resets += 1;
                    }
                    Output { code: self.capture_code, stdout: self.capture_output.clone() }
                }
            })
        }

        fn put(&mut self, data: &[u8], f: RemoteFile) -> Result<()> {
            render(&Remote::Put(f)).map_err(crate::error::BenchError::Refused)?;
            self.ops.push(Remote::Put(f));
            let mut d = data.to_vec();
            if self.corrupt_upload && !d.is_empty() {
                d[0] ^= 1;
            }
            self.files.insert(f, d);
            Ok(())
        }

        fn get(&mut self, f: RemoteFile) -> Result<Vec<u8>> {
            self.ops.push(Remote::Get(f));
            Ok(self.files.get(&f).cloned().unwrap_or_default())
        }

        fn log_line(&mut self, text: &str) -> Result<()> {
            render(&Remote::LogLine(text.to_string())).map_err(crate::error::BenchError::Refused)?;
            self.serial_log.push(text.to_string());
            Ok(())
        }
    }
}
