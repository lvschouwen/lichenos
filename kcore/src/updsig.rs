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
//! The signature (64 bytes) covers `sigdomain::Domain::Firmware.tag() || manifest`, the manifest bytes exactly as received, key id included, so a verifier never
//! re-serialises. The key id picks one of two trusted keys (rotation: the old and the new key are both accepted until a
//! kernel refuses one, `trusted`). An empty slot is `None`, never an all-zero key.
//!
//! # Versions
//! `version >= installed` (no rollback) and `installed >= min_version` (a release may demand an intermediate step).
use crate::p4up::Expect;
use crate::sigdomain::{self, Domain, FirmwareKey};
use sha2::{Digest, Sha256};

pub const MANIFEST_LEN: usize = 124;
pub const SIG_LEN: usize = 64;
/// Manifest plus signature: what a transport delivers.
pub const SIGNED_LEN: usize = MANIFEST_LEN + SIG_LEN;
pub const KEY_SLOTS: usize = 2;
const MAGIC: [u8; 4] = *b"LSUM";
const FORMAT: u8 = 1;

/// The trusted public keys; `None` is an empty slot.
pub type TrustedKeys = [Option<FirmwareKey>; KEY_SLOTS];

/// The keys this kernel trusts (#886). They come from the boot stage's record (`stage`, both None when it has none or it
/// is damaged: boot-core `fwkeys::parse`); the kernel itself can only take trust away. A stage key that is no usable public
/// key (zeros, small order, no curve point) makes the whole record a damaged one. A key in `refused` leaves its slot empty:
/// how an update signed with the other key retires a leaked one. `dev`, compiled only into sys-dev images, has slot 1.
pub fn trusted(
    stage: [Option<&[u8; 32]>; KEY_SLOTS],
    refused: &[FirmwareKey],
    dev: Option<FirmwareKey>,
) -> TrustedKeys {
    let mut keys = [None, dev];
    if stage.iter().flatten().any(|k| ed25519_compact::PublicKey::new(**k).validate().is_err()) {
        return keys;
    }
    for (slot, key) in keys.iter_mut().zip(stage) {
        if let (None, Some(k)) = (&slot, key)
            && !refused.iter().any(|r| r.0 == *k)
        {
            *slot = Some(FirmwareKey(*k));
        }
    }
    keys
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not `MANIFEST_LEN` bytes (too short, or trailing bytes), or the signature is not `SIG_LEN`.
    Length,
    /// Wrong magic or format.
    Format,
    /// The key id names no trusted key (out of range, or an empty slot: no key in the boot stage, or a refused one).
    UnknownKey,
    /// The signature does not verify under the named key.
    BadSignature,
    /// The version is older than the installed one.
    Rollback,
    /// The installed version is older than the update's `min_version`.
    TooOld,
    /// An image's length or SHA-256 differs from the signed one.
    HashMismatch,
    /// The version the manifest signs is not the one compiled into the P4 image.
    VersionMismatch,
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
            Error::VersionMismatch => "sig_version",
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
    /// Whether the version compiled into the P4 image (`find_version` of it) is the signed one (#886).
    pub fn check_image_version(&self, compiled: u32) -> Result<(), Error> {
        if compiled == self.version {
            Ok(())
        } else {
            Err(Error::VersionMismatch)
        }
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
    if !sigdomain::verify(Domain::Firmware, &key.0, manifest, sig) {
        return Err(Error::BadSignature);
    }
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

/// `ImageCheck` for a stream whose blocks arrive with their offsets (a ROM write's source): only the next block in order
/// is hashed. A block at any other offset (a retried write, a gap) poisons the check, so `finish` fails: skipping a
/// repeat would let different bytes through under the first one's hash (review L1, #886).
pub struct StreamCheck {
    inner: ImageCheck,
    pos: u32,
    poisoned: bool,
}

impl StreamCheck {
    pub fn new(want: Image) -> Self {
        Self { inner: ImageCheck::new(want), pos: 0, poisoned: false }
    }
    pub fn feed(&mut self, offset: u32, bytes: &[u8]) {
        match self.pos.checked_add(bytes.len() as u32) {
            Some(end) if offset == self.pos && !self.poisoned => {
                self.inner.update(bytes);
                self.pos = end;
            }
            _ => self.poisoned = true,
        }
    }
    pub fn finish(self) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::HashMismatch);
        }
        self.inner.finish()
    }
}

