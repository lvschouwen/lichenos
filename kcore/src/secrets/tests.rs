extern crate std;
use super::*;
use std::format;

const CAPS: u32 = cap::APP_SECRETS;

fn app(name: &str, pub_byte: u8) -> AppId {
    AppId::new(name, [pub_byte; 8]).unwrap()
}

#[test]
fn an_app_keeps_and_reads_its_own_secret() {
    let mut s = Store::new();
    let a = app("remote-shell", 1);
    s.put(&a, CAPS, "host key", b"key bytes", Persist::Session).unwrap();
    let mut out = [0u8; 64];
    assert_eq!(s.get(&a, CAPS, "host key", &mut out), Ok(9));
    assert_eq!(&out[..9], b"key bytes");
    // replaced, not duplicated
    s.put(&a, CAPS, "host key", b"new", Persist::Session).unwrap();
    assert_eq!((s.count(), s.get(&a, CAPS, "host key", &mut out)), (1, Ok(3)));
    s.delete(&a, CAPS, "host key").unwrap();
    assert_eq!(s.get(&a, CAPS, "host key", &mut out), Err(Error::NotFound));
}

#[test]
fn another_app_or_publisher_never_reaches_a_namespace() {
    let mut s = Store::new();
    let mine = app("remote-shell", 1);
    s.put(&mine, CAPS, "k", b"secret", Persist::Session).unwrap();
    let mut out = [0u8; 16];
    // another app, the same name under another publisher, an unsigned app of that name: all see nothing
    for other in [app("mail", 1), app("remote-shell", 2), AppId::unsigned("remote-shell").unwrap()] {
        assert_eq!(s.get(&other, CAPS, "k", &mut out), Err(Error::NotFound));
        assert_eq!(s.delete(&other, CAPS, "k"), Err(Error::NotFound));
        s.put(&other, CAPS, "k", b"theirs", Persist::Session).unwrap();
    }
    assert_eq!(s.get(&mine, CAPS, "k", &mut out), Ok(6));
    assert_eq!(&out[..6], b"secret", "their puts did not touch mine");
    assert_eq!(s.count(), 4);
}

#[test]
fn every_operation_needs_the_capability() {
    let mut s = Store::new();
    let a = app("a", 1);
    let mut out = [0u8; 8];
    for caps in [0, !CAPS, cap::SPAWN | cap::NET] {
        assert_eq!(s.put(&a, caps, "k", b"v", Persist::Session), Err(Error::Denied));
        assert_eq!(s.get(&a, caps, "k", &mut out), Err(Error::Denied));
        assert_eq!(s.delete(&a, caps, "k"), Err(Error::Denied));
    }
    assert_eq!(s.count(), 0);
    // an SD app can hold it: the capability is inside the SD ceiling
    let sd = lichen_abi::manifest::Origin::Sd;
    assert_eq!(lichen_abi::manifest::effective_caps(cap::APP_SECRETS, sd), cap::APP_SECRETS);
}

#[test]
fn a_persistent_secret_is_refused_and_nothing_is_stored() {
    let mut s = Store::new();
    assert_eq!(s.put(&app("a", 1), CAPS, "k", b"v", Persist::Persistent), Err(Error::NoSecurePersistence));
    assert_eq!(s.count(), 0);
}

#[test]
fn sizes_and_quotas_are_bounded() {
    let mut s = Store::new();
    let a = app("a", 1);
    assert_eq!(s.put(&a, CAPS, "", b"v", Persist::Session), Err(Error::BadSize));
    assert_eq!(s.put(&a, CAPS, &"k".repeat(KEY_MAX + 1), b"v", Persist::Session), Err(Error::BadSize));
    assert_eq!(s.put(&a, CAPS, "k", &[0; VALUE_MAX + 1], Persist::Session), Err(Error::BadSize));
    assert!(s.put(&a, CAPS, "k", &[7; VALUE_MAX], Persist::Session).is_ok());
    assert_eq!(s.get(&a, CAPS, "k", &mut [0u8; 8]), Err(Error::BadSize), "a short out buffer gets nothing");
    for i in 1..PER_APP_MAX {
        s.put(&a, CAPS, &format!("k{i}"), b"v", Persist::Session).unwrap();
    }
    assert_eq!(s.put(&a, CAPS, "one more", b"v", Persist::Session), Err(Error::Full));
    // one app's quota does not use up another's, but the whole store is bounded too
    'apps: for i in 0.. {
        let other = app(&format!("app{i}"), 3);
        for j in 0..PER_APP_MAX {
            if s.put(&other, CAPS, &format!("k{j}"), b"v", Persist::Session).is_err() {
                break 'apps;
            }
        }
    }
    assert_eq!(s.count(), ENTRIES_MAX);
    assert!(AppId::new("", [0; 8]).is_none() && AppId::new(&"n".repeat(NAME_MAX + 1), [0; 8]).is_none());
}

#[test]
fn purging_an_app_wipes_its_secrets_and_only_its_own() {
    let mut s = Store::new();
    let (a, b) = (app("a", 1), app("b", 1));
    s.put(&a, CAPS, "k1", b"AAAA", Persist::Session).unwrap();
    s.put(&a, CAPS, "k2", b"BBBB", Persist::Session).unwrap();
    s.put(&b, CAPS, "k1", b"CCCC", Persist::Session).unwrap();
    assert_eq!(s.purge_app(&a), 2);
    assert_eq!((s.count_of(&a), s.count_of(&b)), (0, 1));
    // the freed slots hold no value bytes
    assert!(!s.entries.iter().any(|e| !e.used && (e.value.iter().any(|&x| x != 0) || e.key.iter().any(|&x| x != 0))));
    assert_eq!(s.purge_app(&a), 0);
    s.purge_all();
    assert_eq!(s.count(), 0);
}

#[test]
fn an_overwrite_or_a_delete_leaves_no_old_bytes() {
    let mut s = Store::new();
    let a = app("a", 1);
    s.put(&a, CAPS, "k", &[0x5A; 150], Persist::Session).unwrap();
    s.put(&a, CAPS, "k", b"short", Persist::Session).unwrap();
    let e = s.entries.iter().find(|e| e.used).unwrap();
    assert!(e.value[5..].iter().all(|&x| x == 0), "the tail of the older, longer value is gone");
    s.delete(&a, CAPS, "k").unwrap();
    assert!(s.entries.iter().all(|e| e.value.iter().all(|&x| x == 0) && e.key.iter().all(|&x| x == 0)));
}

#[test]
fn what_a_dump_or_a_log_can_show_is_a_count() {
    let mut s = Store::new();
    let a = app("hunter2-app", 1);
    s.put(&a, CAPS, "password-key", b"hunter2-value", Persist::Session).unwrap();
    for text in [format!("{s:?}"), format!("{a:?}"), format!("{:?}", Error::NotFound)] {
        for needle in ["hunter2", "password", "value"] {
            assert!(!text.contains(needle), "{text}");
        }
    }
    assert_eq!(format!("{s:?}"), "Store(1 secrets)");
}
