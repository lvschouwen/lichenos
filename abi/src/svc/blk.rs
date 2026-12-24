//! The block service (#630, `id::BLK`): the kernel's side of the SD card, served to the fs system process only. The kernel
//! owns the SDMMC host, the card's bring-up and the DMA; fs owns the filesystem. Reaching it takes the `BLK` bit in the
//! caller's `services` mask, which `SD_SERVICES` excludes, so no SD app can connect; a flash core app could still ask for
//! it, so the real gate is the service's own check that the caller's kernel-attested pid is the running fs process
//! (`kcore::blksvc`, EPERM otherwise). Ordinary apps never see the device (ADR-001 section 5.2).
//!
//! **One sector crosses in `PARTS` messages.** A message carries at most 240 bytes (`msg::PAYLOAD_MAX`), a sector is 512,
//! and the card's DMA target is one 512-byte kernel buffer (`BOUNCE`, internal RAM, never PSRAM: #121). So a sector moves
//! in parts of `PART_BYTES`, in order, through that buffer:
//! - READ part 0 reads the sector from the card into the buffer and answers its first part; parts 1..`PARTS` answer the
//!   next slices of the same sector and touch no hardware. A part out of order, or for another sector, is EINVAL.
//! - WRITE parts 0..`PARTS` - 1 stage their bytes in the buffer; the last part writes the whole sector to the card.
//!   A write that does not arrive complete never reaches the card.
//!
//! **Or a run of sectors crosses at once (#830).** RUN_READ and RUN_WRITE name a block in the fs process's own data memory, and the
//! kernel copies between it and its buffer: 1 to `RUN_MAX` sectors per message, one command to the card. The address is
//! aligned to `RUN_ALIGN` and the whole run lies inside one data block of that process (EFAULT otherwise); no DMA ever touches
//! it. A run that fails has read nothing that counts, or has written an unknown part of itself, and never anything outside it. A
//! kernel from before these ops answers EINVAL.
//!
//! Every request after INFO names the card generation it was made for: a card that came up again (RESET, a new probe) has
//! a new one, and a request for an old one answers `ESTALE`.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// Bytes per sector.
pub const SECTOR: usize = 512;
/// Bytes one message moves. `PARTS` of them make a sector.
pub const PART_BYTES: usize = 128;
pub const PARTS: u8 = (SECTOR / PART_BYTES) as u8;
const _: () = assert!(SECTOR.is_multiple_of(PART_BYTES) && PARTS >= 1);
/// The most sectors of one run, 16 KB, and what the address of its block is aligned to (a cache line).
pub const RUN_MAX: usize = 32;
pub const RUN_ALIGN: usize = 64;

/// The generation mismatch answer: the card changed since the request's generation was read (a Linux errno, `ESTALE`).
pub const ESTALE: isize = -116;

pub mod op {
    pub const INFO: u16 = 1;
    pub const READ: u16 = 2;
    pub const WRITE: u16 = 3;
    pub const FLUSH: u16 = 4;
    pub const RESET: u16 = 5;
    /// The storage job the kernel has for fs, if any (#836). ENOTSUP from a kernel with no job source.
    pub const JOB: u16 = 6;
    /// A slice of the data staged with a `Put` job.
    pub const JOB_READ: u16 = 7;
    /// The taken job is finished; the kernel reports the status and text.
    pub const JOB_DONE: u16 = 8;
    /// The installed app id behind a pid (#634, #838): the kernel's attestation for fs's per-app scope.
    pub const WHOIS: u16 = 9;
    /// The next piece of the image a `Load` job asks for.
    pub const JOB_WRITE: u16 = 10;
    /// The sync-before-power-off handshake (#631). 6..=10 belong to the storage jobs (#836, #634).
    pub const SHUTDOWN: u16 = 11;
    /// fs asks for the card before it formats it, and gives it back after (#836).
    pub const ERASE: u16 = 12;
    /// A run of sectors between the card and the fs process's own memory (#830).
    pub const RUN_READ: u16 = 13;
    pub const RUN_WRITE: u16 = 14;
}

/// Longest app id in bytes (`svc::proc::NAME_MAX`).
pub const APP_MAX: usize = crate::svc::proc::NAME_MAX;

/// Most bytes one JOB_READ answers.
pub const JOB_DATA_MAX: usize = 224;
/// Longest path of a job, in bytes.
pub const JOB_PATH_MAX: usize = 80;
/// Longest report line of JOB_DONE, in bytes.
pub const JOB_TEXT_MAX: usize = 160;
/// Most bytes one `Job::Window` sends (#734): a quarter of a C6 image slot, half the kernel's staging memory.
pub const JOB_WINDOW: u32 = 256 * 1024;

