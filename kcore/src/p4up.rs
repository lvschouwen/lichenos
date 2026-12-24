//! The P4 inactive-slot writer (#640): a kernel slot image streamed from any source (card windows, USB upload windows,
//! later the network) into the kernel slot the P4 did not boot from, then read back and checked against the length and
//! SHA-256 the source announced. Pure and non-blocking: the kernel calls `step` once per serve pass with the window it
//! holds, and each call does at most one flash operation (one sector erase, one program of at most `PROGRAM_PER_STEP`
//! bytes, or one read-back of at most `CHECK_PER_STEP` bytes).
//!
//! # The image
//! The whole slot file as `build.sh` writes it (`kernel*.slot.bin`): the kernel's ESP image from 0, the KCOLD blob and
//! the system bundle further in. The ESP image's own appended hash covers only its first part, so the source announces
//! the whole file's length and SHA-256 (`Expect`), and the read-back of the flash, not the incoming stream, is what is
//! checked. The kernel then verifies the ESP image itself (boot-core `image::verify`) for the bootstate binding.
//!
//! # Why a cut or a bad image never becomes bootable
//! - Before the first erase, the first window must start like a hashed ESP32-P4 ESP image (`precheck`); a file that
//!   is not one is refused with nothing erased.
//! - Sector 0 (the ESP header) is erased first and programmed last, from a copy held here, and only once the whole
//!   image hashes to the announced SHA-256 (sector 0 from the copy, the rest read back from the flash). Until then the
//!   slot's first byte reads 0xFF, which the stage refuses (`BadMagic`, an erased slot): an image whose read-back
//!   differs ends `Failed(Digest)` with no header. A cut during the header program leaves a header whose image hash
//!   fails; the header itself is read back against the copy (`Failed(ReadBack)`).
//! - The writer never sets TRIAL: the kernel does, only after `Written`, the ESP image verify and the C6 pair install
//!   (a refusal there makes the kernel erase sector 0 again).
//! - The writer only sees the slot (offsets from its start, below `align_up(len)`, and the tail's first sector); the
//!   kernel's flash driver refuses any write outside the one slot armed for it, and never arms the booted slot.
//!
//! # The radio chip's bundle in the slot's tail (#989)
//! The same writer (`Writer::bundle`) keeps the C6 bundle of the new pair in the slot's tail, where the repair without a
//! card looks first (#984). Its header sector is erased first and programmed last too, and only once the C6's stage and
//! kernel, read back from the flash, hash to what the signed manifest names: a tail without a whole header holds no copy.
//! The old bundle goes before the old kernel does (`Writer::erasing_tail`), so no cut leaves it beside a new kernel. The
//! copy is a help for later: when it cannot be made, the update goes on without it.
use lichen_abi::svc::updater::SlotState;
use sha2::{Digest, Sha256};

pub const SECTOR: u32 = 0x1000;
/// Bytes programmed per step: one sector, about 64 page programs.
pub const PROGRAM_PER_STEP: u32 = SECTOR;
/// Bytes read back and hashed per step.
pub const CHECK_PER_STEP: u32 = 0x8000;
/// The ESP image header the precheck reads (boot-core `image::HEADER_LEN`).
pub const HEADER_LEN: u32 = 24;
const ESP_MAGIC: u8 = 0xE9;
const MAX_SEGMENTS: u8 = 16;
const CHIP_ID_ESP32P4: u16 = 18;
const READ_CHUNK: usize = 256;

/// A failed flash operation (the driver keeps its own cause).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoError;

/// Flash access to the one slot being written: offsets from the slot's start.
pub trait SlotIo {
    /// Erase the 4 KiB sector at `off` (aligned).
    fn erase(&mut self, off: u32) -> Result<(), IoError>;
    /// Program `data` at `off`, inside one erased sector.
    fn program(&mut self, off: u32, data: &[u8]) -> Result<(), IoError>;
    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), IoError>;
}

/// What the source announces about the slot image: its length and the SHA-256 of all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expect {
    pub len: u32,
    pub sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than an ESP image header.
    Short,
    /// Longer than the slot.
    TooLong,
    /// The first bytes are not a hashed ESP32-P4 ESP image header.
    NotImage,
    /// A flash operation failed.
    Flash,
    /// The read-back does not hash to the announced SHA-256.
    Digest,
    /// Sector 0 does not read back as it was programmed.
    ReadBack,
}

