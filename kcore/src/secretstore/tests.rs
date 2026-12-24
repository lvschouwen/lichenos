extern crate std;
use super::*;
use crate::nor::{Nor, SECTOR as NOR_SECTOR};
use crate::settings::{Error as FlashError, Flash};
use crate::wifistore::{make_key, new_scratch};
use std::vec;
use std::vec::Vec;

fn key() -> DeviceKey {
    let mut ram = vec![0xFFu8; 2 * NOR_SECTOR];
    make_key(&mut Nor::new(0, &mut ram).unwrap(), &mut |k| {
        for (i, b) in k.iter_mut().enumerate() {
            *b = i as u8 ^ 0x5A;
        }
        true
    })
    .unwrap()
}

fn app(n: &str, p: u8) -> AppId {
    AppId::new(n, [p; 8]).unwrap()
}

fn flash() -> Vec<u8> {
    vec![0xFF; 2 * NOR_SECTOR]
}

fn with<T>(ram: &mut [u8], f: impl FnOnce(&mut SecretStore<'_, Nor<'_>>) -> T) -> T {
    let mut flash = Nor::new(0, ram).unwrap();
    let mut scratch = new_scratch();
    let mut s = SecretStore::new(&mut flash, &mut scratch, SECRETS_DOMAIN).unwrap();
    f(&mut s)
}

fn get(s: &mut SecretStore<'_, Nor<'_>>, k: &DeviceKey, a: &AppId, name: &str) -> Option<Vec<u8>> {
    let mut out = [0u8; VALUE_MAX];
    s.get(k, a, name.as_bytes(), &mut out).unwrap().map(|n| out[..n].to_vec())
}

#[test]
fn a_secret_survives_a_reload_and_only_its_owner_sees_it() {
    let k = key();
    let mut ram = flash();
    let (a, b, other_pub) = (app("mesh", 1), app("sshterm", 1), app("mesh", 2));
    with(&mut ram, |s| {
        s.put(&k, &a, b"identity", b"private key bytes").unwrap();
        s.put(&k, &a, b"channel", b"second").unwrap();
        s.put(&k, &b, b"identity", b"other app's").unwrap();
    });
    with(&mut ram, |s| {
        assert_eq!(get(s, &k, &a, "identity").unwrap(), b"private key bytes");
        assert_eq!(get(s, &k, &b, "identity").unwrap(), b"other app's");
        assert_eq!(get(s, &k, &other_pub, "identity"), None, "the same name under another publisher is another app");
        assert_eq!(get(s, &k, &b, "channel"), None);
        assert_eq!((s.count_of(&k, &a).unwrap(), s.count_of(&k, &b).unwrap()), (2, 1));
    });
}

#[test]
fn replace_delete_and_purge_leave_no_earlier_copy() {
    let k = key();
    let mut ram = flash();
    let a = app("mesh", 1);
    let b = app("sshterm", 1);
    with(&mut ram, |s| {
        s.put(&k, &a, b"id", b"old-value").unwrap();
        s.put(&k, &a, b"id", b"new-value").unwrap();
        s.put(&k, &a, b"ch", b"channel").unwrap();
        s.put(&k, &b, b"tok", b"keep me").unwrap();
        assert_eq!(get(s, &k, &a, "id").unwrap(), b"new-value");
        assert_eq!(s.delete(&k, &a, b"ch"), Ok(true));
        assert_eq!(s.delete(&k, &a, b"ch"), Ok(false));
        assert_eq!(s.delete(&k, &b, b"id"), Ok(false), "another app cannot delete it");
        assert_eq!(s.purge_where(&k, &Owners::all("mesh")), Ok(1));
        assert_eq!(s.purge_where(&k, &Owners::all("mesh")), Ok(0));
        assert_eq!(get(s, &k, &a, "id"), None);
        assert_eq!(get(s, &k, &b, "tok").unwrap(), b"keep me");
    });
    // exactly one sector holds a header: the earlier contents are erased
    assert_eq!((0..2).filter(|&s| le32(&ram[s * NOR_SECTOR..]) == MAGIC).count(), 1);
}

