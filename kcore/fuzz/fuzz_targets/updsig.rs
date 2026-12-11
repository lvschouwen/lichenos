//! The update manifest and the version record scan (#866, #886): any bytes, never a panic; nothing verifies against empty
//! key slots, and the version scan finds the same in any chunking.
#![no_main]
use libfuzzer_sys::fuzz_target;
use lichen_kcore::updsig::{self, Gather, VersionScan};

fuzz_target!(|data: &[u8]| {
    let empty: updsig::TrustedKeys = [None, None];
    assert!(updsig::verify_signed(data, &empty, 0).is_err());
    let mut g = Gather::new();
    for c in data.chunks(40) {
        let _ = g.push(c);
    }
    let _ = g.take_verified(&empty, 0);
    let whole = updsig::find_version(data);
    let mut s = VersionScan::new();
    for c in data.chunks(7) {
        s.feed(c);
    }
    assert_eq!(s.finish(), whole);
});
