extern crate std;
use super::*;
use std::vec::Vec;

/// A varied (not random) sample stream that the python generator in the issue's evidence reproduces; counts what was drawn.
struct Lcg {
    x: u32,
    drawn: usize,
    /// Fail every read while set.
    dead: bool,
    /// Return this constant forever while set (a stuck source).
    stuck: Option<u32>,
}

impl Lcg {
    fn new() -> Self {
        Lcg { x: 1, drawn: 0, dead: false, stuck: None }
    }
}

impl Source for Lcg {
    fn sample(&mut self) -> Result<u32, SourceError> {
        if self.dead {
            return Err(SourceError::Unavailable);
        }
        self.drawn += 1;
        if let Some(v) = self.stuck {
            return Ok(v);
        }
        self.x = self.x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        Ok(self.x)
    }
}

fn hex(b: &[u8]) -> std::string::String {
    b.iter().map(|x| std::format!("{x:02x}")).collect()
}

#[test]
fn the_primitives_keep_their_published_answers() {
    // RFC 8439 / DJB ChaCha20, zero key, zero nonce, counter 0: the keystream every ChaCha20 implementation starts with
    let mut g = ChaCha20Rng::from_seed([0; 32]);
    let mut b = [0u8; 32];
    g.fill_bytes(&mut b);
    assert_eq!(hex(&b), "76b8e0ada0f13d90405d6ae55386bd28bdd219b8a08ded1aa836efcc8b770dc7");
    // FIPS 180-4 example
    assert_eq!(hex(&Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

/// The whole composition against values computed outside this crate (python: hashlib SHA-256 and a from-the-RFC ChaCha20),
/// so a change to the seeding, the key erasure or the reseed mixing shows.
#[test]
fn the_seed_the_erasure_and_the_reseed_match_an_independent_computation() {
    let mut r = Rng::new(Lcg::new());
    let mut a = [0u8; 48];
    r.fill(&mut a, 0).unwrap();
    assert_eq!(
        hex(&a),
        "e688dc666385587c6bed30ec7f44bae37e591b20794b586b4efadfca91c20bc5fbe8028c91473792792841ef8e1a135e"
    );
    let mut b = [0u8; 16];
    r.fill(&mut b, 10).unwrap();
    assert_eq!(hex(&b), "50d25a2e933ac1325ee73512016246b3");
    assert_eq!(r.source().drawn, SEED_WORDS, "no reseed yet");
    let mut c = [0u8; 8];
    r.fill(&mut c, RESEED_MS).unwrap();
    assert_eq!(hex(&c), "9a6e818b6c3a27e0");
    assert_eq!(r.source().drawn, 2 * SEED_WORDS);
}

#[test]
fn nothing_is_handed_out_before_the_first_seed_and_there_is_no_fallback() {
    let mut s = Lcg::new();
    s.dead = true;
    let mut r = Rng::new(s);
    let mut out = [0xAAu8; 32];
    assert_eq!(r.fill(&mut out, 0), Err(Error::Source(SourceError::Unavailable)));
    assert_eq!(out, [0; 32], "an error leaves no bytes behind");
    assert!(!r.is_seeded());
    // a failed attempt waits before the next one
    assert_eq!(r.fill(&mut out, RETRY_MS - 1), Err(Error::Backoff));
    assert_eq!(r.fill(&mut out, RETRY_MS), Err(Error::Source(SourceError::Unavailable)));
    // the source comes back: the next attempt after the wait seeds
    r.source().dead = false;
    assert_eq!(r.fill(&mut out, 2 * RETRY_MS - 1), Err(Error::Backoff));
    r.fill(&mut out, 2 * RETRY_MS).unwrap();
    assert!(r.is_seeded() && out != [0; 32]);
}

#[test]
fn a_stuck_or_biased_source_never_seeds() {
    let mut s = Lcg::new();
    s.stuck = Some(0xDEAD_BEEF);
    let mut r = Rng::new(s);
    let mut out = [0u8; 16];
    assert_eq!(r.fill(&mut out, 0), Err(Error::Health(HealthError::Repetition)));
    assert!(!r.is_seeded());
    assert!(r.source().drawn < SEED_WORDS, "stopped at the first failing sample, no batch used");
}

#[test]
fn a_source_failing_at_reseed_stops_the_generator_until_it_recovers() {
    let mut r = Rng::new(Lcg::new());
    let mut out = [0u8; 32];
    r.fill(&mut out, 0).unwrap();
    r.source().dead = true;
    // still inside the interval: served from the seeded state
    r.fill(&mut out, RESEED_MS - 1).unwrap();
    // the interval is a limit: due and the source dead, so no bytes, though a seeded state exists
    out = [0xAA; 32];
    assert_eq!(r.fill(&mut out, RESEED_MS), Err(Error::Source(SourceError::Unavailable)));
    assert_eq!(out, [0; 32]);
    assert_eq!(r.fill(&mut out, RESEED_MS + 1), Err(Error::Backoff));
    r.source().dead = false;
    r.fill(&mut out, RESEED_MS + RETRY_MS).unwrap();
}

#[test]
fn the_byte_budget_forces_a_reseed_and_outputs_never_repeat() {
    let mut r = Rng::new(Lcg::new());
    let mut seen: Vec<[u8; 32]> = Vec::new();
    let mut total = 0u64;
    let mut buf = [0u8; MAX_REQUEST];
    while total <= RESEED_BYTES {
        r.fill(&mut buf, 5).unwrap();
        total += MAX_REQUEST as u64;
        if seen.len() < 64 {
            seen.push(buf[..32].try_into().unwrap());
        }
    }
    assert_eq!(r.source().drawn, 2 * SEED_WORDS, "exactly one reseed past the budget");
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 64);
}

#[test]
fn an_oversized_request_is_refused_and_a_reset_seeds_anew() {
    let mut r = Rng::new(Lcg::new());
    let mut big = [0u8; MAX_REQUEST + 1];
    assert_eq!(r.fill(&mut big, 0), Err(Error::TooLarge));
    assert!(!r.is_seeded(), "a refused request draws nothing");
    let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
    r.fill(&mut a, 0).unwrap();
    r.reset();
    assert!(!r.is_seeded());
    r.fill(&mut b, 0).unwrap();
    assert_ne!(a, b);
    assert_eq!(r.source().drawn, 2 * SEED_WORDS);
    // an empty request is fine and costs nothing once seeded
    r.fill(&mut [], 0).unwrap();
}
