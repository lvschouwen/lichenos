//! Fuzz checks shared by every service payload's tests (#624). Two halves: an exhaustive deterministic part (every
//! truncation, every bit flip, a trailing byte), and proptest for the random part (overwrites of valid messages,
//! random bodies under every op), so a long run (`PROPTEST_CASES=100000`) explores further and a failure shrinks.

pub const CASES: u32 = 1024;

pub fn runner() -> proptest::test_runner::TestRunner {
    use proptest::test_runner::{Config, TestRunner};
    let cases = std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(CASES);
    TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() })
}

/// `check_payload!(Type, samples)`: for every sample, it encodes and decodes to an equal value, and its bytes survive
/// these attacks without a panic, where any mutation that still decodes re-encodes (at the header's version) to the
/// same bytes, one encoding per value:
/// - every truncation, and every single-bit flip (for every op with a body, some flips inside the body must still
///   decode, or the canonical half proves nothing for that op);
/// - one more body byte with the length field grown to match: `Reader::finish` must refuse it as `Trailing`;
/// - proptest: random overwrites of a sample, and random bodies under a valid header for ops 0..24.
///
/// Returns which ops (mod 64) the samples covered. A macro, not a generic function: the payload types borrow from the
/// buffer, and each decode needs the type at the buffer's own lifetime.
macro_rules! check_payload {
    ($ty:ident, $samples:expr) => {{
        use proptest::prelude::*;
        use $crate::msg::{decode, encode, encode_at, Payload, HEADER_LEN, MSG_MAX};
        use $crate::wire::WireError;
        /// Whether `m` decodes; panics if it decodes to a value with a second encoding.
        fn canonical(m: &[u8]) -> bool {
            match decode::<$ty>(m) {
                Ok((h, Ok(p))) => {
                    let mut out = [0u8; MSG_MAX];
                    let n = encode_at(&p, h.version, h.txn, &mut out).expect("a decoded value re-encodes");
                    assert_eq!(&out[..n], m, "{p:?} has two encodings");
                    true
                }
                _ => false,
            }
        }
        let samples: &[$ty] = $samples;
        assert!(!samples.is_empty());
        let mut ops = [false; 64];
        // per op: body bytes flipped, and flips that still decoded (review L9: reach is per op, not overall)
        let (mut body_bytes, mut body_hits) = ([0usize; 64], [0usize; 64]);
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
                let mut long = buf;
                long[6..8].copy_from_slice(&((n + 1 - HEADER_LEN) as u16).to_le_bytes());
                long[n] = 0;
                let e = decode::<$ty>(&long[..n + 1]).map(|_| ());
                assert_eq!(e, Err(WireError::Trailing), "sample {i}: a trailing body byte");
            }
            let o = s.op() as usize % 64;
            body_bytes[o] += n - HEADER_LEN;
            for bit in 0..n * 8 {
                let mut m = buf;
                m[bit / 8] ^= 1 << (bit % 8);
                if canonical(&m[..n]) && bit / 8 >= HEADER_LEN {
                    body_hits[o] += 1;
                }
            }
        }
        for o in 0..64 {
            assert!(body_bytes[o] == 0 || body_hits[o] > 0, "op {o}: no body mutation ever decoded");
        }
        let pick = 0..samples.len();
        let edits = prop::collection::vec((any::<usize>(), any::<u8>()), 1..6);
        $crate::testkit::runner()
            .run(&(pick.clone(), edits), |(i, edits)| {
                let mut m = [0u8; MSG_MAX];
                let n = encode(&samples[i], 7, &mut m).unwrap();
                for (at, v) in edits {
                    m[at % n] = v;
                }
                canonical(&m[..n]);
                Ok(())
            })
            .unwrap();
        let body = prop::collection::vec(any::<u8>(), 0..MSG_MAX - HEADER_LEN + 1);
        $crate::testkit::runner()
            .run(&(pick, 0u16..24, body), |(i, op, body)| {
                let mut m = [0u8; MSG_MAX];
                encode(&samples[i], 7, &mut m).unwrap();
                m[4..6].copy_from_slice(&op.to_le_bytes());
                m[6..8].copy_from_slice(&(body.len() as u16).to_le_bytes());
                m[HEADER_LEN..HEADER_LEN + body.len()].copy_from_slice(&body);
                canonical(&m[..HEADER_LEN + body.len()]);
                Ok(())
            })
            .unwrap();
        ops
    }};
}
pub(crate) use check_payload;
