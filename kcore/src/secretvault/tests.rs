use super::*;
use crate::nor::{Nor, SECTOR as NOR_SECTOR};
use crate::settings::{Error as FlashError, Flash};
use crate::wifistore::new_scratch;

extern crate std;
use std::vec;
use std::vec::Vec;

fn good_entropy(k: &mut [u8; 32]) -> bool {
    k.fill(3);
    true
}

fn no_entropy(_: &mut [u8; 32]) -> bool {
    false
}

struct Disk {
    places: [Vec<u8>; 3],
    budget: WriteBudget,
    entropy: bool,
    now_ms: u32,
}

impl Disk {
    fn new() -> Self {
        let places = [0; 3].map(|_| vec![0xFF; 2 * NOR_SECTOR]);
        Disk { places, budget: WriteBudget::new(), entropy: true, now_ms: 0 }
    }

    fn with<T>(&mut self, f: impl FnOnce(&mut Vault<'_, Nor<'_>>) -> T) -> T {
        let [a, b, c] = &mut self.places;
        let (mut secrets, mut keys, mut pins) =
            (Nor::new(0, a).unwrap(), Nor::new(0, b).unwrap(), Nor::new(0, c).unwrap());
        let mut scratch = new_scratch();
        let entropy = if self.entropy { good_entropy } else { no_entropy };
        f(&mut Vault {
            secrets: &mut secrets,
            keys: &mut keys,
            pins: &mut pins,
            scratch: &mut scratch,
            entropy,
            budget: &mut self.budget,
            now_ms: self.now_ms,
        })
    }
}

/// `app` installed from publisher `p`'s package with an ELF whose hash is all `sha`; nothing of it runs.
fn pin<F: Flash>(v: &mut Vault<'_, F>, app: &str, p: u8, sha: u8) -> Result<(), Errno> {
    installed(&mut Instances::<1>::new(), |_| false, None, v, (app, [p; 8]), Some(&[sha; 32]))
}

#[test]
fn only_the_pinned_image_is_attested() {
    let mut d = Disk::new();
    // a hand-placed app, nothing installed: session only, named by its own hash
    let a = d.with(|v| v.attest("mesh", &[4; 32]));
    assert!(a.vouch == Vouch::No && a.publisher == [4; 8]);
    d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
    let a = d.with(|v| v.attest("mesh", &[5; 32]));
    assert!(a.vouch == Vouch::Yes && a.publisher == [1; 8]);
    // a swapped ELF, or the pinned one under another name, is not the publisher
    for (name, sha) in [("mesh", [6; 32]), ("mesh2", [5; 32])] {
        let a = d.with(|v| v.attest(name, &sha));
        assert!(a.vouch == Vouch::No && a.publisher != [1; 8]);
    }
    d.with(|v| v.unpin("mesh")).unwrap();
    assert_eq!(d.with(|v| v.attest("mesh", &[5; 32])).vouch, Vouch::No);
}

#[test]
fn an_update_keeps_the_secrets_and_a_new_publisher_purges_them() {
    let mut d = Disk::new();
    d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.with(|v| v.put(&id, "id", b"node")).unwrap();
    d.with(|v| pin(v, "mesh", 1, 6)).unwrap();
    let mut out = [0u8; 16];
    assert_eq!(d.with(|v| v.get(&id, "id", &mut out)), Ok(Some(4)));
    d.with(|v| pin(v, "mesh", 2, 7)).unwrap();
    assert_eq!(d.with(|v| v.get(&id, "id", &mut out)), Ok(None));
    assert_eq!(d.with(|v| v.attest("mesh", &[7; 32])).vouch, Vouch::Yes);
}

