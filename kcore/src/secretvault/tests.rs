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

#[test]
fn only_the_pinned_image_is_attested() {
    let mut d = Disk::new();
    // a hand-placed app, nothing installed: session only, named by its own hash
    let a = d.with(|v| v.attest("mesh", &[4; 32]));
    assert!(!a.attested && a.publisher == [4; 8]);
    d.with(|v| v.pin("mesh", [1; 8], &[5; 32])).unwrap();
    let a = d.with(|v| v.attest("mesh", &[5; 32]));
    assert!(a.attested && a.publisher == [1; 8]);
    // a swapped ELF, or the pinned one under another name, is not the publisher
    for (name, sha) in [("mesh", [6; 32]), ("mesh2", [5; 32])] {
        let a = d.with(|v| v.attest(name, &sha));
        assert!(!a.attested && a.publisher != [1; 8]);
    }
    d.with(|v| v.unpin("mesh")).unwrap();
    assert!(!d.with(|v| v.attest("mesh", &[5; 32])).attested);
}

#[test]
fn an_update_keeps_the_secrets_and_a_new_publisher_purges_them() {
    let mut d = Disk::new();
    d.with(|v| v.pin("mesh", [1; 8], &[5; 32])).unwrap();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.with(|v| v.put(&id, "id", b"node")).unwrap();
    d.with(|v| v.pin("mesh", [1; 8], &[6; 32])).unwrap();
    let mut out = [0u8; 16];
    assert_eq!(d.with(|v| v.get(&id, "id", &mut out)), Ok(Some(4)));
    d.with(|v| v.pin("mesh", [2; 8], &[7; 32])).unwrap();
    assert_eq!(d.with(|v| v.get(&id, "id", &mut out)), Ok(None));
    assert!(d.with(|v| v.attest("mesh", &[7; 32])).attested);
}

#[test]
fn a_lost_key_starts_both_stores_over_and_no_entropy_keeps_nothing() {
    let mut d = Disk::new();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.entropy = false;
    assert_eq!(d.with(|v| v.put(&id, "id", b"node")), Err(err::EIO));
    assert!(d.places[0].iter().all(|&b| b == 0xFF));
    d.entropy = true;
    d.with(|v| v.pin("mesh", [1; 8], &[5; 32])).unwrap();
    d.with(|v| v.put(&id, "id", b"node")).unwrap();
    d.places[1].fill(0xFF);
    let mut out = [0u8; 16];
    assert_eq!(d.with(|v| v.get(&id, "id", &mut out)), Ok(None));
    d.with(|v| v.put(&id, "other", b"x")).unwrap();
    assert_eq!(d.with(|v| v.count_of(&id)), Ok(1));
    assert!(!d.with(|v| v.attest("mesh", &[5; 32])).attested, "reinstall pins again");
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
    d.with(|v| v.pin("mesh", [1; 8], &[5; 32])).unwrap();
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

/// A key place whose reads of one sector fail.
struct Flaky<'a> {
    nor: Nor<'a>,
    bad: Option<u32>,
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
        Flash::program(&mut self.nor, offset, data)
    }
}

#[test]
fn a_key_that_cannot_be_read_is_an_error_and_destroys_nothing() {
    let mut d = Disk::new();
    let id = AppId::new("mesh", [1; 8]).unwrap();
    d.with(|v| v.pin("mesh", [1; 8], &[5; 32])).unwrap();
    d.with(|v| v.put(&id, "id", b"node")).unwrap();
    let before = d.places.clone();
    for bad in [0, 1] {
        let [a, b, c] = &mut d.places;
        let flaky = |ram, bad| Flaky { nor: Nor::new(0, ram).unwrap(), bad };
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
        assert_eq!(v.pin("mesh", [1; 8], &[6; 32]), Err(err::EIO));
        assert!(!v.attest("mesh", &[5; 32]).attested);
        assert_eq!(d.places, before);
    }
}

#[test]
fn an_instance_is_reset_at_each_launch_and_revoked_when_its_app_goes() {
    let who = Attested { publisher: [1; 8], attested: true };
    let mut i = Instances::<4>::new();
    i.set(2, Some(who));
    i.set(3, Some(who));
    i.revoke(|p| p == 2);
    assert!(i.get(2).is_none() && i.get(3).is_some());
    i.set(3, None);
    assert!(i.get(3).is_none() && i.get(9).is_none());
}
