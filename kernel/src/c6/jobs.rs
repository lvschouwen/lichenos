//! The ROM jobs of the c6 dev commands (#720): each one a step machine over `c6rom::Session` (`link`), advanced once
//! per serve pass by `poll`, never waiting. Every job starts the same way: the C6 reset into its ROM loader and
//! `Info` (a secured or foreign chip ends it there, nothing read or written). Then:
//! - **info:** the first proof of the ROM read path (#642 S2): READ_FLASH_SLOW of 64 B at 0, the ROM's MD5 of 4 KB,
//!   the same 4 KB read in 64 B commands and hashed by the P4.
//! - **write:** on the first try CHANGE_BAUDRATE to `WRITE_BAUD` (on a failure: a resync at 115200 and the write at
//!   that rate), a retry after a dirty failure at 115200 throughout (`c6bench::write_baud`, rev-720 M1); then
//!   per part of the checked bundle: `PartCheck` over the very `c6img` range that `Job::Write` then sends (rev-719
//!   note 1), erase and write (FLASH_BEGIN erases), and the ROM's MD5 against the part's. The bytes come from the P4's
//!   flash each time they are needed (no copy): a change between the check and the write is caught as PartChanged.
//!
//! From the first FLASH_BEGIN until the last part's MD5 matches the job is `dirty`: the C6 is never released onto
//! that flash (`c6bench::after_rom`).
use super::link::Link;
use crate::platform::hw::flash::SpiFlash;
use crate::timebase::now_us;
use boot_core::c6img::{Bundle, Part as ImgPart};
use boot_core::flash::FlashRead;
use boot_core::layout::{KERNEL_SLOTS, SLOT_BUNDLE_OFFSET};
use boot_core::md5::Md5;
use lichen_kcore::c6rom::{ChipInfo, Io, Job, NoIo, Outcome, Part, PartCheck, Poll, RomError};

