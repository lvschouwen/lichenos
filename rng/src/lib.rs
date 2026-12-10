//! Lichen's entropy policy (#773): raw hardware samples are health-tested, conditioned into a seed, and a maintained CSPRNG
//! (RustCrypto's ChaCha20Rng, no cipher code of ours) is seeded and reseeded from them. Pure logic behind a `Source` seam, so
//! the policy and its failures run on the host; the kernel owns the hardware (`ENTROPY`), the rng system process owns this.
//! No protocol crypto, no key storage: only "give me random bytes", fallibly.
//!
//! - **Never from statistics alone.** A sample is raw hardware output: it is checked by the SP 800-90B continuous tests
//!   (`health`, repetition count and adaptive proportion, cutoffs for the claimed `CLAIMED_MILLIBITS`, derived from bench
//!   data in `health`), and a seed is a SHA-256 conditioning of `SEED_WORDS` tested samples, twice the entropy a 256-bit
//!   seed needs under the claim, plus `MIX_WORDS` uncounted words (`Source::mix`) that add what they may and count for nothing.
//! - **Fail closed.** No bytes before the first seed; a failing source, a failed health test or a seed that cannot be had
//!   gives an error, never a fallback (no uptime, MAC or fixed seed). After a failure the next attempt waits `RETRY_MS`.
//! - **Reseed.** Every `RESEED_BYTES` generated or `RESEED_MS` elapsed the state is reseeded from fresh samples mixed with
//!   the old key; if that fails the generator refuses until it succeeds (the interval is a limit, not a hint).
//! - **Key erasure.** After each request the key is replaced by the generator's own next output, so a later compromise of
//!   the state does not reveal what was already handed out.
#![no_std]

mod health;
mod quota;
mod rng;
mod service;

pub use health::{Health, HealthError, APT_CUTOFF, APT_WINDOW, CLAIMED_MILLIBITS, RCT_CUTOFF};
pub use quota::{Quota, CLIENTS, CLIENT_CAPACITY, CLIENT_REFILL_PER_S, TOTAL_CAPACITY, TOTAL_REFILL_PER_S};
pub use rng::{
    Error, Rng, Source, SourceError, MAX_REQUEST, MIX_WORDS, RESEED_BYTES, RESEED_MS, RETRY_MS, SEED_BITS, SEED_WORDS,
    STARTUP_WORDS,
};
pub use service::{Fail, Service, MAX_BYTES};

/// Overwrite `buf` with zeros so the compiler cannot drop the stores.
pub fn wipe(buf: &mut [u8]) {
    use zeroize::Zeroize;
    buf.zeroize();
}
