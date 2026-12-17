//! `lichen-pack package`: the signed app package (#875, `kcore::apppkg`): manifest || signature || ELF.
//!
//! The ELF goes through `pack` first (its manifest decodes, the image header agrees), so a package is only made of an app
//! the loader would take. The package's name and version are the ELF manifest's, and its signature domain is the app
//! domain: a firmware-update key file signs a package no better than any other file (the kernel's store is the user's).
use crate::pack;
use ed25519_compact::{KeyPair, Seed};
use lichen_abi::manifest::Manifest;
use lichen_kcore::apppkg::{self, PkgManifest, TrustStore, MANIFEST_MAX};
use lichen_kcore::sigdomain::{self, Domain, PublisherKey, MSG_MAX};

pub struct Options<'a> {
    /// The publisher's 32-byte Ed25519 seed (read by the caller from a file kept outside the repository).
    pub seed: [u8; 32],
    pub title: &'a str,
    pub icon: &'a [u8],
    /// The lowest ABI the app needs; the ELF manifest's own ABI when None.
    pub min_abi: Option<u32>,
}

/// A 64-digit hex seed, whitespace around it ignored.
pub fn parse_seed(text: &str) -> Result<[u8; 32], String> {
    let t = text.trim();
    if t.len() != 64 || !t.is_ascii() {
        return Err("a seed file holds 64 hex digits".into());
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|_| "a seed file holds 64 hex digits".to_string())?;
    }
    Ok(out)
}

/// The publisher key and id of `seed`, as the trust store takes them.
pub fn publisher(seed: [u8; 32]) -> (PublisherKey, [u8; apppkg::ID_LEN]) {
    let key = PublisherKey(*KeyPair::from_seed(Seed::new(seed)).pk);
    (key, apppkg::publisher_id(&key))
}

/// The package bytes for `elf` (checked against `bin` by `pack`).
pub fn package(elf: &[u8], bin: &[u8], o: &Options) -> Result<Vec<u8>, String> {
    pack(elf, bin)?;
    let blob = crate::section(elf, crate::SECTION)?.ok_or("no manifest")?;
    let m = Manifest::decode(blob).map_err(|e| format!("the manifest does not decode: {e:?}"))?;
    let (key, id) = publisher(o.seed);
    let pm = PkgManifest {
        publisher: id,
        key,
        min_abi: o.min_abi.unwrap_or(m.abi),
        elf_len: u32::try_from(elf.len()).map_err(|_| "the ELF is over 4 GiB")?,
        elf_sha256: lichen_kcore::sha::sha256_parts(&[elf]),
        name: m.name,
        version: m.version,
        title: o.title,
        icon: o.icon,
    };
    let mut mb = [0u8; MANIFEST_MAX];
    let n = pm.encode(&mut mb).map_err(|e| format!("the package manifest: {e:?}"))?;
    let mut buf = [0u8; MSG_MAX];
    let msg = sigdomain::tagged(Domain::App, &mb[..n], &mut buf).ok_or("the package manifest is too long")?;
    let sig = KeyPair::from_seed(Seed::new(o.seed)).sk.sign(msg, None);
    let mut out = mb[..n].to_vec();
    out.extend_from_slice(&*sig);
    out.extend_from_slice(elf);
    // the kernel's own check, against a store of this one key: what we write is what it accepts
    let mut store = TrustStore::new();
    store.add(key).map_err(|e| format!("{e:?}"))?;
    apppkg::verify_signature(&out, &store, lichen_abi::ABI_VERSION).map_err(|e| format!("self-check: {}", e.name()))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_parse_strictly() {
        assert_eq!(parse_seed(&format!("{}\n", "ab".repeat(32))).unwrap(), [0xab; 32]);
        for bad in ["", "ab", &"zz".repeat(32), &"ab".repeat(33)] {
            assert!(parse_seed(bad).is_err());
        }
    }

    #[test]
    fn the_publisher_id_is_the_kernels() {
        let (key, id) = publisher([7; 32]);
        assert_eq!(id, apppkg::publisher_id(&key));
        assert_ne!(publisher([8; 32]).1, id);
    }
}