wire_enum! {
    /// What the kernel asks of fs. `arg` of the JOB reply: see each.
    pub enum Job {
        /// Nothing to do.
        None = 0,
        /// Report the volume; `arg` 1: read every file through.
        Check = 1,
        /// Format the card; `arg` is the `svc::fs::Volume` the request names.
        Format = 2,
        /// Write the staged data, `arg` bytes, to `path`.
        Put = 3,
        /// Report the length and CRC-32 of `path`.
        Sum = 4,
        /// Send the file at `path` to the kernel (JOB_WRITE): an app image to start.
        Load = 5,
        /// Remove the file or empty directory at `path`.
        Remove = 6,
        /// Send `path` from byte `arg` on to the kernel (JOB_WRITE, offsets from 0 at `arg`), at most `JOB_WINDOW`
        /// bytes: one window of a file larger than the kernel's staging memory (#734, a C6 image). The report's
        /// `len=` is the bytes sent.
        Window = 7,
        /// Write the staged data, `arg` bytes, at the end of `path` (created if missing): a file larger than the
        /// staging memory arrives in pieces (#734, a C6 bundle over the console). The report is the whole file's.
        Append = 8,
    }
}

wire_enum! {
    /// Where the card stands.
    pub enum State {
        /// Nothing answered in the slot (or the host could not be claimed): the normal no-card case.
        Absent = 0,
        /// The kernel is bringing a card up.
        Probing = 1,
        /// A card is up and takes transfers.
        Ready = 2,
        /// A card answered but is unusable or kept failing: transfers answer EIO until RESET brings it up again.
        Failed = 3,
    }
}

/// INFO's answer. Wire: state u8, generation u32, sectors u64, read_only bool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub state: State,
    /// Moves on each time a card comes up; 0 before the first. Requests carry it.
    pub generation: u32,
    /// 512-byte sectors, 0 unless `Ready`.
    pub sectors: u64,
    pub read_only: bool,
}

/// Requests. Wire per op after the header: the fields in the order shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Info,
    /// Part `part` (< `PARTS`) of sector `lba`.
    Read {
        generation: u32,
        lba: u64,
        part: u8,
    },
    /// Part `part` of sector `lba`: exactly `PART_BYTES` bytes.
    Write {
        generation: u32,
        lba: u64,
        part: u8,
        data: &'a [u8],
    },
    /// Makes earlier writes durable (a card finishes each write before answering, so this checks the generation).
    Flush {
        generation: u32,
    },
    /// Probe the card again from CMD0 (the volume failed for good, rev-630 L5). Rate-limited by the service.
    Reset {
        generation: u32,
    },
    Job,
    /// Up to `JOB_DATA_MAX` bytes of the staged data from `offset`.
    JobRead {
        offset: u32,
    },
    /// `status`: 0 or a negative errno.
    JobDone {
        status: i32,
        text: &'a str,
    },
    Whois {
        pid: u32,
    },
    /// `data` at `offset`, which is where the last piece ended.
    JobWrite {
        offset: u32,
        data: &'a [u8],
    },
    /// Is a power-off waiting for the volume (#631)? fs asks while it runs; once it has flushed everything it says so
    /// with `done`, and the kernel goes on. Needs no card.
    Shutdown {
        done: bool,
    },
    /// `on`: fs is about to format the card; EBUSY while anything else uses it. Off: it is done. Needs no card.
    Erase {
        on: bool,
    },
    /// Sectors `lba..lba + count` into the caller's memory at `addr`.
    RunRead {
        generation: u32,
        lba: u64,
        count: u8,
        addr: u32,
    },
    /// The caller's memory at `addr` to sectors `lba..lba + count`. Answered when the card has them.
    RunWrite {
        generation: u32,
        lba: u64,
        count: u8,
        addr: u32,
    },
}