#[test]
fn nothing_of_a_secret_or_its_names_is_in_the_clear() {
    let k = key();
    let mut ram = flash();
    with(&mut ram, |s| s.put(&k, &app("mesh-app", 7), b"node-identity", b"very private bytes").unwrap());
    for pat in [&b"mesh-app"[..], b"node-identity", b"very private bytes"] {
        assert!(!ram.windows(pat.len()).any(|w| w == pat), "{pat:?}");
    }
}

#[test]
fn a_flipped_bit_loses_the_entry_and_never_gives_a_wrong_one() {
    let k = key();
    let mut ram = flash();
    let a = app("mesh", 1);
    with(&mut ram, |s| s.put(&k, &a, b"id", b"value").unwrap());
    let sector = (0..2).find(|&s| le32(&ram[s * NOR_SECTOR..]) == MAGIC).unwrap();
    for byte in [HEADER, HEADER + 4, HEADER + AAD + 3, HEADER + SLOT - 8] {
        let mut m = ram.clone();
        m[sector * NOR_SECTOR + byte] ^= 1;
        // with the CRC recomputed the AEAD still refuses
        let base = sector * NOR_SECTOR + HEADER;
        let crc = crc32(0, &m[base..base + SLOT - CRC]);
        let mut forged = m.clone();
        forged[base + SLOT - CRC..base + SLOT].copy_from_slice(&crc.to_le_bytes());
        for img in [&mut m, &mut forged] {
            assert_eq!(with(img, |s| get(s, &k, &a, "id")), None, "byte {byte}");
        }
    }
}

#[test]
fn a_wiped_key_refuses_and_nothing_is_written() {
    let mut k = key();
    k.wipe();
    let mut ram = flash();
    let a = app("mesh", 1);
    let mut out = [0u8; VALUE_MAX];
    with(&mut ram, |s| {
        assert_eq!(s.put(&k, &a, b"id", b"v"), Err(Error::NoKey));
        assert_eq!(s.get(&k, &a, b"id", &mut out), Err(Error::NoKey));
        assert_eq!(s.delete(&k, &a, b"id"), Err(Error::NoKey));
    });
    assert!(ram.iter().all(|&b| b == 0xFF));
}

#[test]
fn an_app_and_the_store_have_limits() {
    let k = key();
    let mut ram = flash();
    with(&mut ram, |s| {
        for i in 0..PER_APP_MAX {
            s.put(&k, &app("a", 1), &[b'k', i as u8], b"v").unwrap();
        }
        assert_eq!(s.put(&k, &app("a", 1), b"one more", b"v"), Err(Error::Full), "the app's quota");
        s.put(&k, &app("a", 1), &[b'k', 0], b"replace is fine").unwrap();
        for i in 0..SLOTS - PER_APP_MAX {
            s.put(&k, &app("b", 1), &[b'k', i as u8], b"v").unwrap();
        }
        assert_eq!(s.put(&k, &app("c", 1), b"x", b"v"), Err(Error::Full), "the store");
        assert_eq!(s.put(&k, &app("c", 1), b"", b"v"), Err(Error::BadCreds));
        assert_eq!(s.put(&k, &app("c", 1), b"x", &[0; VALUE_MAX + 1]), Err(Error::BadCreds));
    });
}

#[test]
fn a_cut_before_the_old_sector_is_erased_reads_the_new_content() {
    let k = key();
    let mut ram = flash();
    let a = app("mesh", 1);
    with(&mut ram, |s| s.put(&k, &a, b"id", b"one").unwrap());
    let before = ram.clone();
    with(&mut ram, |s| s.put(&k, &a, b"id", b"two").unwrap());
    let old = (0..2).find(|&s| le32(&before[s * NOR_SECTOR..]) == MAGIC).unwrap();
    ram[old * NOR_SECTOR..(old + 1) * NOR_SECTOR].copy_from_slice(&before[old * NOR_SECTOR..(old + 1) * NOR_SECTOR]);
    assert_eq!(with(&mut ram, |s| get(s, &k, &a, "id")).unwrap(), b"two", "the higher seq wins");
}

