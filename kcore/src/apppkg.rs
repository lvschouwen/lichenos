//! The app package (#875): `app.pkg` = manifest || signature || ELF, signed by a publisher the user trusts. Pure
//! logic; the install (#640) and the packer call it.
//!
//! # Authority
//! A package only says *who published these bytes and that they are unchanged*. What the app may do still comes from
//! the manifest inside the ELF (`abi::manifest`, format 1) cut to the SD ceiling; nothing here grants a capability.
//! The title, icon and publisher id are display data. The ELF's own manifest name must equal the package's name
//! (`Verified::check_elf_name`), so a signed package cannot carry another app's identity.
//!
//! Publisher keys are the user's (`TrustStore`, many publishers, add and remove at will) and are a different type and
//! a different signature domain from the firmware keys (`sigdomain`): a publisher key can never authorise an OS
//! update, and a firmware key's signature is never an app package.
//!
//! # Package manifest (format 2, little-endian)
//! | field | type | meaning |
//! |---|---|---|
//! | magic | 4 | `LPKG` |
//! | format | u16 | `FORMAT` (3: carries the publisher's key; the app manifest blob in the ELF is format 1) |
//! | publisher | 8 | `publisher_id` of the signing key (first 8 bytes of its SHA-256) |
//! | key | 32 | the signing key itself: the signature can be checked before the publisher is trusted (#864); the id must be its hash |
//! | min_abi | u32 | the lowest ABI version the app needs |
//! | elf_len, elf_sha256 | u32, 32 | the ELF that follows |
//! | name, version, title | str | name 1..=`NAME_MAX`, version <= `VERSION_MAX`, title <= `TITLE_MAX` |
//! | icon | bytes | at most `ICON_MAX`, opaque to this layer |
//!
//! The 64-byte signature covers `Domain::App.tag() || manifest`. The ELF follows the signature and is bound by its
//! SHA-256 inside the signed manifest.
use crate::sigdomain::{self, Domain, PublisherKey, MSG_MAX};
use lichen_abi::manifest::VERSION_MAX;
use lichen_abi::svc::proc::NAME_MAX;
use lichen_abi::wire::{Reader, WireError, WireResult, Writer};
use sha2::{Digest, Sha256};

pub const MAGIC: [u8; 4] = *b"LPKG";
pub const FORMAT: u16 = 3;
pub const TITLE_MAX: usize = 32;
pub const ICON_MAX: usize = 512;
pub const ID_LEN: usize = 8;
pub const SIG_LEN: usize = 64;
/// The longest manifest (it must fit one signed message with its tag).
pub const MANIFEST_MAX: usize = MSG_MAX - 32;
pub const MAX_PUBLISHERS: usize = 8;

/// The identifier a package names its signer by: the first bytes of the key's SHA-256.
pub fn publisher_id(key: &PublisherKey) -> [u8; ID_LEN] {
    let h = Sha256::digest(key.0);
    let mut id = [0u8; ID_LEN];
    id.copy_from_slice(&h[..ID_LEN]);
    id
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Short, trailing, or a field the format refuses.
    Format,
    /// The manifest's publisher is not in the trust store.
    UnknownPublisher,
    BadSignature,
    /// The app needs a newer ABI than this kernel runs.
    TooNew,
    /// The ELF's length or SHA-256 differs from the signed one.
    HashMismatch,
    /// The ELF's own manifest names another app than the signed name.
    NameMismatch,
    /// The ELF is not one the loader takes for an SD place (`elf::load_installed`), or has no manifest to read.
    Elf,
    /// The ELF's manifest asks for a capability this kernel does not define: the package is newer than the OS (#934).
    UnknownCap,
    /// The ELF's manifest is there and refused for another reason (a service bit, a quota, a string; #934).
    ElfManifest,
}

