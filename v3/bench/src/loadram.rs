//! `load-ram` (port of `tools/v3-load-ram.sh` + `tools/load_ram_run.py`, #614/#608): run a RAM image through the ROM
//! download mode; nothing is written to flash, a hard reset back into the flashed slot ends it.
//!
//! The input is read once into memory, and that copy is what is checked, converted and uploaded, so the file cannot
//! change between check and use. An ELF is converted with the local IDF esptool (`elf2image`, a host-only command that
//! never opens a port) in a private temp dir, and the result is checked again. The flash host gets the bytes with a
//! sha256 check, then the fixed helper loads and runs them.
//!
//! `tools/v3-load-ram.sh` stays the agents' guarded entry point until a reviewed Rust equivalent replaces it.
use crate::error::{bench, io, refused, Result};
use crate::image;
use crate::ops::{self, Judge, RunResult, CAPTURE_PY};
use crate::remote::{Capture, CaptureMode, Remote, RemoteFile};
use crate::transport::Transport;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Refuse a RAM image that could touch flash or leave the window.
pub fn gate(data: &[u8]) -> Result<()> {
    let errs = image::load_ram_problems(data);
    if errs.is_empty() {
        Ok(())
    } else {
        refused(errs.join("; "))
    }
}

/// The checked esptool image to load: `data` itself, or its `elf2image` conversion (checked again).
pub fn prepare(data: &[u8], elf2image: impl Fn(&[u8]) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    gate(data)?;
    if !image::is_elf(data) {
        return Ok(data.to_vec());
    }
    let bin = elf2image(data)?;
    gate(&bin)?;
    Ok(bin)
}

/// IDF 6.1's esptool first (a pip --user esptool may be broken), then the one on PATH.
fn local_esptool() -> Result<PathBuf> {
    let envs = crate::port::home().join(".espressif/python_env");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&envs)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("idf6.1_"))
        .map(|e| e.path().join("bin/esptool"))
        .filter(|p| p.is_file())
        .collect();
    found.sort();
    if let Some(p) = found.into_iter().next() {
        return Ok(p);
    }
    std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).map(|d| d.join("esptool")).find(|p| p.is_file()))
        .ok_or_else(|| crate::error::BenchError::Refused("esptool not found for elf2image".into()))
}

/// A private (0700) temp dir, removed on drop.
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("lichen-bench-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&p).map_err(|e| io("temp dir", e))?;
        Ok(TempDir(p))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `esptool --chip esp32p4 elf2image` on this machine.
pub fn elf2image_local(elf: &[u8]) -> Result<Vec<u8>> {
    let tmp = TempDir::new()?;
    let (input, output) = (tmp.0.join("input.elf"), tmp.0.join("image.bin"));
    std::fs::write(&input, elf).map_err(|e| io("temp image", e))?;
    let st = Command::new(local_esptool()?)
        .args(["--chip", crate::esptool::CHIP, "elf2image", "--output"])
        .arg(&output)
        .arg(&input)
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| io("elf2image", e))?;
    if !st.success() {
        return bench(format!("elf2image failed ({st})"));
    }
    std::fs::read(&output).map_err(|e| io("elf2image output", e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadRamOpts {
    pub secs: u32,
    pub follow: bool,
    pub judge: Judge,
}

/// Upload the checked image and run it. `bin` must come from [`prepare`].
pub fn load_ram(t: &mut dyn Transport, port: &str, bin: &[u8], o: &LoadRamOpts) -> Result<RunResult> {
    gate(bin)?; // again: the caller may not have used prepare()
    ops::upload_checked(t, bin, RemoteFile::Image)?;
    t.put(CAPTURE_PY.as_bytes(), RemoteFile::Capture)?;
    let cap = Capture {
        port: port.to_string(),
        mode: CaptureMode::LoadRam,
        secs: o.secs,
        boot_secs: o.secs, // a probe may print no v3 banner: no separate boot timeout
        baud: crate::esptool::BAUD,
        console_baud: 115200,
        follow: o.follow,
        ready_secs: 0,
    };
    ops::judge(t.run(&Remote::Capture(cap))?, &Judge { follow: o.follow, ..o.judge.clone() }, None)
}

pub fn read_input(p: &Path) -> Result<Vec<u8>> {
    std::fs::read(p).map_err(|e| crate::error::BenchError::Usage(format!("no such image {}: {e}", p.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::tests::{binimg, elf};
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    fn opts() -> LoadRamOpts {
        LoadRamOpts { secs: 20, follow: false, judge: Judge::default() }
    }

    #[test]
    fn a_flash_mapped_image_is_refused_before_upload() {
        assert!(prepare(&binimg(0x4FF10000, &[(0x42000000, 16)]), |_| unreachable!()).is_err());
        let mut b = FakeBadge::new(&badge_table());
        assert!(load_ram(&mut b, P, &binimg(0x4FF10000, &[(0x42000000, 16)]), &opts()).is_err());
        assert!(b.ops.is_empty(), "nothing reached the flash host");
    }

    #[test]
    fn an_elf_is_converted_and_the_conversion_is_checked_too() {
        let e = elf(&[(0x4FF10000, 0x100, 0x100)]);
        let good = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        assert_eq!(prepare(&e, |_| Ok(good.clone())).unwrap(), good);
        let bad = binimg(0x4FF10000, &[(0x40000000, 0x100)]);
        assert!(prepare(&e, |_| Ok(bad.clone())).is_err());
    }

    #[test]
    fn a_clean_run_passes_and_writes_no_flash() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = include_bytes!("../../tools/fixtures/perflab-smoke.log").to_vec();
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x100)]);
        let r = load_ram(&mut b, P, &img, &opts()).unwrap();
        assert!(!b.wrote());
        assert_eq!(b.files[&RemoteFile::Image], img);
        assert!(b.log.last().unwrap().contains("capture.py load-ram"));
        assert_eq!(r.capture_code, 0);
    }

    #[test]
    fn a_probe_without_banner_passes_unless_asked_and_follow_needs_no_end() {
        let mut b = FakeBadge::new(&badge_table());
        b.capture_output = b"CHECK x PASS\nEND ok\n".to_vec();
        let img = binimg(0x4FF10000, &[(0x4FF10000, 0x10)]);
        assert!(load_ram(&mut b, P, &img, &opts()).unwrap().pass());
        let need = LoadRamOpts { judge: Judge { need_banner: true, ..Judge::default() }, ..opts() };
        assert!(!load_ram(&mut b, P, &img, &need).unwrap().pass());
        b.capture_output = b"CHECK x PASS\n".to_vec();
        assert!(!load_ram(&mut b, P, &img, &opts()).unwrap().pass());
        assert!(load_ram(&mut b, P, &img, &LoadRamOpts { follow: true, ..opts() }).unwrap().pass());
    }
}