#[test]
fn the_scratch_is_wiped_after_use() {
    let k = key();
    let mut ram = flash();
    let mut flash_dev = Nor::new(0, &mut ram).unwrap();
    let mut scratch = new_scratch();
    {
        let mut s = SecretStore::new(&mut flash_dev, &mut scratch, SECRETS_DOMAIN).unwrap();
        s.put(&k, &app("mesh", 1), b"id", b"value").unwrap();
        let mut out = [0u8; VALUE_MAX];
        s.get(&k, &app("mesh", 1), b"id", &mut out).unwrap();
    }
    assert!(scratch.iter().all(|&b| b == 0));
}

#[test]
fn a_counter_left_by_a_cut_write_is_never_used_again() {
    let k = key();
    let mut ram = flash();
    let a = app("mesh", 1);
    with(&mut ram, |s| s.put(&k, &a, b"id", b"one").unwrap());
    let good = ram.clone();
    with(&mut ram, |s| s.put(&k, &a, b"id", b"two").unwrap());
    // the cut: the second write's slot is in the other sector, its header never landed, the old sector still stands
    let new = (0..2).find(|&s| le32(&ram[s * NOR_SECTOR..]) == MAGIC).unwrap();
    let cut_counter = le32(&ram[new * NOR_SECTOR + HEADER..]);
    ram[new * NOR_SECTOR..new * NOR_SECTOR + HEADER].fill(0xFF);
    let old = 1 - new;
    ram[old * NOR_SECTOR..(old + 1) * NOR_SECTOR].copy_from_slice(&good[old * NOR_SECTOR..(old + 1) * NOR_SECTOR]);
    with(&mut ram, |s| {
        let act = s.active().unwrap();
        assert!(s.next_counter(act).unwrap() > cut_counter);
    });
}

/// Flash that loses power after `left` erases and programs, and keeps every sealed slot it was ever given.
struct Cut<'a> {
    nor: Nor<'a>,
    left: usize,
    sealed: &'a mut Vec<Vec<u8>>,
}

impl Flash for Cut<'_> {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        Flash::read(&mut self.nor, offset, buf)
    }
    fn erase(&mut self, offset: u32) -> Result<(), FlashError> {
        self.left = self.left.checked_sub(1).ok_or(FlashError::Flash)?;
        Flash::erase(&mut self.nor, offset)
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        self.left = self.left.checked_sub(1).ok_or(FlashError::Flash)?;
        if data.len() == SLOT && data[7] == USED {
            self.sealed.push(data.to_vec());
        }
        Flash::program(&mut self.nor, offset, data)
    }
}

fn cut_after(ram: &mut [u8], left: usize, sealed: &mut Vec<Vec<u8>>, f: impl FnOnce(&mut SecretStore<'_, Cut<'_>>)) {
    let mut flash = Cut { nor: Nor::new(0, ram).unwrap(), left, sealed };
    let mut scratch = new_scratch();
    f(&mut SecretStore::new(&mut flash, &mut scratch, SECRETS_DOMAIN).unwrap());
}

#[test]
fn no_counter_seals_two_different_slots_however_the_writes_are_cut() {
    let (k, a) = (key(), app("mesh", 1));
    // a first store (no header yet) and one with content; a put cut anywhere, then a delete cut anywhere, then a put
    for first in [false, true] {
        for cut_put in 0..8 {
            for cut_delete in 0..8 {
                let (mut ram, mut sealed) = (flash(), Vec::new());
                if first {
                    cut_after(&mut ram, usize::MAX, &mut sealed, |s| s.put(&k, &a, b"keep", b"0").unwrap());
                }
                cut_after(&mut ram, cut_put, &mut sealed, |s| {
                    let _ = s.put(&k, &a, b"id", b"one");
                });
                cut_after(&mut ram, cut_delete, &mut sealed, |s| {
                    let _ = s.delete(&k, &a, b"keep");
                });
                cut_after(&mut ram, usize::MAX, &mut sealed, |s| s.put(&k, &a, b"id", b"two").unwrap());
                for x in &sealed {
                    for y in &sealed {
                        assert!(le32(x) != le32(y) || x == y, "first {first} cuts {cut_put} {cut_delete}");
                    }
                }
            }
        }
    }
}