impl Request<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::Read { .. } => op::READ,
            Request::Write { .. } => op::WRITE,
            Request::Flush { .. } => op::FLUSH,
            Request::Reset { .. } => op::RESET,
            Request::Job => op::JOB,
            Request::JobRead { .. } => op::JOB_READ,
            Request::JobDone { .. } => op::JOB_DONE,
            Request::Whois { .. } => op::WHOIS,
            Request::JobWrite { .. } => op::JOB_WRITE,
            Request::Shutdown { .. } => op::SHUTDOWN,
            Request::Erase { .. } => op::ERASE,
            Request::RunRead { .. } => op::RUN_READ,
            Request::RunWrite { .. } => op::RUN_WRITE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info => Ok(()),
            Request::Read { generation, lba, part } => {
                part_ok(part)?;
                w.u32(generation)?;
                w.u64(lba)?;
                w.u8(part)
            }
            Request::Write { generation, lba, part, data } => {
                part_ok(part)?;
                if data.len() != PART_BYTES {
                    return Err(WireError::BadValue);
                }
                w.u32(generation)?;
                w.u64(lba)?;
                w.u8(part)?;
                w.raw(data)
            }
            Request::Flush { generation } | Request::Reset { generation } => w.u32(generation),
            Request::Job => Ok(()),
            Request::JobRead { offset } => w.u32(offset),
            Request::JobDone { status, text } => {
                w.i32(status)?;
                w.str(text, JOB_TEXT_MAX)
            }
            Request::Whois { pid } => w.u32(pid),
            Request::JobWrite { offset, data } => {
                w.u32(offset)?;
                w.bytes(data, JOB_DATA_MAX)
            }
            Request::Shutdown { done } => w.bool(done),
            Request::Erase { on } => w.bool(on),
            Request::RunRead { generation, lba, count, addr } | Request::RunWrite { generation, lba, count, addr } => {
                w.u32(generation)?;
                w.u64(lba)?;
                w.u8(count)?;
                w.u32(addr)
            }
        }
    }
}

fn part_ok(part: u8) -> WireResult<()> {
    if part < PARTS {
        Ok(())
    } else {
        Err(WireError::BadValue)
    }
}

