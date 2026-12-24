extern crate std;
use super::*;
use lichen_abi::manifest::Manifest;
use sha2::{Digest, Sha256};
use std::vec::Vec;

fn entry(name: &str, off: u32, img: &[u8], role: u8, svc: u16, window: u8, place: u8) -> [u8; ENTRY_LEN] {
    let mut e = [0u8; ENTRY_LEN];
    e[..name.len()].copy_from_slice(name.as_bytes());
    e[16..20].copy_from_slice(&off.to_le_bytes());
    e[20..24].copy_from_slice(&(img.len() as u32).to_le_bytes());
    e[24..56].copy_from_slice(&Sha256::digest(img));
    e[56] = role;
    e[57] = place;
    e[58..60].copy_from_slice(&svc.to_le_bytes());
    e[60..64].copy_from_slice(&0x30u32.to_le_bytes());
    e[64..68].copy_from_slice(&0x8u32.to_le_bytes());
    e[68..72].copy_from_slice(&0x4000u32.to_le_bytes());
    e[72..76].copy_from_slice(&0x1000u32.to_le_bytes());
    e[76..78].copy_from_slice(&8u16.to_le_bytes());
    e[78..80].copy_from_slice(&100u16.to_le_bytes());
    e[80] = 1;
    e[81] = window;
    e
}

fn table(entries: &[[u8; ENTRY_LEN]]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(&MAGIC);
    t.extend_from_slice(&VERSION.to_le_bytes());
    t.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    t.extend_from_slice(&(ENTRY_LEN as u16).to_le_bytes());
    t.extend_from_slice(&[0, 0]);
    entries.iter().for_each(|e| t.extend_from_slice(e));
    t
}

const IMG: &[u8] = b"image bytes";

/// Service `i`'s system place (#814: the system window is services only).
fn svc_place(i: usize) -> u8 {
    i as u8
}

fn one() -> Vec<u8> {
    table(&[entry("echo", 4, IMG, 1, 6, 1, 0)])
}

#[test]
fn a_table_parses_into_its_entries() {
    let b = one();
    let t = SysTable::parse(&b).unwrap();
    let e = t.get(0).unwrap();
    assert_eq!((e.name, e.offset, e.length), ("echo", 4, IMG.len() as u32));
    assert_eq!((e.role, e.window, e.place, e.restart), (Role::Service(6), Window::System, 0, Restart::Backoff));
    assert_eq!((e.caps, e.services, e.limits.heap_max, e.limits.handles), (0x30, 8, 0x4000, 8));
    assert!(t.get(1).is_none());
    assert_eq!(SysTable::parse(&table(&[])).unwrap().len(), 0);
    assert!(SysTable::EMPTY.is_empty());
}

#[test]
fn a_malformed_table_is_refused() {
    let good = one();
    let bad = |at: usize, v: u8| {
        let mut b = good.clone();
        b[at] = v;
        SysTable::parse(&b).map(|_| ())
    };
    assert_eq!(bad(0, b'X'), Err(TableError::Magic));
    assert_eq!(bad(4, 2), Err(TableError::Version));
    assert_eq!(bad(8, 80), Err(TableError::Shape));
    assert_eq!(bad(10, 1), Err(TableError::Reserved));
    assert_eq!(bad(HEADER_LEN + 56, 2), Err(TableError::Field));
    assert_eq!(bad(HEADER_LEN + 80, 2), Err(TableError::Field));
    assert_eq!(bad(HEADER_LEN + 81, 2), Err(TableError::Field));
    assert_eq!(bad(HEADER_LEN + 83, 1), Err(TableError::Reserved));
    assert_eq!(bad(HEADER_LEN, 0), Err(TableError::Name));
    assert_eq!(bad(HEADER_LEN + 20, 0), Err(TableError::Name), "length 0");
    let mut long = good.clone();
    long.push(0);
    assert_eq!(SysTable::parse(&long).map(|_| ()), Err(TableError::Size));
    assert_eq!(SysTable::parse(&good[..good.len() - 1]).map(|_| ()), Err(TableError::Size));
    assert_eq!(SysTable::parse(&good[..4]).map(|_| ()), Err(TableError::Size));
}

