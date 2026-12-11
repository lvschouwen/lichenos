extern crate std;
use super::*;
use sha2::{Digest, Sha256};
use std::vec;
use std::vec::Vec;

fn blob(body: &[u8], entries: &[u32]) -> Vec<u8> {
    let mut v = vec![0u8; HEADER_LEN + body.len()];
    let n = build(body, entries, &mut v).unwrap();
    v.truncate(n);
    v
}

fn body(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + 3) as u8).collect()
}

#[test]
fn a_built_blob_parses_and_installs_and_its_entries_resolve() {
    let b = body(1000);
    let bytes = blob(&b, &[0, 64, 998]);
    let blob = parse(&bytes).unwrap();
    assert_eq!(blob.entries(), [0, 64, 998]);
    let mut region = vec![0u8; 4096];
    let mut t = Table::new();
    assert_eq!(t.addr(0), None, "nothing callable before install");
    t.install(&blob, &mut region, 0x4824_0000).unwrap();
    assert_eq!(&region[..1000], &b[..]);
    assert_eq!((t.addr(0), t.addr(1), t.addr(2)), (Some(0x4824_0000), Some(0x4824_0040), Some(0x4824_03E6)));
    assert_eq!(t.addr(3), None, "an id past the table");
    assert!(t.installed());
}

#[test]
fn an_id_the_image_does_not_have_is_never_callable_and_the_ids_after_it_are() {
    let bytes = blob(&body(100), &[0, ABSENT, 40]);
    let parsed = parse(&bytes).unwrap();
    let mut region = vec![0u8; 100];
    let mut t = Table::new();
    t.install(&parsed, &mut region, 0x4824_0000).unwrap();
    assert_eq!((t.addr(0), t.addr(1), t.addr(2)), (Some(0x4824_0000), None, Some(0x4824_0028)));
    // an offset outside the body that is not ABSENT is still refused
    assert_eq!(parse(&blob(&body(100), &[ABSENT - 1])).unwrap_err(), Error::Offset);
}

#[test]
fn a_call_before_install_or_after_a_failed_install_fails_safely() {
    let t = Table::new();
    assert!((0..MAX_ENTRIES + 2).all(|i| t.addr(i).is_none()));
    let bytes = blob(&body(100), &[0]);
    let b = parse(&bytes).unwrap();
    let mut short = vec![0u8; 50];
    let mut t = Table::new();
    assert_eq!(t.install(&b, &mut short, 0x4824_0000), Err(Error::Region));
    assert_eq!(t.addr(0), None, "a failed install leaves the table empty");
    let mut ok = vec![0u8; 100];
    t.install(&b, &mut ok, 0x4824_0000).unwrap();
    assert_eq!(t.install(&b, &mut ok, 0x4824_0000), Err(Error::Installed), "one install per boot");
    t.fail_closed();
    assert_eq!(t.addr(0), None, "closed again");
}

#[test]
fn every_bad_shape_is_refused_whole() {
    let good = blob(&body(500), &[0, 10]);
    assert!(parse(&good).is_ok());
    let flip = |o: usize, f: &dyn Fn(u8) -> u8| {
        let mut v = good.clone();
        v[o] = f(v[o]);
        v
    };
    assert_eq!(parse(&good[..100]).unwrap_err(), Error::Header);
    assert_eq!(parse(&flip(0, &|b| b ^ 1)).unwrap_err(), Error::Header, "magic");
    assert_eq!(parse(&flip(OFF_VERSION, &|b| b + 1)).unwrap_err(), Error::Header, "version");
    assert_eq!(parse(&flip(OFF_ENTRIES, &|_| 0)).unwrap_err(), Error::Entries);
    assert_eq!(parse(&flip(OFF_ENTRIES, &|_| (MAX_ENTRIES + 1) as u8)).unwrap_err(), Error::Entries);
    assert_eq!(parse(&flip(12, &|_| 1)).unwrap_err(), Error::Header, "reserved bytes");
    assert_eq!(parse(&flip(HEADER_LEN - 1, &|_| 1)).unwrap_err(), Error::Header, "reserved tail");
    assert_eq!(parse(&good[..good.len() - 1]).unwrap_err(), Error::Length, "truncated body");
    let mut longer = good.clone();
    longer.push(0);
    assert_eq!(parse(&longer).unwrap_err(), Error::Length, "trailing bytes");
    assert_eq!(parse(&flip(HEADER_LEN + 3, &|b| b ^ 0x80)).unwrap_err(), Error::Hash, "a body bit");
    assert_eq!(parse(&flip(OFF_SHA, &|b| b ^ 1)).unwrap_err(), Error::Hash, "a hash bit");
    // an entry outside the body, odd, or at the very end
    assert_eq!(parse(&blob(&body(100), &[100])).unwrap_err(), Error::Offset);
    assert_eq!(parse(&blob(&body(100), &[1])).unwrap_err(), Error::Offset);
    assert!(parse(&blob(&body(100), &[98])).is_ok());
}

