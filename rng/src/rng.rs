//! The generator: seeding, reseeding, key erasure and the failure policy around RustCrypto's ChaCha20Rng.
use crate::health::{Health, HealthError, CLAIMED_MILLIBITS};
use crate::wipe;
use chacha20::rand_core::{Rng as _, SeedableRng};
use chacha20::ChaCha20Rng;
use sha2::{Digest, Sha256};

/// Counted entropy one seed takes in: twice a 256-bit seed, as SP 800-90C asks of a conditioned source.
pub const SEED_BITS: usize = 512;
/// Counted samples conditioned into one seed: `SEED_BITS` at the claimed `CLAIMED_MILLIBITS` each (1024 at 0.5 bit).
pub const SEED_WORDS: usize = SEED_BITS * 1000 / CLAIMED_MILLIBITS as usize;
const _: () = assert!(SEED_WORDS * CLAIMED_MILLIBITS as usize >= 2 * 256 * 1000);
/// Uncounted words (`Source::mix`) hashed into each seed besides the counted samples: they may add entropy, none is claimed.
pub const MIX_WORDS: usize = 16;
/// Raw samples that must pass the continuous tests before the FIRST seed (SP 800-90B's start-up test); their words are
/// discarded, never mixed into a seed. A source that is dead or stuck from power-up is refused before it seeds anything.
pub const STARTUP_WORDS: usize = 1024;
/// The most one request may ask for (the service's message size is far below it; the bound keeps a request short).
pub const MAX_REQUEST: usize = 256;
/// Bytes generated, or milliseconds, after which the generator reseeds.
pub const RESEED_BYTES: u64 = 1 << 20;
pub const RESEED_MS: u64 = 600_000;
/// After a failed seeding attempt the next one waits this long (ms), so a dead source costs one attempt per interval.
pub const RETRY_MS: u64 = 1_000;

/// Domain separation of the conditioner's output.
const DOMAIN: &[u8] = b"lichen-rng v2 seed";

/// The raw entropy source (the kernel's `ENTROPY` service, or a test's).
pub trait Source {
    /// One counted sample (on the P4 a SAR ADC code): health-tested, worth `CLAIMED_MILLIBITS`.
    fn sample(&mut self) -> Result<u32, SourceError>;
    /// One uncounted word (on the P4 the RNG_DATA register, which does not take the ADC in on rev 1): conditioned into the
    /// seed with the counted samples, but neither tested nor counted, so a bad one can cost nothing.
    fn mix(&mut self) -> Result<u32, SourceError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// The source is not running or its read failed.
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// More than `MAX_REQUEST` bytes asked.
    TooLarge,
    /// A seeding attempt failed recently: try again after `RETRY_MS`.
    Backoff,
    Source(SourceError),
    Health(HealthError),
}

pub struct Rng<S: Source> {
    src: S,
    gen: Option<ChaCha20Rng>,
    /// Bytes handed out since the last seed, and when it was seeded.
    bytes: u64,
    seeded_at: u64,
    /// No seeding attempt before this time.
    retry_at: u64,
    /// The start-up test passed since the last reset.
    started: bool,
}

impl<S: Source> Rng<S> {
    pub const fn new(src: S) -> Self {
        Rng { src, gen: None, bytes: 0, seeded_at: 0, retry_at: 0, started: false }
    }

    pub fn source(&mut self) -> &mut S {
        &mut self.src
    }

    /// Whether the generator holds a seeded state (it may still be due for a reseed).
    pub fn is_seeded(&self) -> bool {
        self.gen.is_some()
    }

    /// Drop the state (it wipes itself): the next request seeds anew, as after a restart.
    pub fn reset(&mut self) {
        self.gen = None;
        self.bytes = 0;
        self.retry_at = 0;
        self.started = false;
    }

    /// Fill `out` (at most `MAX_REQUEST` bytes) at time `now` (ms, forward-moving). Never a partial or fallback fill: on `Err`
    /// `out` is left zeroed.
    pub fn fill(&mut self, out: &mut [u8], now: u64) -> Result<(), Error> {
        if out.len() > MAX_REQUEST {
            wipe(out);
            return Err(Error::TooLarge);
        }
        let due = self.gen.is_none()
            || self.bytes.saturating_add(out.len() as u64) > RESEED_BYTES
            || now.saturating_sub(self.seeded_at) >= RESEED_MS;
        if due {
            if let Err(e) = self.seed(now) {
                wipe(out);
                return Err(e);
            }
        }
        let Some(g) = self.gen.as_mut() else { return Err(Error::Backoff) };
        g.fill_bytes(out);
        // key erasure: the next key is this generator's own output, the old one is gone before the call returns
        let mut next = [0u8; 32];
        g.fill_bytes(&mut next);
        *g = ChaCha20Rng::from_seed(next);
        wipe(&mut next);
        self.bytes += out.len() as u64;
        Ok(())
    }

    /// Seed or reseed from `SEED_WORDS` health-tested counted samples and `MIX_WORDS` uncounted words, mixed with the old
    /// key when there is one.
    fn seed(&mut self, now: u64) -> Result<(), Error> {
        if now < self.retry_at {
            return Err(Error::Backoff);
        }
        let batch = if self.started { self.collect() } else { self.startup().and_then(|()| self.collect()) };
        let mut digest = match batch {
            Ok(d) => d,
            Err(e) => {
                self.retry_at = now.saturating_add(RETRY_MS);
                return Err(e);
            }
        };
        let mut old = [0u8; 32];
        let have_old = if let Some(g) = self.gen.as_mut() {
            g.fill_bytes(&mut old);
            true
        } else {
            false
        };
        let mut h = Sha256::new();
        h.update(DOMAIN);
        h.update([have_old as u8]);
        if have_old {
            h.update(old);
        }
        h.update(digest);
        let mut key: [u8; 32] = h.finalize().into();
        self.gen = Some(ChaCha20Rng::from_seed(key));
        self.bytes = 0;
        self.seeded_at = now;
        wipe(&mut key);
        wipe(&mut old);
        wipe(&mut digest);
        Ok(())
    }

    /// The start-up test: `STARTUP_WORDS` samples through the continuous tests, then thrown away.
    fn startup(&mut self) -> Result<(), Error> {
        let mut health = Health::new();
        for _ in 0..STARTUP_WORDS {
            let w = self.src.sample().map_err(Error::Source)?;
            health.feed(w).map_err(Error::Health)?;
        }
        self.started = true;
        Ok(())
    }

    /// The SHA-256 of `SEED_WORDS` counted samples that all passed the continuous tests, then `MIX_WORDS` uncounted words;
    /// any failure (a read of either kind, a health test) throws the batch away.
    fn collect(&mut self) -> Result<[u8; 32], Error> {
        let mut health = Health::new();
        let mut h = Sha256::new();
        for _ in 0..SEED_WORDS {
            let w = self.src.sample().map_err(Error::Source)?;
            health.feed(w).map_err(Error::Health)?;
            h.update(w.to_le_bytes());
        }
        for _ in 0..MIX_WORDS {
            h.update(self.src.mix().map_err(Error::Source)?.to_le_bytes());
        }
        Ok(h.finalize().into())
    }
}

#[cfg(test)]
mod tests;