#[test]
fn a_lost_key_starts_both_stores_over_and_no_entropy_keeps_nothing() {
    let mut d = Disk::new();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.entropy = false;
    assert_eq!(d.with(|v| v.put(&id, "id", b"node")), Err(err::EIO));
    assert!(d.places[0].iter().all(|&b| b == 0xFF));
    d.entropy = true;
    d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
    d.with(|v| v.put(&id, "id", b"node")).unwrap();
    d.places[1].fill(0xFF);
    let mut out = [0u8; 16];
    assert_eq!(d.with(|v| v.get(&id, "id", &mut out)), Ok(None));
    d.with(|v| v.put(&id, "other", b"x")).unwrap();
    assert_eq!(d.with(|v| v.count_of(&id)), Ok(1));
    assert_eq!(d.with(|v| v.attest("mesh", &[5; 32])).vouch, Vouch::No, "reinstall pins again");
}

#[test]
fn writes_are_budgeted_and_an_unchanged_value_costs_no_erase() {
    let mut d = Disk::new();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.with(|v| v.put(&id, "id", b"same")).unwrap();
    let flash = d.places[0].clone();
    d.with(|v| v.put(&id, "id", b"same")).unwrap();
    assert_eq!(d.places[0], flash);
    let mut refused = 0;
    for i in 0..WriteBudget::APP_BURST {
        refused += usize::from(d.with(|v| v.put(&id, "id", &[i])) == Err(err::EAGAIN));
    }
    assert_eq!(refused, 1, "the unchanged put was free");
    d.now_ms = WriteBudget::APP_REFILL_MS;
    assert_eq!(d.with(|v| v.put(&id, "id", b"later")), Ok(()));
    assert_eq!(d.with(|v| v.put(&id, "id", b"again")), Err(err::EAGAIN));
}

#[test]
fn an_unchanged_put_is_free_even_with_the_budget_spent() {
    let mut d = Disk::new();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    for i in 0..WriteBudget::APP_BURST {
        d.with(|v| v.put(&id, "id", &[i])).unwrap();
    }
    assert_eq!(d.with(|v| v.put(&id, "id", &[WriteBudget::APP_BURST - 1])), Ok(()));
    assert_eq!(d.with(|v| v.put(&id, "id", b"new")), Err(err::EAGAIN));
    // an install's pin is not an app's write
    d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
}

fn card(name: &str) -> AppId {
    AppId::new(name, [1; 8]).unwrap()
}

/// Puts changing values until one is refused: how many went through.
fn drain(d: &mut Disk, who: &AppId) -> u8 {
    let mut n = 0;
    while d.with(|v| v.put(who, "k", &[n])) == Ok(()) {
        n += 1;
        assert!(n <= WriteBudget::BURST);
    }
    n
}

#[test]
fn one_app_in_a_loop_leaves_another_able_to_save() {
    let mut d = Disk::new();
    let (greedy, mesh) = (card("greedy"), card("mesh"));
    assert_eq!(drain(&mut d, &greedy), WriteBudget::APP_BURST);
    assert_eq!(d.with(|v| v.put(&mesh, "id", b"node")), Ok(()));
    // every other write the flash earns back is nobody's but the others'
    d.now_ms = WriteBudget::REFILL_MS;
    assert_eq!(d.with(|v| v.put(&greedy, "k", b"more")), Err(err::EAGAIN));
    assert_eq!(d.with(|v| v.put(&mesh, "id", b"new")), Ok(()));
    d.now_ms = WriteBudget::APP_REFILL_MS;
    assert_eq!(d.with(|v| v.put(&greedy, "k", b"more")), Ok(()));
}

#[test]
fn apps_from_the_card_leave_writes_for_the_system_and_the_flash_gets_no_more_than_before() {
    let mut d = Disk::new();
    let cards = drain(&mut d, &card("one")) + drain(&mut d, &card("two"));
    assert_eq!(cards, WriteBudget::APPS_BURST);
    let system = AppId::new("wifi", SYSTEM_PUBLISHER).unwrap();
    assert_eq!(drain(&mut d, &system), WriteBudget::BURST - cards);
}

#[test]
fn each_app_has_its_own_allowance_whatever_its_name_hashes_to() {
    let mut d = Disk::new();
    // the same 32-bit FNV-1a over name and publisher
    let (one, other) = (card("a93904"), card("a100346"));
    assert_eq!(drain(&mut d, &one), WriteBudget::APP_BURST);
    assert_eq!(d.with(|v| v.put(&other, "k", b"x")), Ok(()));
}

