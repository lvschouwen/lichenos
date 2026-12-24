use super::*;
use crate::nor::{Nor, SECTOR};
use crate::secrets::SYSTEM_PUBLISHER;
use crate::secretvault::{installed, Instances, Vault, WriteBudget};
use crate::wifistore::new_scratch;
use lichen_abi::manifest::cap;
use std::vec;
use std::vec::Vec;

extern crate std;

const CAPS: u32 = cap::APP_SECRETS;

fn app(n: &str, p: u8) -> Caller {
    Caller { id: AppId::new(n, [p; 8]).unwrap(), caps: CAPS, system: false, vouch: Vouch::Yes }
}

fn system(n: &str) -> Caller {
    Caller { id: AppId::new(n, SYSTEM_PUBLISHER).unwrap(), caps: CAPS, system: true, vouch: Vouch::Yes }
}

struct Flash3([Vec<u8>; 3]);

impl Flash3 {
    fn new() -> Self {
        Flash3([0; 3].map(|_| vec![0xFF; 2 * SECTOR]))
    }

    fn vault<T>(&mut self, f: impl FnOnce(&mut Vault<'_, Nor<'_>>) -> T) -> T {
        let [a, b, c] = &mut self.0;
        let (mut secrets, mut keys, mut pins) =
            (Nor::new(0, a).unwrap(), Nor::new(0, b).unwrap(), Nor::new(0, c).unwrap());
        let mut scratch = new_scratch();
        let mut budget = WriteBudget::new();
        f(&mut Vault {
            secrets: &mut secrets,
            keys: &mut keys,
            pins: &mut pins,
            scratch: &mut scratch,
            entropy: |k| {
                k.fill(7);
                true
            },
            budget: &mut budget,
            now_ms: 0,
        })
    }
}

fn put(key: &'static str, value: &'static [u8], persist: secret::Persist) -> Request<'static> {
    Request::Put { key, value, persist }
}

/// One request with persistence, the answer as (kind, value) so it outlives the buffers.
fn ask(f: &mut Flash3, s: &mut Store, c: &Caller, req: Request<'_>) -> Result<(u8, Vec<u8>), Errno> {
    let mut out = [0u8; secret::VALUE_MAX];
    f.vault(|v| {
        handle(s, v, c, req, &mut out).map(|r| match r {
            Reply::Info { held, persistent } => (held, vec![u8::from(persistent)]),
            Reply::Value { data } => (0, data.to_vec()),
            Reply::Purged { count } => (count, Vec::new()),
            Reply::Stored | Reply::Deleted => (0, Vec::new()),
        })
    })
}

fn session(s: &mut Store, c: &Caller, req: Request<'_>) -> Result<(), Errno> {
    let mut out = [0u8; secret::VALUE_MAX];
    Flash3::new().vault(|v| handle(s, v, c, req, &mut out).map(|_| ()))
}

use secret::Persist::{Persistent, Session};

const GET: Request<'static> = Request::Get { key: "k" };

#[test]
fn put_get_delete_and_info_for_the_caller_only() {
    let mut s = Store::new();
    let (a, b) = (app("a", 1), app("b", 1));
    assert_eq!(session(&mut s, &a, put("k", b"v1", Session)), Ok(()));
    assert_eq!(ask(&mut Flash3::new(), &mut s, &a, GET), Ok((0, b"v1".to_vec())));
    assert_eq!(session(&mut s, &b, GET), Err(err::ENOENT));
    assert_eq!(session(&mut s, &b, Request::Delete { key: "k" }), Err(err::ENOENT));
    assert_eq!(session(&mut s, &a, Request::Delete { key: "k" }), Ok(()));
    assert_eq!(session(&mut s, &a, GET), Err(err::ENOENT));
}

#[test]
fn no_capability_no_answer_and_no_flash_touched() {
    let (mut f, mut s) = (Flash3::new(), Store::new());
    let mut a = app("a", 1);
    a.caps = 0;
    for r in [Request::Info, GET, Request::Delete { key: "k" }, put("k", b"v", Persistent)] {
        assert_eq!(ask(&mut f, &mut s, &a, r), Err(err::EPERM));
    }
    assert!(f.0.iter().all(|p| p.iter().all(|&b| b == 0xFF)));
}

#[test]
fn an_unattested_app_cannot_persist() {
    let mut s = Store::new();
    let a = Caller { vouch: Vouch::No, ..app("a", 1) };
    assert_eq!(session(&mut s, &a, put("k", b"v", Persistent)), Err(err::ENOTSUP));
    assert_eq!(s.count(), 0);
}