/// ROM work per serve pass: the console still answers within 100 ms and the RWDT is fed every pass.
const BUDGET_US: u64 = 8_000;
/// esptool waits this long after CHANGE_BAUDRATE before it talks at the new rate.
const SETTLE_US: u64 = 50_000;
/// Bytes of a part CRC-checked from the P4's flash per pass.
const CHECK_PER_PASS: u32 = 0x4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Info,
    Write,
}
impl Kind {
    pub const fn name(self) -> &'static str {
        match self {
            Kind::Info => "info",
            Kind::Write => "write",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Info,
    Baud,
    Settle(u64),
    Resync,
    Magic,
    Md5Small,
    ReadSmall,
    PartCheck { i: usize, pos: u32 },
    Write(usize),
}

pub enum Step {
    Run,
    Done,
    Fail(&'static str),
}

pub struct RomJob {
    pub kind: Kind,
    phase: Phase,
    pub chip: ChipInfo,
    pub baud: u32,
    pub magic: [u8; 4],
    pub rom_md5: [u8; 16],
    pub p4_md5: [u8; 16],
    hash: Md5,
    check: Option<PartCheck>,
    pub dark_start: u64,
    pub done: u32,
    pub total: u32,
    pub written: u32,
    /// A FLASH_BEGIN went out and the flash has not verified since.
    pub dirty: bool,
    /// The rate a write changes to after `Info` (None: it stays at 115200).
    write_baud: Option<u32>,
}

impl RomJob {
    /// Reset the C6 into its ROM loader and start `kind` (blocks about 150 ms, `Link::enter`). `write_baud` is the
    /// rate a write changes to (`c6bench::write_baud` of its try). `dark_start` is when the C6 went dark: a retry
    /// carries its first try's, so the reported window covers every try.
    pub fn start(
        kind: Kind,
        link: &mut Link,
        write_baud: Option<u32>,
        dark_start: Option<u64>,
    ) -> Result<RomJob, &'static str> {
        let dark_start = dark_start.unwrap_or_else(now_us);
        link.enter().map_err(reason)?;
        Ok(RomJob {
            kind,
            phase: Phase::Info,
            chip: ChipInfo::default(),
            baud: link.baud(),
            magic: [0; 4],
            rom_md5: [0; 16],
            p4_md5: [0; 16],
            hash: Md5::new(),
            check: None,
            dark_start,
            done: 0,
            total: 0,
            written: 0,
            dirty: false,
            write_baud,
        })
    }

    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Info | Phase::Resync => "sync",
            Phase::Baud | Phase::Settle(_) => "baud",
            Phase::Magic | Phase::Md5Small | Phase::ReadSmall => "probe",
            Phase::PartCheck { .. } => "check",
            Phase::Write(_) => "write",
        }
    }

    /// One pass of work. `bundle` is the checked c6img header (a write's).
    pub fn poll(&mut self, link: &mut Link, bundle: Option<&Bundle>) -> Step {
        let r = match self.phase {
            Phase::Settle(until) if now_us() >= until => {
                self.phase = Phase::PartCheck { i: 0, pos: 0 };
                Ok(false)
            }
            Phase::Settle(_) => Ok(false),
            Phase::PartCheck { i, pos } => self.part_check(i, pos, link, bundle),
            _ => self.pump(link, bundle),
        };
        match r {
            Ok(true) => Step::Done,
            Ok(false) => Step::Run,
            Err(e) => Step::Fail(e),
        }
    }

    fn pump(&mut self, link: &mut Link, bundle: Option<&Bundle>) -> Result<bool, &'static str> {
        let p = match self.phase {
            Phase::Magic => link.pump(&mut MagicIo(&mut self.magic), BUDGET_US),
            Phase::ReadSmall => link.pump(&mut HashIo(&mut self.hash), BUDGET_US),
            Phase::Write(i) => {
                let part = bundle.and_then(|b| b.parts().get(i)).ok_or("no_bundle")?;
                link.pump(&mut FlashIo(bundle_at()? + part.data_offset), BUDGET_US)
            }
            _ => link.pump(&mut NoIo, BUDGET_US),
        };
        match p {
            Poll::Progress { done, total } => {
                (self.done, self.total) = (done, total);
                Ok(false)
            }
            Poll::Idle => Err("rom_idle"),
            Poll::Done(o) => self.on_done(o, link),
            // a failed CHANGE_BAUDRATE: the ROM may sit at either rate, so sync again at 115200 and write there
            Poll::Failed(_) if self.phase == Phase::Baud => {
                self.phase = Phase::Resync;
                link.enter().map_err(reason).map(|_| false)
            }
            Poll::Failed(e) => Err(reason(e)),
        }
    }

    fn on_done(&mut self, o: Outcome, link: &mut Link) -> Result<bool, &'static str> {
        match (self.phase, o) {
            (Phase::Info, Outcome::Info(ci)) => {
                self.chip = ci;
                if self.kind == Kind::Info {
                    self.phase = Phase::Magic;
                    return start(link, Job::Read { addr: 0, len: 64 });
                }
                match self.write_baud {
                    Some(b) => {
                        self.phase = Phase::Baud;
                        start(link, Job::ChangeBaud(b))
                    }
                    None => {
                        self.phase = Phase::PartCheck { i: 0, pos: 0 };
                        Ok(false)
                    }
                }
            }
            (Phase::Baud, Outcome::Baud(b)) => {
                if !Link::uart(b) {
                    return Err("uart");
                }
                (self.baud, self.phase) = (b, Phase::Settle(now_us() + SETTLE_US));
                Ok(false)
            }
            (Phase::Resync, Outcome::Info(_)) => {
                (self.baud, self.phase) = (link.baud(), Phase::PartCheck { i: 0, pos: 0 });
                Ok(false)
            }
            (Phase::Magic, Outcome::Read { .. }) => {
                self.phase = Phase::Md5Small;
                start(link, Job::Md5 { addr: 0, len: 0x1000 })
            }
            (Phase::Md5Small, Outcome::Md5(m)) => {
                (self.rom_md5, self.hash, self.phase) = (m, Md5::new(), Phase::ReadSmall);
                start(link, Job::Read { addr: 0, len: 0x1000 })
            }
            (Phase::ReadSmall, Outcome::Read { .. }) => {
                self.p4_md5 = core::mem::replace(&mut self.hash, Md5::new()).finalize();
                Ok(true)
            }
            (Phase::Write(i), Outcome::Written) => {
                self.written += 1;
                self.phase = Phase::PartCheck { i: i + 1, pos: 0 };
                Ok(false)
            }
            _ => Err("rom_unexpected"),
        }
    }

    /// Stream part `i`'s bytes from the bundle through `PartCheck`, a piece per pass; then write that range.
    fn part_check(&mut self, i: usize, pos: u32, link: &mut Link, b: Option<&Bundle>) -> Result<bool, &'static str> {
        let b = b.ok_or("no_bundle")?;
        let Some(part) = b.parts().get(i).copied() else {
            // every part written and its ROM MD5 matched
            self.dirty = false;
            return Ok(true);
        };
        let chk = self.check.get_or_insert_with(|| PartCheck::new(rom_part(&part)));
        let end = (pos + CHECK_PER_PASS).min(part.len);
        let mut f = SpiFlash::take().ok_or("flash_busy")?;
        let mut buf = [0u8; 1024];
        let mut at = pos;
        while at < end {
            let n = (end - at).min(buf.len() as u32) as usize;
            f.read(bundle_at()? + part.data_offset + at, &mut buf[..n]).map_err(|_| "flash_read")?;
            chk.update(&buf[..n]);
            at += n as u32;
        }
        (self.done, self.total) = (end, part.len);
        if end < part.len {
            self.phase = Phase::PartCheck { i, pos: end };
            return Ok(false);
        }
        let v = self.check.take().map(PartCheck::finish).ok_or("bad_job")?.map_err(reason)?;
        self.dirty = true;
        self.phase = Phase::Write(i);
        start(link, Job::Write(v))
    }
}