// ---- the version the image carries (#886) ----

/// The version this kernel is built as: what `INSTALLED_VERSION` is, and what a signed manifest for this image must say.
/// Raised by hand with each release the signer can name; `tools/sign_update.py` reads it back out of the image, so the
/// signed version cannot differ from the compiled one (a lower compiled version would accept any older manifest, and a
/// higher signed one would hide that).
pub const IMAGE_VERSION: u32 = 1;
const VERSION_TAG: [u8; 16] = *b"lichen-fw-ver-v1";
/// The record the kernel image carries: tag, the version, its bitwise complement (a stray copy of the tag followed by
/// other bytes is no record).
pub const VERSION_RECORD_LEN: usize = 24;

pub const fn version_record(v: u32) -> [u8; VERSION_RECORD_LEN] {
    let (a, b) = (v.to_le_bytes(), (!v).to_le_bytes());
    let mut r = [0u8; VERSION_RECORD_LEN];
    let mut i = 0;
    while i < 16 {
        r[i] = VERSION_TAG[i];
        i += 1;
    }
    let mut j = 0;
    while j < 4 {
        r[16 + j] = a[j];
        r[20 + j] = b[j];
        j += 1;
    }
    r
}

fn record_at(b: &[u8]) -> Option<u32> {
    let r = b.get(..VERSION_RECORD_LEN)?;
    if r[..16] != VERSION_TAG {
        return None;
    }
    let v = u32::from_le_bytes([r[16], r[17], r[18], r[19]]);
    (r[20..24] == (!v).to_le_bytes()).then_some(v)
}

/// The version of the one valid record in `image`: none, or two (of any value), is an error.
pub fn find_version(image: &[u8]) -> Result<u32, VersionError> {
    let mut s = VersionScan::new();
    s.feed(image);
    s.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionError {
    None,
    Ambiguous,
}

impl VersionError {
    pub const fn name(self) -> &'static str {
        match self {
            VersionError::None => "no_version",
            VersionError::Ambiguous => "version_ambiguous",
        }
    }
}

/// `find_version` over chunks of an image read from flash (a record may straddle two chunks).
pub struct VersionScan {
    tail: [u8; VERSION_RECORD_LEN - 1],
    have: usize,
    found: Option<u32>,
    count: u32,
}

impl VersionScan {
    pub const fn new() -> Self {
        Self { tail: [0; VERSION_RECORD_LEN - 1], have: 0, found: None, count: 0 }
    }
    fn hit(&mut self, v: u32) {
        self.count += 1;
        self.found = Some(v);
    }
    pub fn feed(&mut self, chunk: &[u8]) {
        // records starting in the carried tail and ending in this chunk
        let mut head = [0u8; 2 * VERSION_RECORD_LEN];
        let take = chunk.len().min(VERSION_RECORD_LEN - 1);
        head[..self.have].copy_from_slice(&self.tail[..self.have]);
        head[self.have..self.have + take].copy_from_slice(&chunk[..take]);
        for i in 0..self.have {
            if let Some(v) = record_at(&head[i..self.have + take]) {
                self.hit(v);
            }
        }
        // records wholly inside the chunk
        for i in 0..chunk.len() {
            if chunk[i] == VERSION_TAG[0]
                && let Some(v) = record_at(&chunk[i..])
            {
                self.hit(v);
            }
        }
        // the new tail: the last 23 bytes seen
        let keep = (VERSION_RECORD_LEN - 1).min(self.have + chunk.len());
        let mut nt = [0u8; VERSION_RECORD_LEN - 1];
        let from_old = keep.saturating_sub(chunk.len());
        nt[..from_old].copy_from_slice(&self.tail[self.have - from_old..self.have]);
        nt[from_old..keep].copy_from_slice(&chunk[chunk.len() - (keep - from_old)..]);
        (self.tail, self.have) = (nt, keep);
    }
    pub fn finish(&self) -> Result<u32, VersionError> {
        match (self.count, self.found) {
            (1, Some(v)) => Ok(v),
            (0, _) => Err(VersionError::None),
            _ => Err(VersionError::Ambiguous),
        }
    }
}

impl Default for VersionScan {
    fn default() -> Self {
        Self::new()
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
