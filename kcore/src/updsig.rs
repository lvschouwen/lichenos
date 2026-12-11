//! The update trust check (#866): an Ed25519 signature over a fixed-layout manifest that names the SHA-256 of every
//! image an update writes. Integrity hashes are not authentication; the hashes are trusted only because a key the
//! kernel holds signed them. Pure logic: the transports (card, USB, later the network) hand the bytes here and never
//! decide trust themselves.
//!
//! # Manifest (little-endian, exactly `MANIFEST_LEN` bytes, no trailing bytes)
//! | off | len | field |
//! |---|---|---|
//! | 0 | 4 | magic `LSUM` |
//! | 4 | 1 | format (1) |
//! | 5 | 1 | key id: the trusted slot (0 or 1) that must verify it |
//! | 6 | 2 | link major of the P4 <-> C6 pair the images speak |
//! | 8 | 4 | version of this update |
//! | 12 | 4 | min version: the oldest installed version that may update to this one |
//! | 16 | 36 | P4 slot image: length u32, SHA-256 |
//! | 52 | 36 | C6 image (the bundle's kernel part): length u32, SHA-256 |
//! | 88 | 36 | C6 stage: length u32, SHA-256 |
//!
//! The signature (64 bytes) covers the manifest bytes exactly as received, key id included, so a verifier never
//! re-serialises. The key id picks one of two trusted keys (rotation: the old and the new key are both accepted until a
//! kernel drops one). An empty slot is `None`, never an all-zero key.
//!
//! # Versions
//! `version >= installed` (no rollback) and `installed >= min_version` (a release may demand an intermediate step).
use crate::p4up::Expect;
use ed25519_compact::{PublicKey, Signature};
use sha2::{Digest, Sha256};

pub const MANIFEST_LEN: usize = 124;
pub const SIG_LEN: usize = 64;
/// Manifest plus signature: what a transport delivers.
pub const SIGNED_LEN: usize = MANIFEST_LEN + SIG_LEN;
pub const KEY_SLOTS: usize = 2;
const MAGIC: [u8; 4] = *b"LSUM";
const FORMAT: u8 = 1;

/// The trusted public keys; `None` is an empty slot.
pub type TrustedKeys = [Option<[u8; 32]>; KEY_SLOTS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not `MANIFEST_LEN` bytes (too short, or trailing bytes), or the signature is not `SIG_LEN`.
    Length,
    /// Wrong magic or format.
    Format,
    /// The key id names no trusted key (out of range, or an empty slot).
    UnknownKey,
    /// The signature does not verify under the named key.
    BadSignature,
    /// The version is older than the installed one.
    Rollback,
    /// The installed version is older than the update's `min_version`.
    TooOld,
    /// An image's length or SHA-256 differs from the signed one.
    HashMismatch,
}

impl Error {
    /// The console reply's `reason=`.
    pub const fn name(self) -> &'static str {
        match self {
            Error::Length => "sig_length",
            Error::Format => "sig_format",
            Error::UnknownKey => "sig_unknown_key",
            Error::BadSignature => "sig_bad",
            Error::Rollback => "sig_rollback",
            Error::TooOld => "sig_too_old",
            Error::HashMismatch => "sig_hash",
        }
    }
}

/// A signed image: its length and SHA-256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    pub len: u32,
    pub sha256: [u8; 32],
}

impl Image {
    /// Whether `len` bytes hashing to `sha256` are the signed image.
    pub fn matches(&self, len: u32, sha256: &[u8; 32]) -> Result<(), Error> {
        if self.len == len && self.sha256 == *sha256 {
            Ok(())
        } else {
            Err(Error::HashMismatch)
        }
    }
}

/// A manifest whose signature verified: the only way to the signed hashes (the fields are private, so nothing else
/// builds one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verified {
    key_id: u8,
    link_major: u16,
    version: u32,
    p4: Image,
    c6: Image,
    stage: Image,
}