#[test]
fn role_and_service_id_must_agree() {
    assert_eq!(SysTable::parse(&table(&[entry("a", 0, IMG, 1, 0, 1, 0)])).map(|_| ()), Err(TableError::Field));
    assert_eq!(SysTable::parse(&table(&[entry("a", 0, IMG, 0, 3, 0, 0)])).map(|_| ()), Err(TableError::Field));
    assert!(SysTable::parse(&table(&[entry("a", 0, IMG, 0, 0, 0, 0)])).is_ok());
    // a service id from CORE_KEY up is the supervisor's key space for core apps (#787)
    let key = crate::svcsup::CORE_KEY;
    assert_eq!(SysTable::parse(&table(&[entry("a", 0, IMG, 1, key, 1, 0)])).map(|_| ()), Err(TableError::Field));
    assert!(SysTable::parse(&table(&[entry("a", 0, IMG, 1, key - 1, 1, 0)])).is_ok());
}

#[test]
fn duplicates_are_refused() {
    let same_name = table(&[entry("a", 0, IMG, 1, 3, 1, 0), entry("a", 0, IMG, 1, 4, 1, 1)]);
    let same_place = table(&[entry("a", 0, IMG, 1, 3, 1, 0), entry("b", 0, IMG, 1, 4, 1, 0)]);
    let same_svc = table(&[entry("a", 0, IMG, 1, 3, 1, 0), entry("b", 0, IMG, 1, 3, 1, 1)]);
    for t in [same_name, same_place, same_svc] {
        assert_eq!(SysTable::parse(&t).map(|_| ()), Err(TableError::Duplicate));
    }
    // (#814: a core app and a service now never meet in one place: that is `Place`, below)
    let two = table(&[entry("a", 0, IMG, 0, 0, 0, 0), entry("a", 0, IMG, 0, 0, 0, 1)]);
    assert_eq!(SysTable::parse(&two).map(|_| ()), Err(TableError::Duplicate));
}

#[test]
fn verify_needs_the_exact_bytes_inside_the_bundle() {
    let b = one();
    let t = SysTable::parse(&b).unwrap();
    let e = t.get(0).unwrap();
    let mut bundle = std::vec![0u8; 4];
    bundle.extend_from_slice(IMG);
    assert_eq!(e.verify(&bundle), Ok(IMG));
    let mut flipped = bundle.clone();
    flipped[6] ^= 1;
    assert_eq!(e.verify(&flipped), Err(VerifyError::Hash));
    assert_eq!(e.verify(&bundle[..bundle.len() - 1]), Err(VerifyError::Range), "short or erased bundle");
    assert_eq!(e.verify(&[]), Err(VerifyError::Range));
    assert_eq!(e.verify(&std::vec![0xFF; 64]), Err(VerifyError::Hash), "erased flash never matches");
}

#[test]
fn an_offset_that_wraps_is_refused_at_parse() {
    let mut e = entry("a", 0, IMG, 0, 0, 0, 0);
    e[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(SysTable::parse(&table(&[e])).map(|_| ()), Err(TableError::Range));
}

fn manifest<'a>(name: &'a str, caps: u32) -> Manifest<'a> {
    Manifest {
        abi: 1,
        caps,
        services: 8,
        heap_max: 0x4000,
        shm_max: 0x1000,
        handles: 8,
        cpu_permille: 100,
        name,
        version: "1",
    }
}

#[test]
fn a_manifest_that_differs_from_its_entry_is_refused() {
    let b = one();
    let e = SysTable::parse(&b).unwrap().get(0).unwrap();
    assert_eq!(e.check_manifest(&manifest("echo", 0x30)), Ok(()));
    assert_eq!(e.check_manifest(&manifest("echo", 0x31)), Err(VerifyError::Manifest), "an extra cap");
    assert_eq!(e.check_manifest(&manifest("fs", 0x30)), Err(VerifyError::Manifest), "another name");
    let mut m = manifest("echo", 0x30);
    m.heap_max += 1;
    assert_eq!(e.check_manifest(&m), Err(VerifyError::Manifest));
}

