//! The app manifest, declared in the app's source and encoded at compile time.
//!
//! ```ignore
//! lichen_sdk::manifest!(lichen_sdk::manifest::Spec {
//!     name: "hello", version: "0.1.0", caps: 0,
//!     services: lichen_sdk::manifest::services(&[svc::id::SYSTEM]),
//!     heap_max: 64 * 1024, shm_max: 0, handles: 8, cpu_permille: 100,
//! });
//! ```
//!
//! The blob has the layout of `lichen_abi::manifest` and goes into the ELF section `.lichen.manifest`, which the linker
//! script keeps out of the loaded image; `lichen-pack` reads it from the ELF and checks it against the image. Where the
//! blob travels with the image is #634's decision. A host test pins this encoder to `abi::manifest::Manifest::encode`
//! and `decode`, so the two cannot drift apart.
use crate::abi::manifest::{cap, FORMAT, HANDLES_MAX, HEAP_GRANT_MAX, MAGIC, VERSION_MAX};
use crate::abi::svc::{id, proc::NAME_MAX};

/// What the app declares. Quotas are requests: an app from SD gets them cut to the ceiling (`abi::manifest`).
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub name: &'static str,
    pub version: &'static str,
    /// `abi::manifest::cap::*` the app asks for.
    pub caps: u32,
    /// Bit n: may SVC_CONNECT service n; use `services`.
    pub services: u32,
    /// The heap grant, at most `HEAP_GRANT_MAX`; above 1 MiB it is a heap block of its own (#750).
    pub heap_max: u32,
    pub shm_max: u32,
    pub handles: u16,
    pub cpu_permille: u16,
}

/// The services bitmap of `ids` (`svc::id::*`).
pub const fn services(ids: &[u16]) -> u32 {
    let mut m = 0;
    let mut i = 0;
    while i < ids.len() {
        // the services an app may ask for: SYSTEM..INPUT (1-5), the random, network, audio, sensor and secret services; the kernel-only ids (echo, display, blk, entropy) are not
        assert!(
            (ids[i] <= id::INPUT
                || ids[i] == id::RNG
                || ids[i] == id::NET
                || ids[i] == id::AUDIO
                || ids[i] == id::SENSOR
                || ids[i] == id::SECRET
                || ids[i] == id::LORA)
                && ids[i] != 0,
            "not a service id"
        );
        m |= 1 << ids[i];
        i += 1;
    }
    m
}

const SERVICES_ALL: u32 = services(&[
    id::SYSTEM,
    id::PROC,
    id::FS,
    id::GFX,
    id::INPUT,
    id::RNG,
    id::NET,
    id::AUDIO,
    id::SENSOR,
    id::LORA,
    id::SECRET,
]);

const fn put(buf: &mut [u8], at: usize, bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len() {
        buf[at + i] = bytes[i];
        i += 1;
    }
    at + bytes.len()
}

impl Spec {
    /// The blob's length.
    pub const fn len(&self) -> usize {
        30 + 2 + self.name.len() + 2 + self.version.len()
    }
    pub const fn is_empty(&self) -> bool {
        false
    }
    /// The blob; a compile error (const panic) for a spec the kernel would refuse, so a bad manifest never builds.
    pub const fn encode<const N: usize>(&self) -> [u8; N] {
        assert!(N == self.len(), "the blob array has the wrong length: use [u8; SPEC.len()]");
        assert!(!self.name.is_empty() && self.name.len() <= NAME_MAX, "name: 1..=32 bytes");
        assert!(self.version.len() <= VERSION_MAX, "version: at most 24 bytes");
        assert!(self.handles >= 1 && self.handles <= HANDLES_MAX, "handles: 1..=32");
        assert!(self.cpu_permille >= 1 && self.cpu_permille <= 1000, "cpu_permille: 1..=1000");
        assert!(self.heap_max <= HEAP_GRANT_MAX, "heap_max: at most HEAP_GRANT_MAX (8 MiB)");
        assert!(self.caps & !cap::ALL == 0, "an undefined capability bit");
        assert!(self.services & !SERVICES_ALL == 0, "an undefined service bit");
        let mut b = [0u8; N];
        let mut at = put(&mut b, 0, &MAGIC.to_le_bytes());
        at = put(&mut b, at, &FORMAT.to_le_bytes());
        at = put(&mut b, at, &crate::abi::ABI_VERSION.to_le_bytes());
        at = put(&mut b, at, &self.caps.to_le_bytes());
        at = put(&mut b, at, &self.services.to_le_bytes());
        at = put(&mut b, at, &self.heap_max.to_le_bytes());
        at = put(&mut b, at, &self.shm_max.to_le_bytes());
        at = put(&mut b, at, &self.handles.to_le_bytes());
        at = put(&mut b, at, &self.cpu_permille.to_le_bytes());
        at = put(&mut b, at, &(self.name.len() as u16).to_le_bytes());
        at = put(&mut b, at, self.name.as_bytes());
        at = put(&mut b, at, &(self.version.len() as u16).to_le_bytes());
        put(&mut b, at, self.version.as_bytes());
        b
    }
}

/// Puts the manifest into the image's `.lichen.manifest` section: `manifest!(SPEC)` with `SPEC` a const `Spec`.
#[macro_export]
macro_rules! manifest {
    ($spec:expr) => {
        #[used]
        #[cfg_attr(target_os = "none", unsafe(link_section = ".lichen.manifest"))]
        static LICHEN_MANIFEST: [u8; $crate::manifest::Spec::len(&$spec)] = $spec.encode();
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::manifest::Manifest;

    const SPEC: Spec = Spec {
        name: "hello",
        version: "0.1.0",
        caps: cap::SPAWN,
        services: services(&[id::SYSTEM, id::FS]),
        heap_max: 65536,
        shm_max: 0,
        handles: 8,
        cpu_permille: 100,
    };
    const BLOB: [u8; SPEC.len()] = SPEC.encode();

    #[test]
    fn the_const_blob_is_the_abis_blob() {
        let m = Manifest::decode(&BLOB).expect("the kernel's decoder accepts it");
        assert_eq!(
            (m.name, m.version, m.caps, m.heap_max, m.handles, m.cpu_permille),
            ("hello", "0.1.0", cap::SPAWN, 65536, 8, 100)
        );
        assert!(m.may_connect(id::SYSTEM) && m.may_connect(id::FS) && !m.may_connect(id::GFX));
        assert_eq!(m.abi, crate::abi::ABI_VERSION);
        // and the abi's encoder writes the same bytes
        let mut out = [0u8; crate::abi::manifest::MAX_LEN];
        let n = m.encode(&mut out).unwrap();
        assert_eq!(&out[..n], &BLOB[..]);
    }

    #[test]
    fn every_service_and_cap_round_trips() {
        let all = Spec {
            name: "n",
            version: "",
            caps: cap::ALL,
            services: SERVICES_ALL,
            heap_max: HEAP_GRANT_MAX,
            shm_max: u32::MAX,
            handles: HANDLES_MAX,
            cpu_permille: 1000,
        };
        let blob: [u8; 30 + 2 + 1 + 2] = all.encode();
        let m = Manifest::decode(&blob).unwrap();
        assert_eq!((m.caps, m.services), (cap::ALL, SERVICES_ALL));
    }
}
