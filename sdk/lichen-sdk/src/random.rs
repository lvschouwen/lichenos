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

/// One process-wide generator for crates that want `getrandom` (an SSH stack, `rand_core`'s `OsRng`; #762, #772): the
/// service connection is made on first use and kept; an app has one thread, and a call that finds the slot busy (from a
/// signal-like re-entry) is refused with `AGAIN`, never served from a second connection. A buffer is either all service
/// bytes or zeroed with an error (`Random::fill`).
pub struct Global<O: Os = Sys> {
    slot: core::cell::UnsafeCell<Option<Random<O>>>,
    busy: core::sync::atomic::AtomicBool,
}

// SAFETY: access to `slot` is guarded by `busy` (taken with `swap`, released on every path), so at most one reference to
// the slot exists at a time whichever threads call.
unsafe impl<O: Os> Sync for Global<O> {}

impl<O: Os> Global<O> {
    pub const fn new() -> Self {
        Self { slot: core::cell::UnsafeCell::new(None), busy: core::sync::atomic::AtomicBool::new(false) }
    }

    /// Fill `buf`; `os` makes the OS handle for the first connection. A failed connect is tried again on the next call.
    pub fn fill(&self, os: impl FnOnce() -> O, buf: &mut [u8]) -> Result<()> {
        use core::sync::atomic::Ordering::{AcqRel, Release};
        if self.busy.swap(true, AcqRel) {
            crate::abi::wipe(buf);
            return Err(Error::AGAIN);
        }
        // SAFETY: `busy` is held, see the `Sync` impl.
        let slot = unsafe { &mut *self.slot.get() };
        let r = (|| {
            if slot.is_none() {
                *slot = Some(Random::connect(os())?);
            }
            slot.as_mut().expect("connected above").fill(buf)
        })();
        if r.is_err() {
            crate::abi::wipe(buf);
        }
        self.busy.store(false, Release);
        r
    }
}

impl<O: Os> Default for Global<O> {
    fn default() -> Self {
        Self::new()
    }
}

/// The app's generator on the real system.
pub static GLOBAL: Global<Sys> = Global::new();

/// `getrandom`'s custom backend, written for you (`getrandom` 0.3): invoke it once in the app's root crate, build with
/// `RUSTFLAGS='--cfg getrandom_backend="custom"'` and have `getrandom` 0.3 in the app's own dependencies. Every crate that
/// asks `getrandom` (directly or through `rand_core`) then gets the rng service's bytes, or an error: there is no
/// fallback source, so a key is never made from anything weaker. The SDK does not define the symbol itself (it must
/// exist once in the final crate).
#[macro_export]
macro_rules! getrandom_custom_backend {
    () => {
        #[unsafe(no_mangle)]
        unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), ::getrandom::Error> {
            // SAFETY: getrandom hands a writable buffer of `len` bytes that may be uninitialised: it is zeroed first, so
            // the slice is initialised, and nothing else uses it during the call.
            let buf = unsafe {
                core::ptr::write_bytes(dest, 0, len);
                core::slice::from_raw_parts_mut(dest, len)
            };
            // codes: 1 the source is not ready or the app is over its quota (try again), 2 anything else
            $crate::random::GLOBAL
                .fill(|| $crate::os::Sys, buf)
                .map_err(|e| ::getrandom::Error::new_custom(if e == $crate::os::Error::AGAIN { 1 } else { 2 }))
        }
    };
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

    #[test]
    fn the_global_generator_connects_once_keeps_the_connection_and_zeroes_on_failure() {
        let os = MockOs::new();
        serve(&os, 0);
        let g: Global<&MockOs> = Global::new();
        let mut a = [0u8; 8];
        g.fill(|| &os, &mut a).unwrap();
        assert_eq!(a, [1, 2, 3, 4, 5, 6, 7, 8]);
        // the connection is kept: the factory is not asked again and the service's bytes run on
        let mut b = [0u8; 4];
        g.fill(|| panic!("connected twice"), &mut b).unwrap();
        assert_eq!(b, [9, 10, 11, 12]);
        // a re-entrant call is refused and its buffer zeroed
        g.busy.store(true, core::sync::atomic::Ordering::SeqCst);
        let mut c = [0xFFu8; 4];
        assert_eq!(g.fill(|| &os, &mut c), Err(Error::AGAIN));
        assert_eq!(c, [0; 4]);
        g.busy.store(false, core::sync::atomic::Ordering::SeqCst);
        // no service: an error, zeroed, and the next call tries to connect again
        let bare = MockOs::new();
        let g2: Global<&MockOs> = Global::new();
        let mut d = [0xFFu8; 4];
        assert!(g2.fill(|| &bare, &mut d).is_err());
        assert_eq!(d, [0; 4]);
        serve(&bare, 0);
        assert!(g2.fill(|| &bare, &mut d).is_ok());
    }
}
