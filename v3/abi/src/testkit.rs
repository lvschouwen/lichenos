//! Fuzz-style checks shared by every layout's tests (#624). proptest is not a dependency of this crate (adding one
//! would change Cargo.lock for the apps), so this is a small deterministic generator with fixed seeds: every run
//! covers the same cases, and a failure names the sample.

/// xorshift32: deterministic, no dependency.
pub struct Rng(u32);
impl Rng {
    pub fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }
    pub fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() as usize) % n.max(1)
    }
}

pub const ROUNDS: usize = 4000;

/// `check_payload!(Type, samples)`: for every sample, it encodes and decodes to an equal value, and its bytes survive
/// these attacks without a panic, where any mutation that still decodes re-encodes to the same bytes (one encoding
/// per value): every truncation, a trailing byte, every single-bit flip, random byte overwrites, then fully random
/// buffers with this type's header. A macro, not a generic function: the payload types borrow from the buffer, and
/// each decode needs the type at the buffer's own lifetime.
macro_rules! check_payload {
    ($ty:ident, $samples:expr) => {{
        use $crate::msg::{decode, encode, Payload, HEADER_LEN, MSG_MAX};
        use $crate::testkit::{Rng, ROUNDS};
        fn canonical(m: &[u8]) {
            if let Ok((h, Ok(p))) = decode::<$ty>(m) {
                let mut out = [0u8; MSG_MAX];
                let n = encode(&p, h.txn, &mut out).expect("a decoded value re-encodes");
                assert_eq!(&out[..n], m, "{p:?} has two encodings");
            }
        }
        let samples: &[$ty] = $samples;
        assert!(!samples.is_empty());
        let mut rng = Rng::new(0x624 ^ <$ty as Payload>::SERVICE as u32 ^ (<$ty as Payload>::KIND as u32) << 16);
        let mut ops = [false; 64];
        for (i, s) in samples.iter().enumerate() {
            ops[s.op() as usize % 64] = true;
            let mut buf = [0u8; MSG_MAX];
            let n = encode(s, 7, &mut buf).unwrap_or_else(|e| panic!("sample {i} {s:?}: {e:?}"));
            let (_, got) = decode::<$ty>(&buf[..n]).unwrap();
            assert_eq!(got.as_ref(), Ok(s), "sample {i}");
            for cut in 0..n {
                assert!(decode::<$ty>(&buf[..cut]).is_err(), "sample {i} cut at {cut} still decodes");
            }
            if n < MSG_MAX {
                // a trailing byte, with the length field still saying n
                assert!(decode::<$ty>(&buf[..n + 1]).is_err(), "sample {i} with a trailing byte decodes");
            }
            for bit in 0..n * 8 {
                let mut m = buf;
                m[bit / 8] ^= 1 << (bit % 8);
                canonical(&m[..n]);
            }
            for _ in 0..ROUNDS / samples.len() {
                let mut m = buf;
                for _ in 0..1 + rng.below(4) {
                    m[rng.below(n)] = rng.next() as u8;
                }
                canonical(&m[..n]);
            }
        }
        // a valid header for this type over a random body: reaches every op's decoder with garbage
        for _ in 0..ROUNDS {
            let mut m = [0u8; MSG_MAX];
            let n = HEADER_LEN + rng.below(MSG_MAX - HEADER_LEN + 1);
            let probe = &samples[rng.below(samples.len())];
            encode(probe, 7, &mut m).unwrap();
            for b in m[HEADER_LEN..n].iter_mut() {
                *b = rng.next() as u8;
            }
            m[4..6].copy_from_slice(&(rng.below(24) as u16).to_le_bytes());
            m[6..8].copy_from_slice(&((n - HEADER_LEN) as u16).to_le_bytes());
            canonical(&m[..n]);
        }
        ops
    }};
}
pub(crate) use check_payload;