#[test]
fn a_role_in_the_wrong_window_or_a_place_out_of_range_is_refused() {
    let place = |e: [u8; ENTRY_LEN]| SysTable::parse(&table(&[e])).map(|_| ());
    assert_eq!(place(entry("a", 0, IMG, 1, 3, 0, 0)), Err(TableError::Place), "a service in the app window");
    assert_eq!(place(entry("a", 0, IMG, 0, 0, 0, 0)), Ok(()), "a core app at app place 0: Home");
    assert_eq!(place(entry("a", 0, IMG, 0, 0, 1, 0)), Err(TableError::Place), "a core app in the system window (#814)");
    let n = crate::palloc::SYS_PLACES as u8;
    assert_eq!(place(entry("a", 0, IMG, 1, 3, 1, n)), Err(TableError::Place));
    assert_eq!(place(entry("a", 0, IMG, 1, 3, 1, 255)), Err(TableError::Place));
    assert_eq!(place(entry("a", 0, IMG, 1, 3, 1, n - 1)), Ok(()));
}

#[test]
fn a_bundle_header_must_be_a_real_one() {
    let mut h = [0xFFu8; BUNDLE_HEADER];
    assert_eq!(bundle_len(&h, 0x1_0000, 2), None, "erased flash");
    assert_eq!(bundle_len(&[0u8; 12], 0x1_0000, 2), None, "zeros");
    h[..12].copy_from_slice(&[b'L', b'S', b'Y', b'B', 1, 0, 2, 0, 0x00, 0x30, 0, 0]);
    assert_eq!(bundle_len(&h, 0x1_0000, 2), Some(0x3000));
    assert_eq!(bundle_len(&h, 0x2FFF, 2), None, "longer than the room");
    assert_eq!(bundle_len(&h[..11], 0x1_0000, 2), None, "short read");
    assert_eq!(bundle_len(&h, 0x1_0000, 3), None, "the table names another image count");
    assert_eq!(bundle_len(&h, 0x1_0000, 0), None);
    h[4] = 2;
    assert_eq!(bundle_len(&h, 0x1_0000, 2), None, "another version");
    h[4] = 1;
    h[8..12].copy_from_slice(&0x800u32.to_le_bytes());
    assert_eq!(bundle_len(&h, 0x1_0000, 2), None, "no room for its own header block");
}

#[test]
fn verify_bytes_and_the_entry_grant() {
    let b = one();
    let e = SysTable::parse(&b).unwrap().get(0).unwrap();
    assert_eq!(e.verify_bytes(IMG), Ok(()));
    assert_eq!(e.verify_bytes(b"image bytez"), Err(VerifyError::Hash));
    assert_eq!(e.verify_bytes(&IMG[1..]), Err(VerifyError::Range));
    let g = e.grant();
    assert_eq!((g.caps, g.services, g.limits.heap_max), (0x30, 8, 0x4000));
    assert_eq!(g.origin, lichen_abi::manifest::Origin::System);
}

#[test]
fn more_services_than_service_indices_are_refused() {
    use crate::procman::SERVICE_SLOTS;
    let svcs = |n: usize| -> Vec<[u8; ENTRY_LEN]> {
        (0..n).map(|i| entry(&std::format!("s{i}"), 0, IMG, 1, 10 + i as u16, 1, svc_place(i))).collect()
    };
    // the system window has more places than there are service indices, so the count check is what refuses the extra one
    const _: () = assert!(crate::palloc::SYS_PLACES > SERVICE_SLOTS);
    assert_eq!(SysTable::parse(&table(&svcs(SERVICE_SLOTS))).unwrap().len(), SERVICE_SLOTS);
    assert_eq!(SysTable::parse(&table(&svcs(SERVICE_SLOTS + 1))).map(|_| ()), Err(TableError::Services));
    // core apps do not count as services, and they sit in their own places
    let core = |n: usize| -> Vec<[u8; ENTRY_LEN]> {
        (0..n).map(|i| entry(&std::format!("c{i}"), 0, IMG, 0, 0, 0, crate::procman::core_place(i) as u8)).collect()
    };
    let mut mixed = svcs(SERVICE_SLOTS);
    mixed.extend(core(crate::procman::CORE_APPS.len()));
    assert!(SysTable::parse(&table(&mixed)).is_ok());
}

