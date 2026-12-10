//! The entropy service on the IPC router (#773, `svc::id::ENTROPY`, protocol `svc::entropy`): the kernel's side of the
//! hardware noise source for the rng system process. Pure logic behind a `Host` seam; `kernel/src/prod/entropydrv.rs`
//! implements the seam over the registers (cold code, KCOLD).
//!
//! - **Who:** only the rng process (`Host::is_rng`, the supervisor's role for the connection's pid, kernel-attested),
//!   whatever the manifest mask let through. Everyone else gets EPERM, before the request is even decoded further.
//! - **Raw and untrusted:** a word is unconditioned: a noise code (`CODES`, counted by the caller) or an RNG_DATA word
//!   (`SAMPLE`, mixed uncounted). The kernel does no statistical health testing and no conditioning (those are the rng
//!   process's, `lichen-rng`): it owns the hardware, checks only that the ADC is converting on its channel, and refuses to
//!   read when the bring-up did not succeed.
//! - **Fail closed:** a source that is not `Up` answers no samples: `Down` is EAGAIN (ask again, the bring-up has not run
//!   yet), `Failed` is ENODEV. A read that fails is EIO, never a partial or a made-up word.
//! - **Bounded:** at most `MAX_WORDS` words per request; the host paces the reads to the rate the source was
//!   characterised at, so a call costs the serve loop at most `MAX_WORDS` read intervals, or for codes `MAX_WORDS` times the
//!   host's bound on zero reads per code (16 x 41 x 14 us, about 9 ms, on the P4).
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::entropy::{Info, Reply, Request, State, MAX_WORDS};
use lichen_abi::svc::id;
use lichen_abi::wire::WireError;

/// A raw read the host could not do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadError;

/// What the entropy service needs from the machine.
pub trait Host {
    /// Is process `pid` (the connection's, kernel-attested) the rng system service?
    fn is_rng(&self, pid: u32) -> bool;
    /// The source as the driver knows it now.
    fn info(&self) -> Info;
    /// One RNG_DATA word (the host waits out the source's minimum read interval).
    fn sample(&mut self) -> Result<u32, ReadError>;
    /// One noise source code (the host paces the reads, skips the ADC's zero read artefact and bounds how many it skips).
    fn code(&mut self) -> Result<u32, ReadError>;
    /// Called after a batch of reads, and after a read that failed: whether the ADC still converts on its channel. A batch
    /// read while it did not is refused (#773, review H1); a host that finds the source dead marks it `Failed` here.
    fn batch_ok(&mut self) -> bool;
}

pub struct EntropySvc<H: Host> {
    host: H,
}

impl<H: Host> EntropySvc<H> {
    pub const fn new(host: H) -> Self {
        EntropySvc { host }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// The `words` raw words (codes when `codes`, else RNG_DATA words) as little-endian bytes in `out`, or the errno.
    fn sample(&mut self, words: u8, codes: bool, out: &mut [u8; MAX_WORDS as usize * 4]) -> Result<usize, isize> {
        match self.host.info().state {
            State::Up => {}
            State::Down => return Err(err::EAGAIN),
            State::Failed => return Err(err::ENODEV),
        }
        let n = words as usize * 4;
        for chunk in out[..n].as_chunks_mut::<4>().0 {
            let w = if codes { self.host.code() } else { self.host.sample() };
            match w {
                Ok(w) => *chunk = w.to_le_bytes(),
                Err(_) => {
                    lichen_abi::wipe(out);
                    // the host judges the source after a failed read too: a dead ADC must not stay `Up` for INFO and SAMPLE
                    self.host.batch_ok();
                    return Err(err::EIO);
                }
            }
        }
        if !self.host.batch_ok() {
            lichen_abi::wipe(out);
            return Err(err::EIO);
        }
        Ok(n)
    }
}

impl<H: Host> Services for EntropySvc<H> {
    fn exists(&self, service: u16) -> bool {
        service == id::ENTROPY
    }

    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        if !self.host.is_rng(c.pid) {
            return SvcOut::Fail(err::EPERM);
        }
        let Some(msg) = buf.get(..len) else { return SvcOut::Fail(err::EINVAL) };
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        let mut words = [0u8; MAX_WORDS as usize * 4];
        let out = match req {
            Request::Info => Ok(None),
            Request::Sample { words: n } => self.sample(n, false, &mut words).map(|n| Some((n, false))),
            Request::Codes { words: n } => self.sample(n, true, &mut words).map(|n| Some((n, true))),
        };
        let rep = match out {
            Ok(None) => Reply::Info(self.host.info()),
            Ok(Some((n, false))) => Reply::Words { data: &words[..n] },
            Ok(Some((n, true))) => Reply::Codes { data: &words[..n] },
            Err(e) => return SvcOut::Fail(e),
        };
        let r = encode_at(&rep, h.version, h.txn, buf);
        // the raw words live on in no buffer of ours but the reply
        lichen_abi::wipe(&mut words);
        match r {
            Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Err(_) => SvcOut::Fail(err::EINVAL),
        }
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, _c: &ConnInfo) {}

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}

#[cfg(test)]
mod tests;