fn start(link: &mut Link, job: Job) -> Result<bool, &'static str> {
    link.start(job).map_err(reason).map(|_| false)
}

/// rev-719 note 2: the one conversion from a bundle part to a ROM part, so the flash offset (where it goes) and the
/// data offset (where it is in the bundle) cannot be swapped. A function, not a `From`: both types are foreign here.
pub fn rom_part(p: &ImgPart) -> Part {
    Part { offset: p.flash_offset, len: p.len, crc32: p.crc32, md5: p.md5 }
}

/// The reason token of a ROM error.
pub fn reason(e: RomError) -> &'static str {
    match e {
        RomError::BadArg => "rom_bad_arg",
        RomError::Busy => "rom_busy",
        RomError::NotVerified => "rom_not_verified",
        RomError::Timeout(_) => "rom_timeout",
        RomError::Status { .. } => "rom_status",
        RomError::Short(_) => "rom_short",
        RomError::Rejected(_) => "rom_rejected",
        RomError::Stray => "rom_stray",
        RomError::BadReply(_) => "rom_bad_reply",
        RomError::WrongChip(_) => "wrong_chip",
        RomError::SecureBoot => "secure_boot",
        RomError::FlashEncryption => "flash_encryption",
        RomError::SecureDownload => "secure_download",
        RomError::Md5Mismatch => "md5",
        RomError::PartLength => "part_length",
        RomError::PartCrc => "part_crc",
        RomError::PartChanged => "part_changed",
        RomError::Source => "source",
        RomError::Sink => "sink",
    }
}

/// Hashes what a read brings, erased blocks as 0xFF (info's 4 KB).
struct HashIo<'a>(&'a mut Md5);
impl Io for HashIo<'_> {
    fn data(&mut self, _addr: u32, bytes: &[u8]) -> bool {
        self.0.update(bytes);
        true
    }
    fn erased(&mut self, _addr: u32, len: u32) -> bool {
        (0..len / 64).for_each(|_| self.0.update(&[0xFF; 64]));
        true
    }
}

/// Keeps the first four bytes read (the image magic at 0x0).
struct MagicIo<'a>(&'a mut [u8; 4]);
impl Io for MagicIo<'_> {
    fn data(&mut self, addr: u32, bytes: &[u8]) -> bool {
        if addr == 0 && bytes.len() >= 4 {
            self.0.copy_from_slice(&bytes[..4]);
        }
        true
    }
}

/// Where this image's C6 bundle is: the bundle area of the P4 slot it booted from (#734).
pub fn bundle_at() -> Result<u32, &'static str> {
    let slot = crate::bootstate::booted_slot().ok_or("no_slot")?;
    Ok(KERNEL_SLOTS[usize::from(slot & 1)].offset + SLOT_BUNDLE_OFFSET)
}

/// A write's source: the part's bytes in the bundle, from this flash offset.
struct FlashIo(u32);
impl Io for FlashIo {
    fn part(&mut self, offset: u32, buf: &mut [u8]) -> bool {
        SpiFlash::take().is_some_and(|mut f| f.read(self.0 + offset, buf).is_ok())
    }
}
