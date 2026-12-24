//! The kernel's sound output (#874, `id::SNDOUT`), served to the audio system process only. The kernel owns the I2S
//! controller, its DMA, the clocks and the amplifier's pin; the audio process owns the mixing. No app manifest can name
//! this service, and the service itself answers only the running audio process (EPERM otherwise).
//!
//! Sound is `RATE` Hz, mono, signed 16 bit, in blocks of `SAMPLES` (10 ms). Samples never travel in a message: the audio
//! process keeps one `Block` in its own data memory and names its address in START. From then on, per block:
//!
//! 1. the process fills the block and publishes it under the next number (1, 2, 3, ... from each START; `next_seq`);
//! 2. the kernel copies it to its DMA memory and signals the connection;
//! 3. the process asks STATUS; once `taken` is that number, the block is its own again.
//!
//! The kernel holds `QUEUE` blocks (30 ms) and starts the output when they are full, or at STOP with what there is. When
//! no block came in time the output ends in silence, `late` goes up by one, and the output starts again once the queue is
//! full. STOP plays what is queued and then stops the clocks; the block's address is forgotten at once. A signal also says
//! that the app in front changed (`Status::focus`). A process that ends is forgotten, so its successor begins with START.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};
use core::sync::atomic::{fence, AtomicU32, Ordering};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// Samples per second.
pub const RATE: u32 = 48_000;
/// Samples in one block: 10 ms.
pub const SAMPLES: usize = 480;
/// Blocks the kernel holds.
pub const QUEUE: u8 = 3;

/// The block in the audio process's data memory that the kernel copies from.
///
/// The process writes it on core 1 and the kernel reads it on core 0. Both cores share one L1 data cache on this chip, so
/// neither side writes back or invalidates anything; what is needed is the order. `begin` takes the number away before the
/// first sample changes and `publish` gives it back after the last one, and the kernel looks at the number before and after
/// its copy: a block that is being written is never taken for a finished one.
#[repr(C, align(4))]
pub struct Block {
    /// The number of the sound in `samples`; 0 while they are being written.
    pub seq: AtomicU32,
    pub samples: [i16; SAMPLES],
}

/// The block's bytes and alignment, which the kernel checks an address against.
pub const BLOCK_BYTES: u32 = core::mem::size_of::<Block>() as u32;
pub const BLOCK_ALIGN: u32 = core::mem::align_of::<Block>() as u32;
/// Where the samples begin.
pub const SAMPLES_AT: u32 = core::mem::offset_of!(Block, samples) as u32;
const _: () = assert!(SAMPLES_AT == 4 && BLOCK_BYTES as usize == 4 + 2 * SAMPLES);

impl Block {
    pub const fn new() -> Block {
        Block { seq: AtomicU32::new(0), samples: [0; SAMPLES] }
    }
    /// The samples to write. Until `publish` the kernel takes nothing from this block.
    pub fn begin(&mut self) -> &mut [i16; SAMPLES] {
        self.seq.store(0, Ordering::Relaxed);
        // the 0 before the first sample: a reader that sees a new sample also sees the 0 (with its own fence)
        fence(Ordering::Release);
        &mut self.samples
    }
    /// The samples are complete: they are sound number `seq`.
    pub fn publish(&mut self, seq: u32) {
        self.seq.store(seq, Ordering::Release);
    }
}

impl Default for Block {
    fn default() -> Self {
        Block::new()
    }
}

/// The number after `seq`. 0 is no number (`Block::begin`), so the count goes on at 1 when it runs over.
pub const fn next_seq(seq: u32) -> u32 {
    match seq.wrapping_add(1) {
        0 => 1,
        n => n,
    }
}