#[test]
fn a_persisted_secret_survives_a_reboot_and_a_key_lives_in_one_place() {
    let (mut f, mut s) = (Flash3::new(), Store::new());
    let a = app("mesh", 1);
    assert_eq!(ask(&mut f, &mut s, &a, put("k", b"old", Session)), Ok((0, vec![])));
    assert_eq!(ask(&mut f, &mut s, &a, put("k", b"kept", Persistent)), Ok((0, vec![])));
    assert_eq!(s.count(), 0, "the session copy is gone");
    assert_eq!(ask(&mut f, &mut s, &a, Request::Info), Ok((1, vec![1])));
    let mut rebooted = Store::new();
    assert_eq!(ask(&mut f, &mut rebooted, &a, GET), Ok((0, b"kept".to_vec())));
    assert_eq!(ask(&mut f, &mut rebooted, &app("mesh", 2), GET), Err(err::ENOENT), "another publisher");
    assert_eq!(ask(&mut f, &mut rebooted, &a, put("k", b"now", Session)), Ok((0, vec![])));
    assert_eq!(ask(&mut f, &mut Store::new(), &a, GET), Err(err::ENOENT), "no stale persisted copy");
}

#[test]
fn delete_reaches_a_persisted_secret() {
    let (mut f, mut s) = (Flash3::new(), Store::new());
    let a = app("mesh", 1);
    ask(&mut f, &mut s, &a, put("k", b"v", Persistent)).unwrap();
    assert_eq!(ask(&mut f, &mut s, &a, Request::Delete { key: "k" }), Ok((0, vec![])));
    assert_eq!(ask(&mut f, &mut s, &a, GET), Err(err::ENOENT));
}

#[test]
fn only_a_system_app_purges_and_it_takes_both_places_and_the_pin() {
    let (mut f, mut s) = (Flash3::new(), Store::new());
    let (a, keep, sys) = (app("mesh", 1), app("other", 1), system("mesh"));
    f.vault(|v| pin(v, "mesh", 1, 9)).unwrap();
    ask(&mut f, &mut s, &a, put("k", b"v", Persistent)).unwrap();
    ask(&mut f, &mut s, &a, put("s", b"v", Session)).unwrap();
    ask(&mut f, &mut s, &keep, put("k", b"v", Persistent)).unwrap();
    // a system app's own secrets under the same name are not the card app's
    ask(&mut f, &mut s, &sys, put("k", b"sys", Persistent)).unwrap();
    let purge = Request::Purge { app: "mesh" };
    assert_eq!(ask(&mut f, &mut s, &a, purge), Err(err::EPERM));
    assert_eq!(ask(&mut f, &mut s, &system("updater"), purge), Ok((2, vec![])));
    assert_eq!(ask(&mut f, &mut s, &a, Request::Info), Ok((0, vec![1])));
    assert_eq!(ask(&mut f, &mut s, &keep, GET), Ok((0, b"v".to_vec())));
    assert_eq!(ask(&mut f, &mut s, &sys, GET), Ok((0, b"sys".to_vec())));
    assert_eq!(f.vault(|v| v.attest("mesh", &[9; 32])).vouch, Vouch::No);
}

#[test]
fn the_wire_and_the_store_agree_on_their_limits() {
    assert_eq!((crate::secrets::KEY_MAX, crate::secrets::VALUE_MAX), (secret::KEY_MAX, secret::VALUE_MAX));
    let (mut f, mut s) = (Flash3::new(), Store::new());
    let a = app("a", 1);
    let full = [9u8; secret::VALUE_MAX];
    let r = Request::Put { key: "k", value: &full, persist: Persistent };
    ask(&mut f, &mut s, &a, r).unwrap();
    assert_eq!(ask(&mut f, &mut s, &a, GET), Ok((0, full.to_vec())));
}

/// `app` installed from publisher `p`'s package with an ELF whose hash is all `sha`; nothing of it runs.
fn pin(v: &mut Vault<'_, Nor<'_>>, app: &str, p: u8, sha: u8) -> Result<(), Errno> {
    installed(&mut Instances::<1>::new(), |_| false, None, v, (app, [p; 8]), Some(&[sha; 32]))
}