impl Error {
    pub const fn name(self) -> &'static str {
        match self {
            Error::Short => "short",
            Error::TooLong => "too_long",
            Error::NotImage => "not_image",
            Error::Flash => "flash",
            Error::Digest => "digest",
            Error::ReadBack => "readback",
        }
    }
}

/// A piece of the written bytes with a digest of its own, and where it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub at: u32,
    pub want: Expect,
}

impl Span {
    /// The first byte after it; None when that is no offset.
    fn end(&self) -> Option<u32> {
        self.at.checked_add(self.want.len)
    }
}

/// What one `step` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The image byte at this offset is needed: hand a window that holds it.
    Need(u32),
    /// Work was done (or the step only took bytes); call again.
    Busy,
    /// Every byte is on the flash and its read-back hashes to the announced SHA-256.
    Written,
    Failed(Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The first window's precheck, then sector 0's erase.
    Start,
    /// The stream: sector 0's bytes into `head`, every later sector erased and programmed in order.
    Body,
    /// The hash of each span: sector 0 from `head`, the rest read back from the flash.
    Check,
    /// Sector 0 programmed from `head`, last, and only after the hash matched.
    Head,
    /// Sector 0 read back against `head`.
    HeadCheck,
    Done,
    Failed(Error),
}

/// Sector 0's bytes, held until the last program: the caller's (`step` borrows it), so the writer itself stays small.
pub type Head = [u8; SECTOR as usize];

/// The writer's state (about 300 bytes; sector 0's copy is the caller's `Head`).
pub struct Writer {
    len: u32,
    /// What the read-back must hash to: the whole image, or a bundle's two signed parts.
    spans: [Span; 2],
    /// How many of `spans` count.
    count: u8,
    /// A slot image, which must start like one (`precheck`); the caller has judged a bundle's header.
    image: bool,
    /// The sector to erase before sector 0: the old bundle's header (`erasing_tail`).
    old_tail: Option<u32>,
    phase: Phase,
    /// Image bytes taken from the stream so far (held in `head` below `SECTOR`, programmed above).
    pos: u32,
    /// The end of the erased part: every sector below it is erased (or programmed since).
    erased: u32,
    /// The span being hashed, and its bytes hashed so far (sector 0's from the copy, the rest from the flash).
    span: u8,
    checked: u32,
    sha: Sha256,
}

/// Does `b` start like an image this writer may put into a slot: a hashed ESP32-P4 ESP image header?
pub fn precheck(b: &[u8]) -> bool {
    b.len() >= HEADER_LEN as usize
        && b[0] == ESP_MAGIC
        && (1..=MAX_SEGMENTS).contains(&b[1])
        && u16::from_le_bytes([b[12], b[13]]) == CHIP_ID_ESP32P4
        && b[23] == 1
}

/// The state of the other slot as a person may count on it (#861). The boot record speaks of the image whose digest
/// begins with `sha8`, and keeps its old GOOD while an update writes over that image. `found` is the digest of the image
/// that lies there now: None, there is none and the slot is empty; another one, and the record says nothing about it. An
/// Err is a flash that did not answer.
pub fn slot_shown(recorded: SlotState, sha8: &[u8; 8], found: Result<Option<[u8; 32]>, ()>) -> SlotState {
    match found {
        Ok(None) => SlotState::Empty,
        Ok(Some(d)) if d[..8] == sha8[..] => recorded,
        Ok(Some(_)) | Err(()) => SlotState::Unknown,
    }
}

impl Writer {
    /// A writer for `expect` into a slot of `slot_len` bytes; nothing is touched yet.
    pub fn new(expect: Expect, slot_len: u32) -> Result<Writer, Error> {
        if expect.len < HEADER_LEN {
            return Err(Error::Short);
        }
        if expect.len > slot_len {
            return Err(Error::TooLong);
        }
        Ok(Writer::over(expect.len, [Span { at: 0, want: expect }; 2], 1, true))
    }

    /// A writer for a C6 bundle of `len` bytes into a tail of `room` bytes (#989): `stage` and `kernel` are where its
    /// parts lie, in that order, and what the signed manifest says they hash to. Its first sector is the header, which
    /// the caller has parsed.
    pub fn bundle(len: u32, stage: Span, kernel: Span, room: u32) -> Result<Writer, Error> {
        let (Some(a), Some(b)) = (stage.end(), kernel.end()) else { return Err(Error::Short) };
        if stage.at < SECTOR || a > kernel.at || b > len {
            return Err(Error::Short);
        }
        if len > room {
            return Err(Error::TooLong);
        }
        Ok(Writer::over(len, [stage, kernel], 2, false))
    }

