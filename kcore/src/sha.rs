//! One SHA-256 for the kernel's resident hashing (#793): the system-image checks and the KCOLD install share this single
//! out-of-line copy of the hasher instead of each call site inlining its own `update` and `finalize` (about 580 bytes each
//! with the compact soft backend, in an image that has no room to spare).
use sha2::{Digest, Sha256};

/// SHA-256 of the concatenation of `parts`.
#[inline(never)]
pub fn sha256_parts(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_hash_as_their_concatenation() {
        let whole = Sha256::digest(b"lichen kcold sha");
        assert_eq!(sha256_parts(&[b"lichen ", b"kcold", b" sha"]), whole.as_slice());
        assert_eq!(sha256_parts(&[]), Sha256::digest(b"").as_slice());
    }
}