#[test]
fn core_apps_and_services_have_their_own_windows() {
    // #814: Home, Settings and gfx-svc in one table: the core apps at app places 0 and 1, gfx-svc at system place 1
    let t = table(&[
        entry("gfx", 0, IMG, 1, 4, 1, 1),
        entry("home", 0, IMG, 0, 0, 0, 0),
        entry("settings", 0, IMG, 0, 0, 0, 1),
    ]);
    let t = SysTable::parse(&t).unwrap();
    assert_eq!(t.len(), 3);
    // each image's link slot: a core app's is the app window's place, a service's the system place's
    let slot = |i: usize| t.get(i).unwrap().slot().unwrap();
    assert_eq!(slot(1), crate::life::link_slot(0).unwrap());
    assert_eq!(slot(2), crate::life::link_slot(1).unwrap());
    assert_eq!(slot(0), crate::elf::system_slot(1).unwrap());
    // a service in the app window or a core app in the system window is the wrong place, not a Duplicate
    assert_eq!(SysTable::parse(&table(&[entry("gfx", 0, IMG, 1, 4, 0, 1)])).map(|_| ()), Err(TableError::Place));
    assert_eq!(SysTable::parse(&table(&[entry("home", 0, IMG, 0, 0, 1, 0)])).map(|_| ()), Err(TableError::Place));
    // a core app takes its ordinal's place: the second core app cannot say place 0 or a place past the core apps
    let second = |p: u8| table(&[entry("home", 0, IMG, 0, 0, 0, 0), entry("settings", 0, IMG, 0, 0, 0, p)]);
    assert_eq!(SysTable::parse(&second(0)).map(|_| ()), Err(TableError::Place));
    assert!(SysTable::parse(&second(1)).is_ok());
    let n = crate::procman::CORE_APPS.len() as u8;
    assert_eq!(SysTable::parse(&table(&[entry("x", 0, IMG, 0, 0, 0, n)])).map(|_| ()), Err(TableError::Place));
    // a core app's place never collides with a service's: the same number in the other window parses
    let same = table(&[entry("home", 0, IMG, 0, 0, 0, 0), entry("gfx", 0, IMG, 1, 4, 1, 0)]);
    assert!(SysTable::parse(&same).is_ok());
}

#[test]
fn a_fifth_core_app_has_no_place() {
    let five: Vec<_> = (0..crate::procman::CORE_APPS.len() + 1)
        .map(|i| entry(&std::format!("c{i}"), 0, IMG, 0, 0, 0, i as u8))
        .collect();
    assert_eq!(SysTable::parse(&table(&five)).map(|_| ()), Err(TableError::Place));
}

/// #864: the Updater and Apps are two core apps at one place. The table says so (the fifth core app's place is not its
/// ordinal), each entry keeps its own caps and limits, and nothing else may share a place.
#[test]
fn core_apps_may_share_a_place_with_grants_of_their_own() {
    use crate::procman::core_place;
    let shared = core_place(4) as u8;
    let mut apps = entry("apps", 0, IMG, 0, 0, 0, shared);
    apps[60..64].copy_from_slice(&0x7u32.to_le_bytes());
    let cores = |last: [u8; ENTRY_LEN]| -> Vec<[u8; ENTRY_LEN]> {
        let mut v: Vec<_> =
            (0..4).map(|i| entry(&std::format!("c{i}"), 0, IMG, 0, 0, 0, core_place(i) as u8)).collect();
        v.push(last);
        v
    };
    let t = table(&cores(apps));
    let t = SysTable::parse(&t).unwrap();
    let (updater, apps) = (t.get(3).unwrap(), t.get(4).unwrap());
    assert_eq!((updater.place, apps.place), (shared, shared));
    assert_ne!(updater.grant().caps, apps.grant().caps, "a grant is the entry's, never the place's");
    assert_eq!(apps.grant().caps, 0x7);
    // the fifth core app takes the place its ordinal names in CORE_APPS, no other
    for p in [0, shared - 1, shared + 1, 4] {
        let bad = table(&cores(entry("apps", 0, IMG, 0, 0, 0, p)));
        assert_eq!(SysTable::parse(&bad).map(|_| ()), Err(TableError::Place), "place {p}");
    }
    // two services still cannot share a place, nor a service and a service id
    let two = table(&[entry("a", 0, IMG, 1, 4, 1, 1), entry("b", 0, IMG, 1, 5, 1, 1)]);
    assert_eq!(SysTable::parse(&two).map(|_| ()), Err(TableError::Duplicate));
}
