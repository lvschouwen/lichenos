//! The entropy service (#773, `id::ENTROPY`): the kernel's side of the hardware noise source, served to the rng system
//! process only. The kernel owns the registers and the source's bring-up (a chip revision it has not been bench-verified
//! on fails closed); the rng process owns the health tests, the conditioning and the CSPRNG (`lichen-rng`). No SD app can
//! name the service (`SD_SERVICES`), and the service itself checks that the caller's kernel-attested pid is the running
//! rng process (EPERM otherwise, `kcore::entropysvc`), whatever a flash core app's manifest says.
//!
//! A sample is one RAW 32-bit word of the source, paced by the kernel to the rate the source was characterised at. Raw
//! means unconditioned and untested: nothing here is random until the caller has tested it. A request is at most
//! `MAX_WORDS` words.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// The most raw words one request returns (64 bytes: well inside one message).
pub const MAX_WORDS: u8 = 16;

pub mod op {
    pub const INFO: u16 = 1;
    pub const SAMPLE: u16 = 2;
}

wire_enum! {
    /// Where the source stands.
    pub enum State {
        /// Not brought up yet (the kernel does it on its first serve passes): ask again.
        Down = 0,
        /// The source runs and its samples can be read.
        Up = 1,
        /// The source cannot be used this boot (a chip revision not verified, a bring-up step that failed): no samples.
        Failed = 2,
    }
}

/// INFO's answer. Wire: state u8, chip major revision u8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub state: State,
    /// The chip's major revision as the eFuse reports it (a fact for the bench log, not for policy).
    pub chip_major: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Info,
    /// `words` raw samples, 1..=`MAX_WORDS`.
    Sample {
        words: u8,
    },
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::Sample { .. } => op::SAMPLE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info => Ok(()),
            Request::Sample { words } => {
                words_ok(words)?;
                w.u8(words)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Request::Info,
            op::SAMPLE => {
                let words = r.u8()?;
                words_ok(words)?;
                Request::Sample { words }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}

fn words_ok(words: u8) -> WireResult<()> {
    if (1..=MAX_WORDS).contains(&words) {
        Ok(())
    } else {
        Err(WireError::BadValue)
    }
}
payload!(Request, id::ENTROPY, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Info(Info),
    /// Raw samples, little-endian words: a multiple of 4 bytes, 4..=`MAX_WORDS` * 4.
    Words {
        data: &'a [u8],
    },
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info(_) => op::INFO,
            Reply::Words { .. } => op::SAMPLE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info(i) => {
                i.state.put(w)?;
                w.u8(i.chip_major)
            }
            Reply::Words { data } => {
                if data.is_empty() || !data.len().is_multiple_of(4) || data.len() > MAX_WORDS as usize * 4 {
                    return Err(WireError::BadValue);
                }
                w.u8((data.len() / 4) as u8)?;
                w.raw(data)
            }
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => {
                let state = State::get(r)?;
                Reply::Info(Info { state, chip_major: r.u8()? })
            }
            op::SAMPLE => {
                let n = r.u8()?;
                words_ok(n)?;
                Reply::Words { data: r.raw(n as usize * 4)? }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::ENTROPY, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    const DATA: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[Request::Info, Request::Sample { words: 1 }, Request::Sample { words: MAX_WORDS }]
        );
        assert!((op::INFO..=op::SAMPLE).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info(Info { state: State::Up, chip_major: 1 }),
                Reply::Info(Info { state: State::Failed, chip_major: 3 }),
                Reply::Words { data: &DATA },
            ]
        );
        assert!((op::INFO..=op::SAMPLE).all(|o| ops[o as usize]));
    }

    #[test]
    fn a_request_is_one_to_max_words_and_a_reply_whole_words() {
        let mut buf = [0u8; 64];
        for words in [0, MAX_WORDS + 1] {
            let mut w = Writer::new(&mut buf);
            assert_eq!(Request::Sample { words }.put_body(&mut w), Err(WireError::BadValue));
        }
        for bad in [&DATA[..0], &DATA[..5], &[0u8; MAX_WORDS as usize * 4 + 4][..]] {
            let mut w = Writer::new(&mut buf);
            assert_eq!(Reply::Words { data: bad }.put_body(&mut w), Err(WireError::BadValue));
        }
    }

    #[test]
    fn no_app_manifest_can_name_the_entropy_service() {
        use crate::manifest::SD_SERVICES;
        assert_eq!(SD_SERVICES & (1 << id::ENTROPY), 0);
    }
}
