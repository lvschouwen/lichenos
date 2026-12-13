use super::*;
use crate::nor::{Nor, SECTOR as NOR_SECTOR};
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
    for i in 0..WriteBudget::BURST {
        refused += usize::from(d.with(|v| v.put(&id, "id", &[i])) == Err(err::EAGAIN));
    }
    assert_eq!(refused, 2);
    d.now_ms = WriteBudget::REFILL_MS;
    assert_eq!(d.with(|v| v.put(&id, "id", b"later")), Ok(()));
    assert_eq!(d.with(|v| v.put(&id, "id", b"again")), Err(err::EAGAIN));
}
