use super::*;
use crate::nor::{Nor, SECTOR};
use crate::secretvault::{Vault, WriteBudget};
use crate::wifistore::new_scratch;
use lichen_abi::manifest::cap;
use std::vec;
use std::vec::Vec;

extern crate std;

const CAPS: u32 = cap::APP_SECRETS;

fn app(n: &str, p: u8) -> Caller {
    Caller { id: AppId::new(n, [p; 8]).unwrap(), caps: CAPS, system: false }
}

fn system(n: &str) -> Caller {
    Caller { id: AppId::new(n, SYSTEM_PUBLISHER).unwrap(), caps: CAPS, system: true }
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
        handle(s, Some(v), c, req, &mut out).map(|r| match r {
            Reply::Info { held, persistent } => (held, vec![u8::from(persistent)]),
            Reply::Value { data } => (0, data.to_vec()),
            Reply::Purged { count } => (count, Vec::new()),
            Reply::Stored | Reply::Deleted => (0, Vec::new()),
        })
    })
}

fn session(s: &mut Store, c: &Caller, req: Request<'_>) -> Result<(), Errno> {
    let mut out = [0u8; secret::VALUE_MAX];
    handle(s, None::<&mut Vault<'_, Nor<'_>>>, c, req, &mut out).map(|_| ())
}

use secret::Persist::{Persistent, Session};

const GET: Request<'static> = Request::Get { key: "k" };

#[test]
fn put_get_delete_and_info_for_the_caller_only() {
    let mut s = Store::new();
    let (a, b) = (app("a", 1), app("b", 1));
    assert_eq!(session(&mut s, &a, put("k", b"v1", Session)), Ok(()));
    let mut out = [0u8; secret::VALUE_MAX];
    let none = None::<&mut Vault<'_, Nor<'_>>>;
    assert_eq!(handle(&mut s, none, &a, GET, &mut out), Ok(Reply::Value { data: b"v1" }));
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
    let a = app("a", 1);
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
    f.vault(|v| v.pin("mesh", [1; 8], &[9; 32])).unwrap();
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
    assert!(!f.vault(|v| v.attest("mesh", &[9; 32])).attested);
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
}

#[test]
fn a_newer_session_value_wins_over_a_persisted_one_that_could_not_be_removed() {
    let (mut s, a) = (Store::new(), app("a", 1));
    let mut out = [0u8; secret::VALUE_MAX];
    let r = handle(&mut s, Some(&mut Stuck), &a, put("k", b"new", Session), &mut out);
    assert_eq!(r.map(|_| ()), Err(err::EAGAIN));
    assert_eq!(handle(&mut s, Some(&mut Stuck), &a, GET, &mut out), Ok(Reply::Value { data: b"new" }));
}