#[test]
fn the_body_must_fit_the_region_and_not_be_empty() {
    let max = vec![0x13u8; BODY_MAX];
    assert!(parse(&blob(&max, &[0])).is_ok());
    let over = vec![0x13u8; BODY_MAX + 2];
    assert_eq!(parse(&blob(&over, &[0])).unwrap_err(), Error::Length);
    assert_eq!(parse(&blob(&[], &[0])).unwrap_err(), Error::Length);
    assert_eq!(build(&[1, 2], &[], &mut [0u8; 400]), None, "no entries");
    assert_eq!(build(&[1, 2], &[0; MAX_ENTRIES + 1], &mut [0u8; 400]), None);
    assert_eq!(build(&[1, 2], &[0], &mut [0u8; 10]), None, "no room");
}

#[test]
fn a_random_corruption_never_parses() {
    let good = blob(&body(300), &[0, 20, 200]);
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..3000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let (at, bit) = ((x % good.len() as u64) as usize, (x >> 32) as u8 % 8);
        let mut v = good.clone();
        v[at] ^= 1 << bit;
        // any single-bit change is caught: the hash covers the header and the body
        assert!(parse(&v).is_err(), "bit {bit} of byte {at} parsed");
    }
}

#[test]
fn the_region_constants_match_the_memory_map() {
    assert_eq!(BODY_MAX, 256 * 1024);
    const { assert!(HEADER_LEN.is_multiple_of(4) && HEADER_LEN <= 4096) };
}

#[test]
fn the_descriptor_is_all_zero_for_no_cold_code_and_binds_the_slot_blob_otherwise() {
    assert_eq!(Desc::decode(&[0u8; DESC_LEN]), Ok(Desc::None));
    let bytes = blob(&body(400), &[0, 8]);
    let sha: [u8; 32] = Sha256::digest(&bytes).into();
    let d = Desc::encode(bytes.len() as u32, &sha);
    let desc = Desc::decode(&d).unwrap();
    assert_eq!(desc, Desc::Blob { len: bytes.len() as u32, sha256: sha });
    assert_eq!(check_against(&desc, &bytes), Ok(()));
    let mut bad = bytes.clone();
    bad[300] ^= 1;
    assert_eq!(check_against(&desc, &bad), Err(Error::Hash));
    assert_eq!(check_against(&desc, &bytes[..bytes.len() - 1]), Err(Error::Length));
    assert_eq!(check_against(&Desc::None, &bytes), Err(Error::Header), "no descriptor, nothing to check against");
    // a half-written or stale descriptor is refused, not read as none
    for (at, v) in [(0usize, 1u8), (4, 0), (8, 1), (12, 1), (7, 0xFF)] {
        let mut x = d;
        x[at] ^= v.max(1);
        if at == 4 {
            x[4..8].copy_from_slice(&[0, 0, 0, 0]);
        }
        assert!(Desc::decode(&x).is_err(), "byte {at}");
    }
}

#[test]
fn the_blob_lives_in_the_slot_above_the_bundle_and_inside_it() {
    // kernel image room, then the blob, then the bundle: none overlaps, all inside a slot
    const { assert!(SLOT_OFFSET >= 0x4_0000) };
    const { assert!(SLOT_OFFSET as usize + HEADER_LEN + BODY_MAX <= crate::sysimg::BUNDLE_OFFSET as usize) };
}