impl Error {
    pub const fn name(self) -> &'static str {
        match self {
            Error::Format => "pkg_format",
            Error::UnknownPublisher => "pkg_unknown_publisher",
            Error::BadSignature => "pkg_sig_bad",
            Error::TooNew => "pkg_too_new",
            Error::HashMismatch => "pkg_hash",
            Error::NameMismatch => "pkg_name",
            Error::Elf => "pkg_elf",
            Error::UnknownCap => "pkg_unknown_cap",
            Error::ElfManifest => "pkg_elf_manifest",
        }
    }
}

/// The package manifest's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PkgManifest<'a> {
    pub publisher: [u8; ID_LEN],
    /// The signing key; `publisher` must be its id (encode and decode both refuse a package where it is not).
    pub key: PublisherKey,
    pub min_abi: u32,
    pub elf_len: u32,
    pub elf_sha256: [u8; 32],
    pub name: &'a str,
    pub version: &'a str,
    pub title: &'a str,
    pub icon: &'a [u8],
}

impl<'a> PkgManifest<'a> {
    pub fn encode(&self, buf: &mut [u8]) -> WireResult<usize> {
        if self.name.is_empty() {
            return Err(WireError::BadValue);
        }
        let mut w = Writer::new(buf);
        w.raw(&MAGIC)?;
        w.u16(FORMAT)?;
        if publisher_id(&self.key) != self.publisher {
            return Err(WireError::BadValue);
        }
        w.raw(&self.publisher)?;
        w.raw(&self.key.0)?;
        w.u32(self.min_abi)?;
        w.u32(self.elf_len)?;
        w.raw(&self.elf_sha256)?;
        w.str(self.name, NAME_MAX)?;
        w.str(self.version, VERSION_MAX)?;
        w.str(self.title, TITLE_MAX)?;
        w.bytes(self.icon, ICON_MAX)?;
        if w.len() > MANIFEST_MAX {
            return Err(WireError::TooLong);
        }
        Ok(w.len())
    }

    /// Strict; returns the manifest and how many bytes it took.
    pub fn decode(b: &'a [u8]) -> WireResult<(Self, usize)> {
        let mut r = Reader::new(b);
        if r.raw(4)? != MAGIC || r.u16()? != FORMAT {
            return Err(WireError::Header);
        }
        let mut publisher = [0u8; ID_LEN];
        publisher.copy_from_slice(r.raw(ID_LEN)?);
        let mut key = [0u8; 32];
        key.copy_from_slice(r.raw(32)?);
        let key = PublisherKey(key);
        if publisher_id(&key) != publisher {
            return Err(WireError::BadValue);
        }
        let (min_abi, elf_len) = (r.u32()?, r.u32()?);
        let mut elf_sha256 = [0u8; 32];
        elf_sha256.copy_from_slice(r.raw(32)?);
        let m = PkgManifest {
            publisher,
            key,
            min_abi,
            elf_len,
            elf_sha256,
            name: r.str(NAME_MAX)?,
            version: r.str(VERSION_MAX)?,
            title: r.str(TITLE_MAX)?,
            icon: r.bytes(ICON_MAX)?,
        };
        if m.name.is_empty() {
            return Err(WireError::BadValue);
        }
        Ok((m, b.len() - r.remaining()))
    }
}

/// A package whose signature, hash and ABI need checked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verified<'a> {
    manifest: PkgManifest<'a>,
    elf: &'a [u8],
}

impl<'a> Verified<'a> {
    pub fn manifest(&self) -> &PkgManifest<'a> {
        &self.manifest
    }
    /// The ELF, as signed.
    pub fn elf(&self) -> &'a [u8] {
        self.elf
    }
}

/// The install's check (#640): the signature and hash (`verify_signature`), then the loader's own admission of the ELF
/// (`elf::load_installed`, the flat image goes into `out`, which must be as large as the group the image asks for, up to 256 KiB) under the signed name:
/// a signed package cannot carry another app's identity, and a file the loader would refuse is refused here.
pub fn verify<'a>(pkg: &'a [u8], store: &TrustStore, abi: u32, out: &mut [u8]) -> Result<Verified<'a>, Error> {
    let v = verify_signature(pkg, store, abi)?;
    crate::elf::load_installed(v.elf, v.manifest.name.as_bytes(), out).map_err(|e| match e {
        crate::elf::CardError::Name => Error::NameMismatch,
        _ => Error::Elf,
    })?;
    Ok(v)
}

