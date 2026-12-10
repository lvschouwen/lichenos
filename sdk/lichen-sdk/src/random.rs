//! The random service (rng, service 10, #773): cryptographically strong random bytes, `getrandom`-shaped. An app never
//! reads a hardware register: the rng system process conditions health-tested hardware entropy and serves it here.
//!
//! **Fallible, bounded and all-or-nothing.** `fill` returns `Ok` only when the whole buffer holds service bytes; on any
//! error the buffer is zeroed and the caller must not use it (there is no fallback source, and a short fill would be a
//! trap for key material). Errors: `AGAIN` (the source is not up yet, a seeding attempt failed a moment ago, or this app is
//! over its quota: wait and try again), `IO` (the source failed its health tests: no bytes until it recovers), plus the
//! transport's own (a service that ended: `PIPE`/`TIMEDOUT`, the next call connects again). The service answers at most
//! `MAX_BYTES` a request, so a large buffer is several calls and each is charged to the quota.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::rng::{Reply, Request};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::rng::{State, MAX_BYTES};

#[derive(Debug)]
pub struct Random<O: Os = Sys> {
    c: Client<O>,
}

impl<O: Os> Random<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Random { c: Client::connect(os, id::RNG, None)? })
    }

    /// Whether the generator has been seeded (an `Unseeded` one answers `fill` with `AGAIN` until the source is up).
    pub fn state(&mut self) -> Result<State> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Info, &mut b)? {
            Reply::Info(s) => Ok(s),
            _ => Err(Error::PROTO),
        }
    }

    /// Fills the whole of `buf` with random bytes, or fails and leaves it zeroed.
    pub fn fill(&mut self, buf: &mut [u8]) -> Result<()> {
        let r = self.fill_inner(buf);
        if r.is_err() {
            crate::abi::wipe(buf);
        }
        r
    }

    fn fill_inner(&mut self, buf: &mut [u8]) -> Result<()> {
        for chunk in buf.chunks_mut(MAX_BYTES) {
            let mut b = [0; MSG_MAX];
            let want = chunk.len();
            let r = self.c.call_plain::<_, Reply>(&Request::Bytes { len: want as u8 }, &mut b);
            let out = match r {
                Ok(Reply::Bytes { data }) if data.len() == want => {
                    chunk.copy_from_slice(data);
                    Ok(())
                }
                // a service that answers with the wrong count, or the wrong op, is not one to take bytes from
                Ok(_) => Err(Error::PROTO),
                Err(e) => Err(e),
            };
            // the reply buffer held the bytes: it does not outlive the call
            crate::abi::wipe(&mut b);
            out?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::abi::svc::rng;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;

    /// A service handing out 1, 2, 3, ... byte values, `lie` bytes short when set.
    fn serve(os: &MockOs, lie: usize) {
        let mut next = 0u8;
        os.serve(id::RNG, move |_, bytes| {
            let (h, req) = msg::decode::<rng::Request>(bytes).unwrap();
            match req.unwrap() {
                rng::Request::Info => reply(&h, &rng::Reply::Info(State::Ready), None),
                rng::Request::Bytes { len } => {
                    let v: std::vec::Vec<u8> = (0..len as usize - lie)
                        .map(|_| {
                            next = next.wrapping_add(1);
                            next
                        })
                        .collect();
                    if v.is_empty() {
                        return error(&h, crate::abi::err::EAGAIN);
                    }
                    reply(&h, &rng::Reply::Bytes { data: &v }, None)
                }
            }
        });
    }

    #[test]
    fn a_large_buffer_is_several_requests_and_all_of_it_is_filled() {
        let os = MockOs::new();
        serve(&os, 0);
        let mut r = Random::connect(&os).unwrap();
        assert_eq!(r.state(), Ok(State::Ready));
        let mut b = [0u8; MAX_BYTES * 2 + 5];
        r.fill(&mut b).unwrap();
        // three requests: 128, 128 and 5 bytes, the values running on
        assert_eq!(b[0], 1);
        assert_eq!(b[MAX_BYTES], 129);
        assert_eq!(b[b.len() - 1], 5u8.wrapping_add((MAX_BYTES * 2) as u8));
        assert!(r.fill(&mut []).is_ok(), "an empty buffer asks for nothing");
    }

    #[test]
    fn an_error_anywhere_leaves_the_whole_buffer_zeroed() {
        let os = MockOs::new();
        let mut calls = 0;
        os.serve(id::RNG, move |_, bytes| {
            let (h, req) = msg::decode::<rng::Request>(bytes).unwrap();
            let rng::Request::Bytes { len } = req.unwrap() else { return error(&h, crate::abi::err::EINVAL) };
            calls += 1;
            if calls == 2 {
                return error(&h, crate::abi::err::EAGAIN);
            }
            reply(&h, &rng::Reply::Bytes { data: &std::vec![0xAB; len as usize] }, None)
        });
        let mut r = Random::connect(&os).unwrap();
        let mut b = [0xFFu8; MAX_BYTES * 2];
        assert_eq!(r.fill(&mut b), Err(Error::AGAIN));
        assert!(b.iter().all(|&x| x == 0), "the first chunk's bytes are gone too");
    }

    #[test]
    fn a_service_that_answers_short_is_not_believed() {
        let os = MockOs::new();
        serve(&os, 1);
        let mut r = Random::connect(&os).unwrap();
        let mut b = [0xFFu8; 16];
        assert_eq!(r.fill(&mut b), Err(Error::PROTO));
        assert_eq!(b, [0; 16]);
    }
}