    fn over(len: u32, spans: [Span; 2], count: u8, image: bool) -> Writer {
        let sha = Sha256::new();
        Writer {
            len,
            spans,
            count,
            image,
            old_tail: None,
            phase: Phase::Start,
            pos: 0,
            erased: 0,
            span: 0,
            checked: 0,
            sha,
        }
    }

    /// The same, but the sector at `tail` (the header of the bundle the slot held) is erased before the image's first
    /// one. An image that reaches `tail` writes over it anyway.
    pub fn erasing_tail(mut self, tail: u32) -> Writer {
        self.old_tail = (self.len <= tail).then_some(tail);
        self
    }

    /// The bytes to write.
    pub fn total(&self) -> u32 {
        self.len
    }

    /// Image bytes taken from the source so far.
    pub fn taken(&self) -> u32 {
        self.pos
    }

    /// Whether sector 0 was erased: the slot no longer holds its old image.
    pub fn touched(&self) -> bool {
        self.erased > 0
    }

    /// One bounded step with `window` (image offset, bytes), the source's window held now, if any. `head` is the same
    /// buffer on every call of one write. Generic: the kernel's cold code gets no vtable in resident data (#829).
    pub fn step<I: SlotIo>(&mut self, io: &mut I, window: Option<(u32, &[u8])>, head: &mut Head) -> Step {
        let r = match self.phase {
            Phase::Start => self.start(io, window),
            Phase::Body => self.body(io, window, head),
            Phase::Check => self.check(io, head),
            Phase::Head => self.program_head(io, head),
            Phase::HeadCheck => self.check_head(io, head),
            Phase::Done => Ok(Step::Written),
            Phase::Failed(e) => Err(e),
        };
        r.unwrap_or_else(|e| {
            self.phase = Phase::Failed(e);
            Step::Failed(e)
        })
    }

    fn start<I: SlotIo>(&mut self, io: &mut I, window: Option<(u32, &[u8])>) -> Result<Step, Error> {
        let Some((0, b)) = window else { return Ok(Step::Need(0)) };
        if b.len() < HEADER_LEN as usize {
            return Ok(Step::Need(0));
        }
        if self.image && !precheck(b) {
            return Err(Error::NotImage);
        }
        if let Some(tail) = self.old_tail.take() {
            // a sector that does not erase costs no update: the old bundle names another pair and is passed over, and
            // the copy that comes later meets the same sector and says so
            let _ = io.erase(tail);
            return Ok(Step::Busy);
        }
        io.erase(0).map_err(|_| Error::Flash)?;
        (self.erased, self.phase) = (SECTOR, Phase::Body);
        Ok(Step::Busy)
    }

    fn body<I: SlotIo>(&mut self, io: &mut I, window: Option<(u32, &[u8])>, head: &mut Head) -> Result<Step, Error> {
        let len = self.len;
        if self.pos == len {
            self.phase = Phase::Check;
            return Ok(Step::Busy);
        }
        let pos = self.pos;
        let held = window.filter(|&(at, b)| at <= pos && ((pos - at) as usize) < b.len());
        let Some((at, b)) = held else { return Ok(Step::Need(pos)) };
        let data = &b[(pos - at) as usize..];
        if pos < SECTOR {
            let n = (data.len() as u32).min(SECTOR.min(len) - pos) as usize;
            head[pos as usize..pos as usize + n].copy_from_slice(&data[..n]);
            self.pos += n as u32;
            return Ok(Step::Busy);
        }
        if pos >= self.erased {
            io.erase(pos).map_err(|_| Error::Flash)?;
            self.erased = pos + SECTOR;
            return Ok(Step::Busy);
        }
        let n = (data.len() as u32).min(self.erased - pos).min(len - pos).min(PROGRAM_PER_STEP);
        io.program(pos, &data[..n as usize]).map_err(|_| Error::Flash)?;
        self.pos += n;
        Ok(Step::Busy)
    }