/// A package whose signature is valid under the key it carries, and whose ELF matches the signed length and hash: it is
/// genuine, not yet trusted. The question "do you trust this publisher?" is only ever asked about one of these (#864).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signed<'a>(Verified<'a>);

impl<'a> Signed<'a> {
    pub fn manifest(&self) -> &PkgManifest<'a> {
        &self.0.manifest
    }
    pub fn elf(&self) -> &'a [u8] {
        self.0.elf
    }
    /// Whether `store` trusts exactly this key (an id match alone is no trust).
    pub fn trusted_by(&self, store: &TrustStore) -> bool {
        store.find(&self.0.manifest.publisher) == Some(&self.0.manifest.key)
    }
}

/// The signature, ABI and hash checks of `pkg` (manifest || signature || ELF) against the key it carries. Nothing of
/// the ELF's content, and no trust decision.
pub fn signed<'a>(pkg: &'a [u8], abi: u32) -> Result<Signed<'a>, Error> {
    let (m, n) = PkgManifest::decode(pkg).map_err(|_| Error::Format)?;
    let manifest_bytes = &pkg[..n];
    let rest = &pkg[n..];
    let (sig, elf) = rest.split_at_checked(SIG_LEN).ok_or(Error::Format)?;
    if !sigdomain::verify(Domain::App, &m.key.0, manifest_bytes, sig) {
        return Err(Error::BadSignature);
    }
    // only now are the fields the publisher's
    if m.min_abi > abi {
        return Err(Error::TooNew);
    }
    if u32::try_from(elf.len()).ok() != Some(m.elf_len) {
        return Err(Error::HashMismatch);
    }
    if Sha256::digest(elf).as_slice() != m.elf_sha256 {
        return Err(Error::HashMismatch);
    }
    Ok(Signed(Verified { manifest: m, elf }))
}

/// Verify `pkg` against the user's `store` for a kernel running `abi`: the publisher is trusted, the signature, the ABI
/// and the ELF's hash, nothing of the ELF's content (the packer's self-check; the install calls `verify`).
pub fn verify_signature<'a>(pkg: &'a [u8], store: &TrustStore, abi: u32) -> Result<Verified<'a>, Error> {
    let s = signed(pkg, abi)?;
    if !s.trusted_by(store) {
        // an unknown publisher is reported before a bad signature only when the signature is good: `signed` ran first
        return Err(Error::UnknownPublisher);
    }
    Ok(s.0)
}

/// Where the install's ELF is in the package bytes, and who signed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Install {
    pub elf_offset: usize,
    pub elf_len: usize,
    pub publisher: [u8; ID_LEN],
}

/// The install gate for `pkg` uploaded as `/apps/<id>/app.pkg` (#640): signed by a publisher in `store`, its hash and ABI
/// right, and named `id` (the id is the app's identity, never taken from the file's name alone). The ELF's own admission
/// (`elf::load_installed`) is the install's next check, the one every launch makes.
pub fn install_span(pkg: &[u8], id: &str, store: &TrustStore, abi: u32) -> Result<Install, Error> {
    let v = verify_signature(pkg, store, abi)?;
    if v.manifest().name != id {
        return Err(Error::NameMismatch);
    }
    let elf_len = v.elf().len();
    Ok(Install { elf_offset: pkg.len() - elf_len, elf_len, publisher: v.manifest().publisher })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    Full,
    Duplicate,
    /// An all-zero key (a degenerate point).
    BadKey,
    /// The stored bytes are not a trust store.
    Format,
}