#[test]
fn a_copy_nobody_vouches_for_can_tell_never_kept_from_kept_and_out_of_reach() {
    let (mut f, mut s) = (Flash3::new(), Store::new());
    let stranger = Caller { vouch: Vouch::No, ..app("mesh", 9) };
    let del = Request::Delete { key: "k" };
    // nothing kept, or only by a system app of the same name: there is no such secret
    ask(&mut f, &mut s, &system("mesh"), put("k", b"sys", Persistent)).unwrap();
    for r in [GET, del] {
        assert_eq!(ask(&mut f, &mut s, &stranger, r), Err(err::ENOENT));
    }
    ask(&mut f, &mut s, &app("mesh", 1), put("other", b"v", Persistent)).unwrap();
    for r in [GET, del] {
        assert_eq!(ask(&mut f, &mut s, &stranger, r), Err(err::ENOTVOUCHED));
        // the app itself, and an app of another name, get the plain answer
        assert_eq!(ask(&mut f, &mut s, &app("mesh", 1), r), Err(err::ENOENT));
        assert_eq!(ask(&mut f, &mut s, &Caller { vouch: Vouch::No, ..app("mesh2", 9) }, r), Err(err::ENOENT));
    }
    // it still has its session, and nothing more
    assert_eq!(ask(&mut f, &mut s, &stranger, put("k", b"mine", Session)), Ok((0, vec![])));
    assert_eq!(ask(&mut f, &mut s, &stranger, GET), Ok((0, b"mine".to_vec())));
    assert_eq!(ask(&mut f, &mut s, &stranger, Request::Info), Ok((1, vec![0])));
    assert_eq!(ask(&mut f, &mut s, &stranger, put("k", b"v", Persistent)), Err(err::ENOTSUP));
}

#[test]
fn an_app_whose_pin_could_not_be_read_hears_of_an_error_not_of_a_missing_secret() {
    let (mut f, mut s) = (Flash3::new(), Store::new());
    ask(&mut f, &mut s, &app("mesh", 1), put("k", b"v", Persistent)).unwrap();
    let doubt = Caller { vouch: Vouch::Unread, ..app("mesh", 9) };
    for r in [GET, Request::Delete { key: "k" }, Request::Info, put("k", b"v", Persistent)] {
        assert_eq!(ask(&mut f, &mut s, &doubt, r), Err(err::EIO));
    }
    assert_eq!(ask(&mut f, &mut s, &doubt, put("k", b"now", Session)), Ok((0, vec![])));
    assert_eq!(ask(&mut f, &mut s, &doubt, GET), Ok((0, b"now".to_vec())));
    assert_eq!(ask(&mut f, &mut s, &app("mesh", 1), GET), Ok((0, b"v".to_vec())), "what is kept is untouched");
}

#[test]
fn a_purge_names_the_app_to_revoke_before_it_is_tried_and_only_a_system_app_can() {
    let purge = Request::Purge { app: "mesh" };
    let updater = system("updater");
    assert_eq!(purges(&updater, &purge), Some("mesh"));
    assert_eq!(purges(&updater, &GET), None);
    assert_eq!(purges(&app("mesh", 1), &purge), None);
    assert_eq!(purges(&Caller { caps: 0, ..updater }, &purge), None);
    // the one it named is revoked whatever the store answers
    let mut out = [0u8; secret::VALUE_MAX];
    assert_eq!(handle(&mut Store::new(), &mut Stuck, &updater, purge, &mut out).map(|_| ()), Err(err::EIO));
}

/// A persisted store that holds an old value and cannot remove it (the write budget is spent).
struct Stuck;

impl Persisted for Stuck {
    fn get(&mut self, _: &AppId, _: &str, out: &mut [u8]) -> Result<Option<usize>, Errno> {
        out[..3].copy_from_slice(b"old");
        Ok(Some(3))
    }
    fn put(&mut self, _: &AppId, _: &str, _: &[u8]) -> Result<(), Errno> {
        Err(err::EAGAIN)
    }
    fn delete(&mut self, _: &AppId, _: &str) -> Result<bool, Errno> {
        Err(err::EAGAIN)
    }
    fn count_of(&mut self, _: &AppId) -> Result<usize, Errno> {
        Ok(1)
    }
    fn purge(&mut self, _: &str) -> Result<usize, Errno> {
        Err(err::EIO)
    }
    fn kept(&mut self, _: &AppId) -> Result<bool, Errno> {
        Ok(true)
    }
}

#[test]
fn a_newer_session_value_wins_over_a_persisted_one_that_could_not_be_removed() {
    let (mut s, a) = (Store::new(), app("a", 1));
    let mut out = [0u8; secret::VALUE_MAX];
    let r = handle(&mut s, &mut Stuck, &a, put("k", b"new", Session), &mut out);
    assert_eq!(r.map(|_| ()), Err(err::EAGAIN));
    assert_eq!(handle(&mut s, &mut Stuck, &a, GET, &mut out), Ok(Reply::Value { data: b"new" }));
}