    fn check<I: SlotIo>(&mut self, io: &mut I, head: &Head) -> Result<Step, Error> {
        let Span { at, want } = self.spans[usize::from(self.span & 1)];
        if at == 0 && self.checked == 0 {
            let n = SECTOR.min(want.len);
            self.sha.update(&head[..n as usize]);
            self.checked = n;
        }
        let end = want.len.min(self.checked + CHECK_PER_STEP);
        let mut buf = [0u8; READ_CHUNK];
        while self.checked < end {
            let n = (end - self.checked).min(READ_CHUNK as u32) as usize;
            io.read(at + self.checked, &mut buf[..n]).map_err(|_| Error::Flash)?;
            self.sha.update(&buf[..n]);
            self.checked += n as u32;
        }
        if self.checked < want.len {
            return Ok(Step::Busy);
        }
        let digest: [u8; 32] = core::mem::take(&mut self.sha).finalize().into();
        if digest != want.sha256 {
            return Err(Error::Digest);
        }
        (self.span, self.checked) = (self.span + 1, 0);
        if self.span == self.count {
            self.phase = Phase::Head;
        }
        Ok(Step::Busy)
    }

    fn program_head<I: SlotIo>(&mut self, io: &mut I, head: &Head) -> Result<Step, Error> {
        let n = SECTOR.min(self.len) as usize;
        io.program(0, &head[..n]).map_err(|_| Error::Flash)?;
        self.phase = Phase::HeadCheck;
        Ok(Step::Busy)
    }

    fn check_head<I: SlotIo>(&mut self, io: &mut I, head: &Head) -> Result<Step, Error> {
        let n = SECTOR.min(self.len) as usize;
        let mut buf = [0u8; READ_CHUNK];
        for at in (0..n).step_by(READ_CHUNK) {
            let k = (n - at).min(READ_CHUNK);
            io.read(at as u32, &mut buf[..k]).map_err(|_| Error::Flash)?;
            if buf[..k] != head[at..at + k] {
                return Err(Error::ReadBack);
            }
        }
        self.phase = Phase::Done;
        Ok(Step::Written)
    }
}

/// The C6 install's outcome for a written P4 slot (#640): TRIAL may follow only when it wrote the C6 slot of the same
/// number with the firmware the P4 image's manifest names.
pub fn pair_ok(install: Result<(u32, u8), &'static str>, fw_id: u32, slot: u8) -> Result<(), &'static str> {
    match install? {
        (fw, c6) if fw == fw_id && c6 == slot => Ok(()),
        _ => Err("c6_pair"),
    }
}

/// How far an update is, for one progress over all it writes (#989).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    /// So many bytes of the system image.
    Kernel(u32),
    /// The image, and so many bytes of the radio chip's bundle kept in the slot.
    Copy(u32),
    /// The image, the copy (made or given up), and so many bytes in the radio chip.
    Radio(u32),
}

/// `done` in thousandths of an image of `kernel` bytes and radio software of `radio` bytes, which is written twice: into
/// the slot, then into the radio chip. An update that goes on without the copy skips its part.
pub fn permille(kernel: u32, radio: u32, done: Done) -> u16 {
    let (k, r) = (u64::from(kernel), u64::from(radio));
    let at = match done {
        Done::Kernel(n) => k.min(n.into()),
        Done::Copy(n) => k + r.min(n.into()),
        Done::Radio(n) => k + r + r.min(n.into()),
    };
    (at * 1000 / (k + 2 * r).max(1)) as u16
}

/// Where the update is, as far as an abort cares (the kernel maps its own phase onto this).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Idle,
    /// The signed manifest is being read or verified: no slot is chosen, nothing is armed or erased.
    Manifest,
    /// The writer runs; `touched` once it erased or programmed anything.
    Writing {
        touched: bool,
    },
    /// Written, verifying, or written and waiting for the C6 pair.
    Written,
    Pairing,
}

/// What an abort does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abort {
    /// Refused, with the reason.
    Refuse(&'static str),
    /// End the update; no slot was touched.
    Drop,
    /// End the update and erase the slot's header, so a stopped write is never found later.
    Blank,
}

/// The decision of `p4up abort` and the app's abort (#864 review): a slot is blanked only when this update chose one and
/// wrote to it. In `Manifest` there is none (the slot field is whatever an earlier update left), so blanking there would
/// erase an unrelated, possibly GOOD slot.
pub const fn abort_plan(s: Stage) -> Abort {
    match s {
        Stage::Idle => Abort::Refuse("idle"),
        // `c6up abort` ends the C6 install, then this
        Stage::Pairing => Abort::Refuse("c6_installing"),
        Stage::Manifest | Stage::Writing { touched: false } => Abort::Drop,
        Stage::Writing { touched: true } | Stage::Written => Abort::Blank,
    }
}

#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod tests_tail;