pub mod op {
    pub const STATUS: u16 = 1;
    pub const START: u16 = 2;
    pub const STOP: u16 = 3;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Status,
    /// Play what is published in the `Block` at `addr`, which lies wholly inside the caller's own data memory (EFAULT
    /// otherwise). EBUSY when a START is in force, ENODEV without a sound output.
    Start {
        addr: u32,
    },
    /// Nothing more comes. Fine without a START.
    Stop,
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Status => op::STATUS,
            Request::Start { .. } => op::START,
            Request::Stop => op::STOP,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Status | Request::Stop => Ok(()),
            Request::Start { addr } => w.u32(addr),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match op {
            op::STATUS => Request::Status,
            op::START => Request::Start { addr: r.u32()? },
            op::STOP => Request::Stop,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request, id::SNDOUT, VERSION_MIN, VERSION, Kind::Request);

/// The output as it stands. Wire: present bool, running bool, queued u8, taken u32, late u32, focus u32.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The sound output was brought up. Without it START is ENODEV.
    pub present: bool,
    /// The clocks run: something is being played.
    pub running: bool,
    /// Blocks in the kernel that are not played yet, at most `QUEUE`.
    pub queued: u8,
    /// The number of the last block the kernel copied since START; 0 for none.
    pub taken: u32,
    /// How often since boot the output ran out of blocks although no STOP had come.
    pub late: u32,
    /// The process whose window is in front; 0 for none.
    pub focus: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Status(Status),
    Started,
    Stopped,
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Status(_) => op::STATUS,
            Reply::Started => op::START,
            Reply::Stopped => op::STOP,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Status(s) => {
                if s.queued > QUEUE {
                    return Err(WireError::BadValue);
                }
                w.bool(s.present)?;
                w.bool(s.running)?;
                w.u8(s.queued)?;
                w.u32(s.taken)?;
                w.u32(s.late)?;
                w.u32(s.focus)
            }
            Reply::Started | Reply::Stopped => Ok(()),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match op {
            op::STATUS => {
                let (present, running, queued) = (r.bool()?, r.bool()?, r.u8()?);
                if queued > QUEUE {
                    return Err(WireError::BadValue);
                }
                Reply::Status(Status { present, running, queued, taken: r.u32()?, late: r.u32()?, focus: r.u32()? })
            }
            op::START => Reply::Started,
            op::STOP => Reply::Stopped,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::SNDOUT, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    const S: Status = Status { present: true, running: true, queued: QUEUE, taken: 7, late: 2, focus: 41 };

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(Request, &[Request::Status, Request::Start { addr: 0x485F_2000 }, Request::Stop]);
        assert!((op::STATUS..=op::STOP).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[Reply::Status(S), Reply::Status(Status::default()), Reply::Started, Reply::Stopped]
        );
        assert!((op::STATUS..=op::STOP).all(|o| ops[o as usize]));
    }

    #[test]
    fn more_blocks_than_the_kernel_holds_is_no_status() {
        let mut buf = [0u8; 32];
        let mut w = Writer::new(&mut buf);
        assert_eq!(Reply::Status(Status { queued: QUEUE + 1, ..S }).put_body(&mut w), Err(WireError::BadValue));
    }

    #[test]
    fn a_block_has_no_number_while_it_is_written() {
        let mut b = Block::new();
        b.begin()[0] = 5;
        assert_eq!(b.seq.load(Ordering::Relaxed), 0);
        b.publish(1);
        assert_eq!((b.seq.load(Ordering::Relaxed), b.samples[0]), (1, 5));
        b.begin();
        assert_eq!(b.seq.load(Ordering::Relaxed), 0, "a published block that is written again is not finished");
    }

    #[test]
    fn the_numbers_go_round_past_zero() {
        assert_eq!((next_seq(0), next_seq(1), next_seq(u32::MAX)), (1, 2, 1));
    }

    #[test]
    fn no_app_manifest_can_name_the_sound_output() {
        use crate::manifest::SD_SERVICES;
        assert_eq!(SD_SERVICES & (1 << id::SNDOUT), 0);
    }
}
