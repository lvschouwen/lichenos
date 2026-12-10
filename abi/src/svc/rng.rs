//! The random service (#773, `id::RNG`): cryptographically strong random bytes for apps, from the rng system process
//! (`lichen-rng`: health-tested hardware entropy conditioned into a ChaCha20 CSPRNG, reseeded by volume and by time). The
//! kernel is not in the data path: the process asks the kernel's `ENTROPY` service for raw samples and nothing else.
//!
//! **Fallible and bounded, like `getrandom`.** A request asks for 1..=`MAX_BYTES` bytes and gets exactly that many or an
//! error, never a short or a fallback fill (no uptime, MAC or counter stands in). Errors are errnos on the call:
//! `EAGAIN` (the source is not up yet, a seeding attempt failed a moment ago, or the caller is over its quota: try again
//! later), `EIO` (the source failed its health tests or its read: the generator refuses until it recovers), `EINVAL`
//! (a length outside 1..=`MAX_BYTES`). An app that needs more than `MAX_BYTES` asks again (the SDK loops).
//!
//! The quota is per connection and overall (`lichen-rng`'s buckets): a flood of requests costs the flooder `EAGAIN`, not the
//! other apps their bytes.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// The most bytes one request returns (a message carries at most 240).
pub const MAX_BYTES: usize = 128;

pub mod op {
    pub const INFO: u16 = 1;
    pub const BYTES: u16 = 2;
}

wire_enum! {
    /// Where the generator stands.
    pub enum State {
        /// No seed yet: the source is not up, or the first seeding has not succeeded.
        Unseeded = 0,
        /// Seeded: requests are served (a reseed may still be due).
        Ready = 1,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Info,
    /// `len` random bytes, 1..=`MAX_BYTES`.
    Bytes {
        len: u8,
    },
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::Bytes { .. } => op::BYTES,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info => Ok(()),
            Request::Bytes { len } => {
                len_ok(len as usize)?;
                w.u8(len)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Request::Info,
            op::BYTES => {
                let len = r.u8()?;
                len_ok(len as usize)?;
                Request::Bytes { len }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}

fn len_ok(len: usize) -> WireResult<()> {
    if (1..=MAX_BYTES).contains(&len) {
        Ok(())
    } else {
        Err(WireError::BadValue)
    }
}
payload!(Request, id::RNG, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Info(State),
    /// Exactly the bytes asked for.
    Bytes {
        data: &'a [u8],
    },
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info(_) => op::INFO,
            Reply::Bytes { .. } => op::BYTES,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info(s) => s.put(w),
            Reply::Bytes { data } => {
                len_ok(data.len())?;
                w.u8(data.len() as u8)?;
                w.raw(data)
            }
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Reply::Info(State::get(r)?),
            op::BYTES => {
                let n = r.u8()? as usize;
                len_ok(n)?;
                Reply::Bytes { data: r.raw(n)? }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::RNG, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    const DATA: [u8; 5] = [1, 2, 3, 4, 5];

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[Request::Info, Request::Bytes { len: 1 }, Request::Bytes { len: MAX_BYTES as u8 }]
        );
        assert!((op::INFO..=op::BYTES).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[Reply::Info(State::Unseeded), Reply::Info(State::Ready), Reply::Bytes { data: &DATA }]
        );
        assert!((op::INFO..=op::BYTES).all(|o| ops[o as usize]));
    }

    #[test]
    fn a_length_is_one_to_max_bytes_on_both_sides() {
        let mut buf = [0u8; 256];
        for len in [0u8, MAX_BYTES as u8 + 1, 255] {
            assert_eq!(Request::Bytes { len }.put_body(&mut Writer::new(&mut buf)), Err(WireError::BadValue));
        }
        for bad in [&DATA[..0], &[0u8; MAX_BYTES + 1][..]] {
            assert_eq!(Reply::Bytes { data: bad }.put_body(&mut Writer::new(&mut buf)), Err(WireError::BadValue));
        }
    }
}
