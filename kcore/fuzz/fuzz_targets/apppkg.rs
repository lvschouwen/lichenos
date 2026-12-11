//! The app package and the trust store parsers (#875): any bytes, never a panic; a package that verifies against a store
//! never holds more ELF than the input.
#![no_main]
use libfuzzer_sys::fuzz_target;
use lichen_kcore::apppkg::{self, TrustStore};
use lichen_kcore::sigdomain::PublisherKey;

fuzz_target!(|data: &[u8]| {
    let _ = apppkg::PkgManifest::decode(data);
    let _ = TrustStore::decode(data);
    let mut store = TrustStore::new();
    if let Some(k) = data.get(..32) {
        let mut key = [0u8; 32];
        key.copy_from_slice(k);
        let _ = store.add(PublisherKey(key));
    }
    if let Ok(v) = apppkg::verify_signature(data, &store, 2) {
        assert!(v.elf().len() <= data.len());
    }
});