impl Verified {
    pub fn key_id(&self) -> u8 {
        self.key_id
    }
    pub fn link_major(&self) -> u16 {
        self.link_major
    }
    pub fn version(&self) -> u32 {
        self.version
    }
    /// What the P4 slot writer checks the read-back against.
    pub fn p4_expect(&self) -> Expect {
        Expect { len: self.p4.len, sha256: self.p4.sha256 }
    }
    pub fn c6(&self) -> Image {
        self.c6
    }
    pub fn stage(&self) -> Image {
        self.stage
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn image_at(b: &[u8], off: usize) -> Image {
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&b[off + 4..off + 36]);
    Image { len: u32_at(b, off), sha256 }
}

/// Verify `sig` over `manifest` against `keys` and the anti-rollback rules for `installed`.
pub fn verify(manifest: &[u8], sig: &[u8], keys: &TrustedKeys, installed: u32) -> Result<Verified, Error> {
    if manifest.len() != MANIFEST_LEN || sig.len() != SIG_LEN {
        return Err(Error::Length);
    }
    if manifest[..4] != MAGIC || manifest[4] != FORMAT {
        return Err(Error::Format);
    }
    let key_id = manifest[5];
    let key = keys.get(usize::from(key_id)).copied().flatten().ok_or(Error::UnknownKey)?;
    let pk = PublicKey::from_slice(&key).map_err(|_| Error::UnknownKey)?;
    let sig = Signature::from_slice(sig).map_err(|_| Error::BadSignature)?;
    pk.verify(manifest, &sig).map_err(|_| Error::BadSignature)?;
    // the signature holds: only now are the fields the signer's
    let (version, min_version) = (u32_at(manifest, 8), u32_at(manifest, 12));
    if version < installed {
        return Err(Error::Rollback);
    }
    if installed < min_version {
        return Err(Error::TooOld);
    }
    Ok(Verified {
        key_id,
        link_major: u16::from_le_bytes([manifest[6], manifest[7]]),
        version,
        p4: image_at(manifest, 16),
        c6: image_at(manifest, 52),
        stage: image_at(manifest, 88),
    })
}

/// `verify` over one `SIGNED_LEN` buffer (manifest, then signature).
pub fn verify_signed(signed: &[u8], keys: &TrustedKeys, installed: u32) -> Result<Verified, Error> {
    if signed.len() != SIGNED_LEN {
        return Err(Error::Length);
    }
    let (m, s) = signed.split_at(MANIFEST_LEN);
    verify(m, s, keys, installed)
}

/// A streaming check of one signed image: bytes in order, then `finish` compares length and SHA-256.
pub struct ImageCheck {
    want: Image,
    sha: Sha256,
    len: u64,
}

impl ImageCheck {
    pub fn new(want: Image) -> Self {
        Self { want, sha: Sha256::new(), len: 0 }
    }
    pub fn update(&mut self, bytes: &[u8]) {
        self.sha.update(bytes);
        self.len += bytes.len() as u64;
    }
    pub fn finish(self) -> Result<(), Error> {
        let len = u32::try_from(self.len).map_err(|_| Error::HashMismatch)?;
        let got: [u8; 32] = self.sha.finalize().into();
        self.want.matches(len, &got)
    }
}

/// The console carrier: a transport's chunks gathered into one signed manifest. Lines are short, the signed manifest
/// is not; nothing is trusted until `take_verified`.
pub struct Gather {
    buf: [u8; SIGNED_LEN],
    len: usize,
}

impl Gather {
    pub const fn new() -> Self {
        Self { buf: [0; SIGNED_LEN], len: 0 }
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Append a chunk; one that would overflow is refused and the gathering dropped.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), Error> {
        let end = self.len + chunk.len();
        match self.buf.get_mut(self.len..end) {
            Some(dst) => {
                dst.copy_from_slice(chunk);
                self.len = end;
                Ok(())
            }
            None => {
                self.len = 0;
                Err(Error::Length)
            }
        }
    }
    /// Verify what was gathered; the gathering is cleared either way (one signed manifest, one start).
    pub fn take_verified(&mut self, keys: &TrustedKeys, installed: u32) -> Result<Verified, Error> {
        let n = core::mem::replace(&mut self.len, 0);
        verify_signed(&self.buf[..n], keys, installed)
    }
}

impl Default for Gather {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
