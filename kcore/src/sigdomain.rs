//! Signature domains (#875): one Ed25519 verify, two authorities that never share a signature. Every signed message
//! is `tag || message`, the tag naming what the signature may authorise, so a signature made for an app package can
//! never verify as a firmware update manifest or the reverse, even when the same key made both (a mistake the key
//! custody rules forbid, and one the format survives). The keys also live in different types: a `FirmwareKey` is in the
//! boot stage's record, a `PublisherKey` in the user's trust store, and no function takes the other.
use ed25519_compact::{PublicKey, Signature};

/// The longest message (tag included) a verify handles: a stack buffer, no allocation.
pub const MSG_MAX: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    /// An OS update manifest (`updsig`).
    Firmware,
    /// An app package manifest (`apppkg`).
    App,
}

impl Domain {
    pub const fn tag(self) -> &'static [u8] {
        match self {
            Domain::Firmware => b"lichen/fw-update/v1\0",
            Domain::App => b"lichen/app-pkg/v1\0",
        }
    }
}

/// A key the kernel trusts for firmware updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareKey(pub [u8; 32]);

impl FirmwareKey {
    /// A key constant from its 64 hex digits, as `release_key.py public` prints them. Anything else stops the build.
    pub const fn hex(s: &str) -> Self {
        const fn digit(c: u8) -> u8 {
            match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                _ => panic!("a public key is 64 lower-case hex digits"),
            }
        }
        let b = s.as_bytes();
        assert!(b.len() == 64, "a public key is 64 lower-case hex digits");
        let mut k = [0u8; 32];
        let mut i = 0;
        while i < 32 {
            k[i] = digit(b[2 * i]) << 4 | digit(b[2 * i + 1]);
            i += 1;
        }
        Self(k)
    }
}

/// A key a user trusts as an app publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublisherKey(pub [u8; 32]);

/// `tag || msg` into `buf`; None when it does not fit.
pub fn tagged<'a>(domain: Domain, msg: &[u8], buf: &'a mut [u8; MSG_MAX]) -> Option<&'a [u8]> {
    let tag = domain.tag();
    let n = tag.len() + msg.len();
    buf.get_mut(..n)?;
    buf[..tag.len()].copy_from_slice(tag);
    buf[tag.len()..n].copy_from_slice(msg);
    Some(&buf[..n])
}

/// Whether `sig` is `key`'s signature over `domain.tag() || msg` (at most `MSG_MAX` bytes, as `tagged` builds it).
///
/// The tag and the message are hashed one after the other (Ed25519's SHA-512 over `R || A || tag || msg`), the same
/// digest `tagged` would give, without a `MSG_MAX` copy on the stack: this verify is the deepest call of the kernel
/// (an SD package install under the serve loop, #935), and the buffer was 1 KiB of it.
pub(crate) fn verify(domain: Domain, key: &[u8; 32], msg: &[u8], sig: &[u8]) -> bool {
    let tag = domain.tag();
    if tag.len() + msg.len() > MSG_MAX {
        return false;
    }
    let (Ok(pk), Ok(sig)) = (PublicKey::from_slice(key), Signature::from_slice(sig)) else { return false };
    let Ok(mut st) = pk.verify_incremental(&sig) else { return false };
    st.absorb(tag);
    st.absorb(msg);
    st.verify().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use ed25519_compact::{KeyPair, Seed};

    fn signed(domain: Domain, msg: &[u8]) -> ([u8; 32], [u8; 64]) {
        let kp = KeyPair::from_seed(Seed::new([7; 32]));
        let mut buf = [0u8; MSG_MAX];
        let m = tagged(domain, msg, &mut buf).unwrap();
        (*kp.pk, *kp.sk.sign(m, None))
    }

    #[test]
    fn a_signature_verifies_over_its_own_tag_and_message_only() {
        let (pk, sig) = signed(Domain::App, b"manifest bytes");
        assert!(verify(Domain::App, &pk, b"manifest bytes", &sig));
        assert!(!verify(Domain::Firmware, &pk, b"manifest bytes", &sig), "another domain");
        assert!(!verify(Domain::App, &pk, b"manifest bytez", &sig), "another message");
        let mut bad = sig;
        bad[10] ^= 1;
        assert!(!verify(Domain::App, &pk, b"manifest bytes", &bad), "a flipped signature bit");
        assert!(!verify(Domain::App, &pk, b"manifest bytes", &sig[..63]), "a short signature");
    }

    #[test]
    fn the_longest_message_verifies_and_one_byte_more_is_refused() {
        let room = MSG_MAX - Domain::App.tag().len();
        let long = [0x5Au8; MSG_MAX];
        let (pk, sig) = signed(Domain::App, &long[..room]);
        assert!(verify(Domain::App, &pk, &long[..room], &sig));
        // a signer cannot build a longer one (`tagged` refuses it), and verify refuses it too
        let mut buf = [0u8; MSG_MAX];
        assert!(tagged(Domain::App, &long[..room + 1], &mut buf).is_none());
        let kp = KeyPair::from_seed(Seed::new([7; 32]));
        let mut whole = std::vec::Vec::from(Domain::App.tag());
        whole.extend_from_slice(&long[..room + 1]);
        let sig = *kp.sk.sign(&whole, None);
        assert!(!verify(Domain::App, &pk, &long[..room + 1], &sig));
    }
}
