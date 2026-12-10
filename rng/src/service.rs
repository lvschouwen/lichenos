//! The rng service's request logic (#773): quota, then the generator, with every failure as one of three answers the
//! process maps to errnos. Pure, so the whole policy (what a flood, a dead source or a bad length gets) runs on the host.
use crate::quota::Quota;
use crate::rng::{Error, Rng, Source, MAX_REQUEST};

/// Longest request the service takes (the wire's `MAX_BYTES`, kept here so the logic is tested at its limit).
pub const MAX_BYTES: usize = 128;
const _: () = assert!(MAX_BYTES <= MAX_REQUEST);

/// Why no bytes were given. The caller maps `Invalid` to EINVAL, `Again` to EAGAIN and `Io` to EIO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    /// The length is outside 1..=`MAX_BYTES`.
    Invalid,
    /// Over quota, the source not up yet, or a seeding attempt failed a moment ago: try later.
    Again,
    /// The source failed its health tests or its read: the generator refuses.
    Io,
}

pub struct Service<S: Source> {
    rng: Rng<S>,
    quota: Quota,
}

impl<S: Source> Service<S> {
    pub const fn new(src: S) -> Self {
        Service { rng: Rng::new(src), quota: Quota::new() }
    }

    pub fn is_seeded(&self) -> bool {
        self.rng.is_seeded()
    }

    pub fn source(&mut self) -> &mut S {
        self.rng.source()
    }

    /// Fill `out` (1..=`MAX_BYTES` bytes) for the process `pid` (the kernel-attested, generation-qualified pid of the caller,
    /// not a connection id: closing and reopening connections buys no fresh allowance) at `now` (ms). The quota is charged first, so a client
    /// cannot make the generator reseed (a few ms of raw sampling) faster than its allowance. On `Err` `out` is zeroed.
    pub fn bytes(&mut self, pid: u32, out: &mut [u8], now: u64) -> Result<(), Fail> {
        if out.is_empty() || out.len() > MAX_BYTES {
            out.fill(0);
            return Err(Fail::Invalid);
        }
        if !self.quota.take(pid, out.len() as u32, now) {
            out.fill(0);
            return Err(Fail::Again);
        }
        self.rng.fill(out, now).map_err(|e| match e {
            Error::TooLarge => Fail::Invalid,
            // the first seeding is waiting for the source, or a retry interval: not a verdict on the source
            Error::Backoff | Error::Source(_) => Fail::Again,
            Error::Health(_) => Fail::Io,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::CLIENT_CAPACITY;
    use crate::rng::{SourceError, RETRY_MS};

    struct Src {
        x: u32,
        dead: bool,
        stuck: bool,
    }
    impl Source for Src {
        fn sample(&mut self) -> Result<u32, SourceError> {
            if self.dead {
                return Err(SourceError::Unavailable);
            }
            if self.stuck {
                return Ok(7);
            }
            self.x = self.x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            Ok(self.x)
        }
        fn mix(&mut self) -> Result<u32, SourceError> {
            Ok(self.x)
        }
    }
    fn svc() -> Service<Src> {
        Service::new(Src { x: 1, dead: false, stuck: false })
    }

    #[test]
    fn a_request_gets_exactly_its_length_and_bad_lengths_get_nothing() {
        let mut s = svc();
        let mut b = [0u8; MAX_BYTES];
        assert_eq!(s.bytes(1, &mut b, 0), Ok(()));
        assert!(b.iter().any(|&x| x != 0));
        assert_eq!(s.bytes(1, &mut [], 0), Err(Fail::Invalid));
        let mut big = [0xAAu8; MAX_BYTES + 1];
        assert_eq!(s.bytes(1, &mut big, 0), Err(Fail::Invalid));
        assert!(big.iter().all(|&x| x == 0), "an error leaves nothing behind");
    }

    #[test]
    fn a_flood_gets_again_and_a_neighbour_is_served() {
        let mut s = svc();
        let mut b = [0u8; MAX_BYTES];
        for _ in 0..CLIENT_CAPACITY as usize / MAX_BYTES {
            assert_eq!(s.bytes(1, &mut b, 0), Ok(()));
        }
        assert_eq!(s.bytes(1, &mut b, 0), Err(Fail::Again));
        assert_eq!(s.bytes(2, &mut b, 0), Ok(()));
        assert_eq!(s.bytes(1, &mut b, 1_000), Ok(()), "a second later it may ask again");
    }

    #[test]
    fn a_dead_source_is_again_a_failing_one_is_io_and_nothing_falls_back() {
        let mut s = svc();
        s.source().dead = true;
        let mut b = [0u8; 16];
        assert_eq!(s.bytes(1, &mut b, 0), Err(Fail::Again));
        assert!(!s.is_seeded());
        s.source().dead = false;
        s.source().stuck = true;
        assert_eq!(s.bytes(1, &mut b, RETRY_MS), Err(Fail::Io));
        assert!(b.iter().all(|&x| x == 0));
        s.source().stuck = false;
        assert_eq!(s.bytes(1, &mut b, 2 * RETRY_MS), Ok(()));
        assert!(s.is_seeded());
    }

    #[test]
    fn the_allowance_belongs_to_the_process_not_to_its_connections() {
        // there is no per-connection call at all: the same pid keeps one allowance however many connections it opens and closes
        let mut s = svc();
        let mut b = [0u8; MAX_BYTES];
        while s.bytes(1, &mut b, 0).is_ok() {}
        assert_eq!(s.bytes(1, &mut b, 0), Err(Fail::Again));
    }
}