#[test]
fn a_ninth_app_takes_the_place_of_the_one_that_owes_least() {
    let mut b = WriteBudget::new();
    let apps: [AppId; TRACKED + 1] = core::array::from_fn(|i| card(["a", "b", "c", "d", "e", "f", "g", "h", "i"][i]));
    for (i, who) in apps[..TRACKED].iter().enumerate() {
        b.app(who, 0).spent = if i == 3 { 1 } else { 2 };
    }
    assert_eq!(b.app(&apps[TRACKED], 0).spent, 0);
    for (i, who) in apps[..TRACKED].iter().enumerate().filter(|(i, _)| *i != 3) {
        assert_eq!(b.app(who, 0).spent, 2, "app {i} keeps what it owes");
    }
}

/// A place whose reads of one sector fail, or its next programs.
struct Flaky<'a> {
    nor: Nor<'a>,
    bad: Option<u32>,
    /// How many programs fail before one works.
    fails: u32,
}

impl Flash for Flaky<'_> {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        if self.bad == Some(offset / NOR_SECTOR as u32) {
            return Err(FlashError::Flash);
        }
        Flash::read(&mut self.nor, offset, buf)
    }
    fn erase(&mut self, offset: u32) -> Result<(), FlashError> {
        Flash::erase(&mut self.nor, offset)
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        if self.fails > 0 {
            self.fails -= 1;
            return Err(FlashError::Flash);
        }
        Flash::program(&mut self.nor, offset, data)
    }
}

#[test]
fn a_key_that_cannot_be_read_is_an_error_and_destroys_nothing() {
    let mut d = Disk::new();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
    d.with(|v| v.put(&id, "id", b"node")).unwrap();
    let before = d.places.clone();
    for bad in [0, 1] {
        let [a, b, c] = &mut d.places;
        let flaky = |ram, bad| Flaky { nor: Nor::new(0, ram).unwrap(), bad, fails: 0 };
        let (mut secrets, mut keys, mut pins) = (flaky(a, None), flaky(b, Some(bad)), flaky(c, None));
        let mut scratch = new_scratch();
        let mut v = Vault {
            secrets: &mut secrets,
            keys: &mut keys,
            pins: &mut pins,
            scratch: &mut scratch,
            entropy: good_entropy,
            budget: &mut d.budget,
            now_ms: 0,
        };
        assert_eq!(v.put(&id, "id", b"other"), Err(err::EIO), "sector {bad}");
        assert_eq!(pin(&mut v, "mesh", 1, 6), Err(err::EIO));
        assert_eq!(v.attest("mesh", &[5; 32]).vouch, Vouch::Unread);
        assert_eq!(d.places, before);
    }
}

/// `f` over places that fail: `bad` is a sector of the key that cannot be read, `fails` how many writes of a pin fail.
fn failing<T>(d: &mut Disk, bad: Option<u32>, fails: u32, f: impl FnOnce(&mut Vault<'_, Flaky<'_>>) -> T) -> T {
    let [a, b, c] = &mut d.places;
    let flaky = |ram, bad, fails| Flaky { nor: Nor::new(0, ram).unwrap(), bad, fails };
    let (mut secrets, mut keys, mut pins) = (flaky(a, None, 0), flaky(b, bad, 0), flaky(c, None, fails));
    let mut scratch = new_scratch();
    f(&mut Vault {
        secrets: &mut secrets,
        keys: &mut keys,
        pins: &mut pins,
        scratch: &mut scratch,
        entropy: good_entropy,
        budget: &mut d.budget,
        now_ms: 0,
    })
}

/// The app runs at place 0 as `publisher`'s, another app at place 1.
fn running(publisher: u8) -> Instances<2> {
    let who = |p| Some(Attested { publisher: [p; 8], vouch: Vouch::Yes });
    let mut i = Instances::new();
    i.set(0, who(publisher));
    i.set(1, who(1));
    i
}