/// The publishers the user trusts: up to `MAX_PUBLISHERS`, managed by the user (add, remove), kept in the system
/// place or on the card as `encode` writes it. Nothing in it is firmware authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustStore {
    keys: [Option<PublisherKey>; MAX_PUBLISHERS],
}

const STORE_MAGIC: [u8; 4] = *b"LTRS";
const STORE_FORMAT: u16 = 1;
/// The encoded size of a store with `n` keys.
pub const fn store_len(n: usize) -> usize {
    4 + 2 + 1 + 32 * n
}

impl TrustStore {
    pub const fn new() -> Self {
        Self { keys: [None; MAX_PUBLISHERS] }
    }
    pub fn count(&self) -> usize {
        self.keys.iter().flatten().count()
    }
    pub fn keys(&self) -> impl Iterator<Item = &PublisherKey> {
        self.keys.iter().flatten()
    }
    /// The key in slot `i` (a removed key leaves its slot empty: a saved store changes one slot per add or remove).
    pub fn slot(&self, i: usize) -> Option<&PublisherKey> {
        self.keys.get(i)?.as_ref()
    }
    /// Put `key` into slot `i` as it was saved: not a zero key, not a key held twice.
    pub fn set_slot(&mut self, i: usize, key: PublisherKey) -> Result<(), StoreError> {
        if key.0 == [0u8; 32] {
            return Err(StoreError::BadKey);
        }
        if self.keys().any(|k| *k == key) {
            return Err(StoreError::Duplicate);
        }
        *self.keys.get_mut(i).ok_or(StoreError::Full)? = Some(key);
        Ok(())
    }
    pub fn find(&self, id: &[u8; ID_LEN]) -> Option<&PublisherKey> {
        self.keys().find(|k| publisher_id(k) == *id)
    }
    pub fn add(&mut self, key: PublisherKey) -> Result<(), StoreError> {
        if key.0 == [0u8; 32] {
            return Err(StoreError::BadKey);
        }
        if self.keys().any(|k| *k == key) {
            return Err(StoreError::Duplicate);
        }
        let slot = self.keys.iter_mut().find(|s| s.is_none()).ok_or(StoreError::Full)?;
        *slot = Some(key);
        Ok(())
    }
    /// Remove the publisher `id`; whether one was there.
    pub fn remove(&mut self, id: &[u8; ID_LEN]) -> bool {
        match self.keys.iter_mut().find(|s| s.as_ref().is_some_and(|k| publisher_id(k) == *id)) {
            Some(s) => {
                *s = None;
                true
            }
            None => false,
        }
    }
    /// The store's bytes; `buf` must hold `store_len(count)`.
    pub fn encode(&self, buf: &mut [u8]) -> WireResult<usize> {
        let mut w = Writer::new(buf);
        w.raw(&STORE_MAGIC)?;
        w.u16(STORE_FORMAT)?;
        w.u8(self.count() as u8)?;
        for k in self.keys() {
            w.raw(&k.0)?;
        }
        Ok(w.len())
    }
    /// Strict: magic, format, a count within the limit, exactly that many distinct non-zero keys, no trailing bytes.
    pub fn decode(b: &[u8]) -> Result<Self, StoreError> {
        let mut r = Reader::new(b);
        let bad = |_| StoreError::Format;
        if r.raw(4).map_err(bad)? != STORE_MAGIC || r.u16().map_err(bad)? != STORE_FORMAT {
            return Err(StoreError::Format);
        }
        let n = usize::from(r.u8().map_err(bad)?);
        if n > MAX_PUBLISHERS {
            return Err(StoreError::Format);
        }
        let mut s = Self::new();
        for _ in 0..n {
            let mut k = [0u8; 32];
            k.copy_from_slice(r.raw(32).map_err(bad)?);
            s.add(PublisherKey(k)).map_err(|_| StoreError::Format)?;
        }
        r.finish().map_err(bad)?;
        Ok(s)
    }
}

impl Default for TrustStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