impl<'a> Request<'a> {
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Request::Info,
            op::READ => {
                let (generation, lba, part) = (r.u32()?, r.u64()?, r.u8()?);
                part_ok(part)?;
                Request::Read { generation, lba, part }
            }
            op::WRITE => {
                let (generation, lba, part) = (r.u32()?, r.u64()?, r.u8()?);
                part_ok(part)?;
                Request::Write { generation, lba, part, data: r.raw(PART_BYTES)? }
            }
            op::FLUSH => Request::Flush { generation: r.u32()? },
            op::RESET => Request::Reset { generation: r.u32()? },
            op::JOB => Request::Job,
            op::JOB_READ => Request::JobRead { offset: r.u32()? },
            op::JOB_DONE => Request::JobDone { status: r.i32()?, text: r.str(JOB_TEXT_MAX)? },
            op::WHOIS => Request::Whois { pid: r.u32()? },
            op::JOB_WRITE => Request::JobWrite { offset: r.u32()?, data: r.bytes(JOB_DATA_MAX)? },
            op::SHUTDOWN => Request::Shutdown { done: r.bool()? },
            op::ERASE => Request::Erase { on: r.bool()? },
            op::RUN_READ | op::RUN_WRITE => {
                let (generation, lba, count, addr) = (r.u32()?, r.u64()?, r.u8()?, r.u32()?);
                if op == op::RUN_READ {
                    Request::RunRead { generation, lba, count, addr }
                } else {
                    Request::RunWrite { generation, lba, count, addr }
                }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::BLK, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Info(Info),
    /// One part of the sector: exactly `PART_BYTES` bytes.
    Part {
        data: &'a [u8],
    },
    /// The part was staged (not the last) or the sector was written (the last).
    Written,
    Flushed,
    Reset,
    Job {
        kind: Job,
        arg: u32,
        path: &'a str,
    },
    /// Fewer bytes than `JOB_DATA_MAX` at the end of the data, none past it.
    JobData {
        data: &'a [u8],
    },
    JobDone,
    /// Empty: no installed app is behind the pid.
    Who {
        app: &'a str,
    },
    JobWritten,
    /// `wanted`: a power-off waits; flush now and answer with `done`.
    Shutdown {
        wanted: bool,
    },
    Erase,
    RunRead,
    RunWritten,
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info(_) => op::INFO,
            Reply::Part { .. } => op::READ,
            Reply::Written => op::WRITE,
            Reply::Flushed => op::FLUSH,
            Reply::Reset => op::RESET,
            Reply::Job { .. } => op::JOB,
            Reply::JobData { .. } => op::JOB_READ,
            Reply::JobDone => op::JOB_DONE,
            Reply::Who { .. } => op::WHOIS,
            Reply::JobWritten => op::JOB_WRITE,
            Reply::Shutdown { .. } => op::SHUTDOWN,
            Reply::Erase => op::ERASE,
            Reply::RunRead => op::RUN_READ,
            Reply::RunWritten => op::RUN_WRITE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info(i) => {
                i.state.put(w)?;
                w.u32(i.generation)?;
                w.u64(i.sectors)?;
                w.bool(i.read_only)
            }
            Reply::Part { data } if data.len() == PART_BYTES => w.raw(data),
            Reply::Part { .. } => Err(WireError::BadValue),
            Reply::Written | Reply::Flushed | Reply::Reset | Reply::JobDone | Reply::JobWritten => Ok(()),
            Reply::Erase | Reply::RunRead | Reply::RunWritten => Ok(()),
            Reply::Who { app } => w.str(app, APP_MAX),
            Reply::Job { kind, arg, path } => {
                kind.put(w)?;
                w.u32(arg)?;
                w.str(path, JOB_PATH_MAX)
            }
            Reply::JobData { data } => w.bytes(data, JOB_DATA_MAX),
            Reply::Shutdown { wanted } => w.bool(wanted),
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => {
                let state = State::get(r)?;
                Reply::Info(Info { state, generation: r.u32()?, sectors: r.u64()?, read_only: r.bool()? })
            }
            op::READ => Reply::Part { data: r.raw(PART_BYTES)? },
            op::WRITE => Reply::Written,
            op::FLUSH => Reply::Flushed,
            op::RESET => Reply::Reset,
            op::JOB => Reply::Job { kind: Job::get(r)?, arg: r.u32()?, path: r.str(JOB_PATH_MAX)? },
            op::JOB_READ => Reply::JobData { data: r.bytes(JOB_DATA_MAX)? },
            op::JOB_DONE => Reply::JobDone,
            op::WHOIS => Reply::Who { app: r.str(APP_MAX)? },
            op::JOB_WRITE => Reply::JobWritten,
            op::SHUTDOWN => Reply::Shutdown { wanted: r.bool()? },
            op::ERASE => Reply::Erase,
            op::RUN_READ => Reply::RunRead,
            op::RUN_WRITE => Reply::RunWritten,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::BLK, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    const DATA: [u8; PART_BYTES] = [0xA5; PART_BYTES];

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Info,
                Request::Read { generation: 1, lba: 0, part: 0 },
                Request::Read { generation: 7, lba: u64::MAX, part: PARTS - 1 },
                Request::Write { generation: 2, lba: 99, part: 3, data: &DATA },
                Request::Flush { generation: 3 },
                Request::Reset { generation: 4 },
                Request::Job,
                Request::JobRead { offset: 448 },
                Request::JobDone { status: -28, text: "full" },
                Request::Whois { pid: 0x1018 },
                Request::JobWrite { offset: 224, data: b"elf" },
                Request::Shutdown { done: false },
                Request::Shutdown { done: true },
                Request::Erase { on: true },
                Request::RunRead { generation: 5, lba: 1 << 40, count: RUN_MAX as u8, addr: 0x4801_0040 },
                Request::RunWrite { generation: u32::MAX, lba: 7, count: 0, addr: u32::MAX },
            ]
        );
        assert!((op::INFO..=op::RUN_WRITE).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info(Info { state: State::Ready, generation: 2, sectors: 1 << 33, read_only: true }),
                Reply::Info(Info { state: State::Absent, generation: 0, sectors: 0, read_only: false }),
                Reply::Part { data: &DATA },
                Reply::Written,
                Reply::Flushed,
                Reply::Reset,
                Reply::Job { kind: Job::Put, arg: 12, path: "/apps/a/app.elf" },
                Reply::JobData { data: b"abc" },
                Reply::JobDone,
                Reply::Who { app: "hello" },
                Reply::JobWritten,
                Reply::Shutdown { wanted: true },
                Reply::Erase,
                Reply::RunRead,
                Reply::RunWritten,
            ]
        );
        assert!((op::INFO..=op::RUN_WRITE).all(|o| ops[o as usize]));
    }

    #[test]
    fn no_app_manifest_can_name_the_block_service() {
        use crate::manifest::SD_SERVICES;
        assert_eq!(SD_SERVICES & (1 << id::BLK), 0);
    }

    #[test]
    fn a_part_is_exactly_the_part_size_and_inside_the_sector() {
        let short = Request::Write { generation: 1, lba: 0, part: 0, data: &DATA[..PART_BYTES - 1] };
        let mut b = [0u8; crate::msg::MSG_MAX];
        assert!(crate::msg::encode(&short, 1, &mut b).is_err());
        let far = Request::Read { generation: 1, lba: 0, part: PARTS };
        assert!(crate::msg::encode(&far, 1, &mut b).is_err());
        let sector = PARTS as usize * PART_BYTES;
        assert_eq!(sector, SECTOR);
    }
}