/// The packing tool's output (`tools/kcold_pack.py`, test_kcold_pack.py pins the same bytes) is what the kernel parses.
#[test]
fn the_packing_tools_golden_blob_parses_and_its_descriptor_binds_it() {
    let golden = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tools/testdata/kcold_golden.bin"));
    let desc = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tools/testdata/kcold_golden.desc"));
    let b = parse(golden).unwrap();
    assert_eq!(b.entries(), [0, 64, 998]);
    assert_eq!(b.body, &body(1000)[..]);
    let d = Desc::decode(desc).unwrap();
    assert_eq!(check_against(&d, golden), Ok(()));
    // and Rust builds the same bytes
    assert_eq!(blob(&body(1000), &[0, 64, 998]), golden.to_vec());
    assert_eq!(Desc::encode(golden.len() as u32, &Sha256::digest(golden).into()), *desc);
}

fn desc_of(bytes: &[u8]) -> Desc {
    Desc::decode(&Desc::encode(bytes.len() as u32, &Sha256::digest(bytes).into())).unwrap()
}

#[test]
fn the_in_place_install_checks_the_header_then_the_placed_body_and_makes_the_entries_callable() {
    let b = body(1000);
    let bytes = blob(&b, &[0, 64, 998]);
    let desc = desc_of(&bytes);
    let (head, bd) = bytes.split_at(HEADER_LEN);
    let plan = plan(&desc, head).unwrap();
    assert_eq!(plan.body_len(), 1000);
    assert_eq!(verify_placed(&desc, head, &plan, bd), Ok(()));
    let mut t = Table::new();
    assert_eq!(t.addr(0), None, "nothing callable before the install is adopted");
    t.adopt(&plan, 0x4824_0000).unwrap();
    assert_eq!((t.addr(1), t.addr(2), t.addr(3)), (Some(0x4824_0040), Some(0x4824_03E6), None));
    assert_eq!(t.adopt(&plan, 0x4824_0000), Err(Error::Installed), "one install per boot");
}

#[test]
fn the_in_place_install_refuses_a_wrong_descriptor_header_or_placed_body() {
    let bytes = blob(&body(1000), &[0, 64]);
    let desc = desc_of(&bytes);
    let (head, bd) = bytes.split_at(HEADER_LEN);
    // no descriptor: nothing to believe
    assert_eq!(plan(&Desc::None, head).unwrap_err(), Error::Header);
    // a descriptor for another length
    let other = desc_of(&bytes[..bytes.len() - 2]);
    assert_eq!(plan(&other, head).unwrap_err(), Error::Length);
    // a header that is not the blob's: caught by the shape or by the hashes
    let plan = plan(&desc, head).unwrap();
    let mut h2 = head.to_vec();
    h2[OFF_TABLE] ^= 2;
    assert_eq!(verify_placed(&desc, &h2, &plan, bd), Err(Error::Hash));
    // a body that did not land intact (one bit, the first, the last)
    for at in [0usize, 500, 999] {
        let mut b2 = bd.to_vec();
        b2[at] ^= 1;
        assert_eq!(verify_placed(&desc, head, &plan, &b2), Err(Error::Hash), "bit at {at}");
    }
    assert_eq!(verify_placed(&desc, head, &plan, &bd[..999]), Err(Error::Length));
    // a blob whose own hash is wrong but whose descriptor was made over it: the blob's hash still refuses
    let mut forged = bytes.clone();
    forged[OFF_SHA] ^= 1;
    let fd = desc_of(&forged);
    let fp = super::plan(&fd, &forged[..HEADER_LEN]).unwrap();
    assert_eq!(verify_placed(&fd, &forged[..HEADER_LEN], &fp, &forged[HEADER_LEN..]), Err(Error::Hash));
}

#[test]
fn the_boot_installs_nothing_while_psram_is_down_or_there_is_no_slot_or_no_descriptor() {
    let bytes = blob(&body(400), &[0]);
    let d = desc_of(&bytes);
    assert_eq!(start(true, Ok(d), true), Start::Go(d));
    assert_eq!(start(false, Ok(d), true), Start::Refused("PSRAM not up"), "no copy into an unmapped region");
    assert_eq!(start(true, Ok(d), false), Start::NoSlot);
    assert_eq!(start(false, Ok(d), false), Start::NoSlot);
    assert_eq!(start(true, Ok(Desc::None), true), Start::NoDescriptor);
    assert_eq!(start(true, Err(Error::Header), true), Start::Refused("descriptor malformed"));
}