const MESH: fn(usize) -> bool = |place| place == 0;

#[test]
fn another_publishers_install_ends_the_access_of_the_copy_that_runs_whatever_the_flash_does() {
    for (bad, ends) in [(None, Ok(())), (Some(0), Err(err::EIO))] {
        let mut d = Disk::new();
        d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
        let (mut who, mut session) = (running(1), Store::new());
        let caps = lichen_abi::manifest::cap::APP_SECRETS;
        session.put(&card("mesh"), caps, "k", b"v", crate::secrets::Persist::Session).unwrap();
        let sha = [7; 32];
        let r =
            failing(&mut d, bad, 0, |v| installed(&mut who, MESH, Some(&mut session), v, ("mesh", [2; 8]), Some(&sha)));
        assert_eq!(r, ends);
        assert!(who.get(0).is_none(), "the old publisher's copy still has access ({ends:?})");
        assert!(who.get(1).is_some(), "another app is left alone");
        assert_eq!(session.count(), 0);
    }
}

#[test]
fn an_update_by_the_same_publisher_leaves_the_copy_that_runs_its_access() {
    let (mut d, mut who) = (Disk::new(), running(1));
    d.with(|v| installed(&mut who, MESH, None, v, ("mesh", [1; 8]), Some(&[6; 32]))).unwrap();
    assert!(who.get(0).is_some());
}

#[test]
fn another_publishers_app_that_keeps_nothing_still_ends_what_the_old_one_kept() {
    let mut d = Disk::new();
    d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
    d.with(|v| v.put(&card("mesh"), "id", b"node")).unwrap();
    d.with(|v| installed(&mut running(1), MESH, None, v, ("mesh", [2; 8]), None)).unwrap();
    assert_eq!(d.with(|v| v.count_of(&card("mesh"))), Ok(0));
    assert_eq!(d.with(|v| v.attest("mesh", &[5; 32])).vouch, Vouch::No);
    // the same publisher's update without the right keeps them: the next one may ask for them again
    d.with(|v| v.put(&card("mesh"), "id", b"node")).unwrap();
    d.with(|v| installed(&mut running(1), MESH, None, v, ("mesh", [1; 8]), None)).unwrap();
    assert_eq!(d.with(|v| v.count_of(&card("mesh"))), Ok(1));
}

#[test]
fn a_stamp_that_fails_once_is_written_at_the_second_try() {
    for (fails, vouch) in [(1, Vouch::Yes), (u32::MAX, Vouch::No)] {
        let mut d = Disk::new();
        d.with(|v| v.put(&card("mesh"), "id", b"node")).unwrap();
        let r = failing(&mut d, None, fails, |v| pin(v, "mesh", 1, 5));
        assert_eq!(r.is_ok(), vouch == Vouch::Yes, "{fails} failures");
        assert_eq!(d.with(|v| v.attest("mesh", &[5; 32])).vouch, vouch);
        assert_eq!(d.with(|v| v.count_of(&card("mesh"))), Ok(1), "what it kept waits for the next install");
    }
}

#[test]
fn a_removed_app_that_runs_loses_its_access_also_when_the_purge_fails() {
    for bad in [None, Some(0)] {
        let (mut d, mut who) = (Disk::new(), running(1));
        d.with(|v| pin(v, "mesh", 1, 5)).unwrap();
        let r = failing(&mut d, bad, 0, |v| removed(&mut who, MESH, None, v, "mesh"));
        assert_eq!(r.is_err(), bad.is_some());
        assert!(who.get(0).is_none() && who.get(1).is_some());
    }
}

#[test]
fn an_instance_is_reset_at_each_launch_and_revoked_when_its_app_goes() {
    let who = Attested { publisher: [1; 8], vouch: Vouch::Yes };
    let mut i = Instances::<4>::new();
    i.set(2, Some(who));
    i.set(3, Some(who));
    i.revoke(None, |p| p == 2);
    assert!(i.get(2).is_none() && i.get(3).is_some());
    i.set(3, None);
    assert!(i.get(3).is_none() && i.get(9).is_none());
}
