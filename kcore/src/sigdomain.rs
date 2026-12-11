//! Signature domains (#875): one Ed25519 verify, two authorities that never share a signature. Every signed message
//! is `tag || message`, the tag naming what the signature may authorise, so a signature made for an app package can
//! never verify as a firmware update manifest or the reverse, even when the same key made both (a mistake the key
//! custody rules forbid, and one the format survives). The keys also live in different types: a `FirmwareKey` is in the
//! kernel's constants, a `PublisherKey` in the user's trust store, and no function takes the other.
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

/// Whether `sig` is `key`'s signature over `domain.tag() || msg`.
pub(crate) fn verify(domain: Domain, key: &[u8; 32], msg: &[u8], sig: &[u8]) -> bool {
    let mut buf = [0u8; MSG_MAX];
    let (Some(m), Ok(pk), Ok(sig)) =
        (tagged(domain, msg, &mut buf), PublicKey::from_slice(key), Signature::from_slice(sig))
    else {
        return false;
    };
    pk.verify(m, &sig).is_ok()
}
