extern crate std;
use super::*;
use crate::nor::{Nor, SECTOR as NOR_SECTOR};
use std::vec;

const PSK: &[u8] = b"correct horse battery";

struct Rig {
    keyram: std::vec::Vec<u8>,
    netram: std::vec::Vec<u8>,
}

fn rig() -> Rig {
    Rig { keyram: vec![0xFF; 2 * NOR_SECTOR], netram: vec![0xFF; 2 * NOR_SECTOR] }
}

fn key_of(r: &mut Rig) -> DeviceKey {
    let mut f = Nor::new(0, &mut r.keyram).unwrap();
    let mut n = 0u8;
    make_key(&mut f, &mut |k| {
        for b in k.iter_mut() {
            n = n.wrapping_add(37);
            *b = n;
        }
        true
    })
    .unwrap()
}

/// Runs `f` on a store over the rig's nets place.
fn with<T>(r: &mut Rig, f: impl FnOnce(&mut WifiStore<'_, Nor<'_>>) -> T) -> T {
    let mut flash = Nor::new(0, &mut r.netram).unwrap();
    let mut scratch = new_scratch();
    let mut s = WifiStore::new(&mut flash, &mut scratch);
    f(&mut s)
}

/// Fixes the record's CRC after a test edited its bytes: what an attacker who writes the flash can do.
fn refresh_crc(ram: &mut [u8], sector: usize) {
    let base = sector * NOR_SECTOR;
    let len = usize::from(u16::from_le_bytes([ram[base + 8], ram[base + 9]]));
    let total = HEADER + len + TAG + CRC;
    if base + total > ram.len() {
        return; // a flipped length: the record reads as not whole
    }
    let crc = crc32(0, &ram[base..base + total - CRC]);
    ram[base + total - CRC..base + total].copy_from_slice(&crc.to_le_bytes());
}

fn newest_sector(ram: &[u8]) -> usize {
    (0..2)
        .filter(|&s| le32(&ram[s * NOR_SECTOR..]) == NETS_MAGIC)
        .max_by_key(|&s| le32(&ram[s * NOR_SECTOR + 4..]))
        .unwrap()
}

#[test]
fn the_key_is_made_once_kept_and_survives_a_reload() {
    let mut r = rig();
    let k = key_of(&mut r);
    let mut f = Nor::new(0, &mut r.keyram).unwrap();
    let again = load_key(&mut f).unwrap();
    assert_eq!(k.bytes, again.bytes);
    assert_eq!(make_key(&mut f, &mut |_| false).unwrap_err(), Error::NoEntropy);
    assert_eq!(load_key(&mut f).unwrap().bytes, k.bytes, "a failed make keeps the old key");
    let mut blank = vec![0xFFu8; 2 * NOR_SECTOR];
    assert_eq!(load_key(&mut Nor::new(0, &mut blank).unwrap()).unwrap_err(), Error::NoKey);
}

#[test]
fn save_name_active_select_and_replace() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| {
        s.save(&k, b"lab", PSK).unwrap();
        s.save(&k, b"cafe", b"another pass").unwrap();
        let mut n = [0u8; SSID_MAX];
        let (mut ss, mut ps) = ([0u8; SSID_MAX], [0u8; PSK_MAX]);
        let nm = s.name(&k, 0, &mut n).unwrap().unwrap();
        assert_eq!((&n[..nm.ssid_len as usize], nm.active), (&b"lab"[..], false));
        let nm = s.name(&k, 1, &mut n).unwrap().unwrap();
        assert_eq!((&n[..nm.ssid_len as usize], nm.active), (&b"cafe"[..], true));
        assert_eq!(s.name(&k, 2, &mut n).unwrap(), None);
        let (sl, pl) = s.active(&k, &mut ss, &mut ps).unwrap().unwrap();
        assert_eq!((&ss[..sl], &ps[..pl]), (&b"cafe"[..], &b"another pass"[..]));
        // selecting lab makes it active and gives its passphrase
        let pl = s.select(&k, b"lab", &mut ps).unwrap().unwrap();
        assert_eq!(&ps[..pl], PSK);
        let (sl, _) = s.active(&k, &mut ss, &mut ps).unwrap().unwrap();
        assert_eq!(&ss[..sl], b"lab");
        assert_eq!(s.select(&k, b"nope", &mut ps).unwrap(), None);
        // a second save of lab replaces its passphrase and keeps two networks
        s.save(&k, b"lab", b"a newer password").unwrap();
        let pl = s.select(&k, b"lab", &mut ps).unwrap().unwrap();
        assert_eq!(&ps[..pl], b"a newer password");
        assert!(s.name(&k, 2, &mut n).unwrap().is_none());
        s.deactivate(&k).unwrap();
        assert_eq!(s.active(&k, &mut ss, &mut ps).unwrap(), None);
    });
}

#[test]
fn a_sixth_network_is_refused_when_four_are_saved() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| {
        for n in [&b"a"[..], b"b", b"c", b"d"] {
            s.save(&k, n, PSK).unwrap();
        }
        assert_eq!(s.save(&k, b"e", PSK), Err(Error::Full));
        s.save(&k, b"b", b"replaced pass").unwrap(); // a known name is a replace, not a new one
        assert_eq!(s.forget(&k, b"a"), Ok(true));
        s.save(&k, b"e", PSK).unwrap();
    });
}

#[test]
fn the_flash_never_holds_the_passphrase_or_the_ssid_in_the_clear() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| s.save(&k, b"lab-network", PSK).unwrap());
    for pat in [PSK, b"lab-network"] {
        assert!(!r.netram.windows(pat.len()).any(|w| w == pat));
        assert!(!r.keyram.windows(pat.len()).any(|w| w == pat));
    }
}

#[test]
fn a_flipped_bit_anywhere_in_the_record_does_not_open() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| s.save(&k, b"lab", PSK).unwrap());
    let sector = newest_sector(&r.netram);
    let len = usize::from(u16::from_le_bytes([r.netram[sector * NOR_SECTOR + 8], r.netram[sector * NOR_SECTOR + 9]]));
    let total = HEADER + len + TAG + CRC;
    for byte in 0..total - CRC {
        for bit in 0..8 {
            let mut m = rig();
            m.netram = r.netram.clone();
            m.netram[sector * NOR_SECTOR + byte] ^= 1 << bit;
            // with the CRC left alone the record is not valid; with the CRC refreshed (a writer of the flash) the AEAD refuses
            let mut copy = m.netram.clone();
            let mut n = [0u8; SSID_MAX];
            let plain = with(&mut m, |s| s.name(&k, 0, &mut n));
            // a flipped magic reads as no record at all (an empty list); anything else is a failed record: never the content
            assert!(plain.is_err() || (byte < 4 && plain == Ok(None)), "byte {byte} bit {bit} (crc)");
            refresh_crc(&mut copy, sector);
            m.netram = copy;
            let forged = with(&mut m, |s| s.name(&k, 0, &mut n));
            assert!(
                forged.is_err() || byte >= HEADER + len + TAG || (byte < 4 && forged == Ok(None)),
                "byte {byte} bit {bit} (aead)"
            );
        }
    }
}

#[test]
fn a_wiped_key_and_another_key_refuse() {
    let mut r = rig();
    let mut k = key_of(&mut r);
    with(&mut r, |s| s.save(&k, b"lab", PSK).unwrap());
    let mut other = DeviceKey { bytes: [7; 32], live: true };
    let mut n = [0u8; SSID_MAX];
    assert_eq!(with(&mut r, |s| s.name(&other, 0, &mut n)).unwrap_err(), Error::Corrupt);
    other.wipe();
    k.wipe();
    assert_eq!(k.bytes, [0; 32]);
    for key in [&k, &other] {
        assert_eq!(with(&mut r, |s| s.name(key, 0, &mut n)).unwrap_err(), Error::NoKey);
        assert_eq!(with(&mut r, |s| s.save(key, b"x", PSK)).unwrap_err(), Error::NoKey);
        assert_eq!(with(&mut r, |s| s.forget(key, b"lab")).unwrap_err(), Error::NoKey);
    }
}

#[test]
fn forget_leaves_nothing_of_the_network_in_either_sector() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| {
        s.save(&k, b"lab", PSK).unwrap();
        s.save(&k, b"cafe", PSK).unwrap();
    });
    let before = r.netram.clone();
    assert_eq!(with(&mut r, |s| s.forget(&k, b"lab")), Ok(true));
    assert_eq!(with(&mut r, |s| s.forget(&k, b"lab")), Ok(false));
    // the previous record (which held lab) is gone: exactly one sector holds a record, and it is not the old bytes
    let live = (0..2).filter(|&s| le32(&r.netram[s * NOR_SECTOR..]) == NETS_MAGIC).count();
    assert_eq!(live, 1);
    for s in 0..2 {
        assert!(
            !before[s * NOR_SECTOR..].starts_with(&r.netram[s * NOR_SECTOR..s * NOR_SECTOR + 32])
                || le32(&r.netram[s * NOR_SECTOR..]) != NETS_MAGIC
                || r.netram[s * NOR_SECTOR..] != before[s * NOR_SECTOR..]
        );
    }
    let mut n = [0u8; SSID_MAX];
    let nm = with(&mut r, |s| s.name(&k, 0, &mut n)).unwrap().unwrap();
    assert_eq!(&n[..nm.ssid_len as usize], b"cafe");
    assert_eq!(with(&mut r, |s| s.name(&k, 1, &mut n)).unwrap(), None);
    // the last forget leaves an empty list, still one record
    assert_eq!(with(&mut r, |s| s.forget(&k, b"cafe")), Ok(true));
    assert_eq!(with(&mut r, |s| s.name(&k, 0, &mut n)).unwrap(), None);
}

#[test]
fn a_cut_after_the_new_record_and_before_the_old_erase_reads_the_new_list() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| s.save(&k, b"lab", PSK).unwrap());
    let old = r.netram.clone();
    with(&mut r, |s| s.save(&k, b"cafe", PSK).unwrap());
    // put the old record back beside the new one, as if the cut came before its erase
    let older = 1 - newest_sector(&r.netram);
    r.netram[older * NOR_SECTOR..(older + 1) * NOR_SECTOR]
        .copy_from_slice(&old[older * NOR_SECTOR..(older + 1) * NOR_SECTOR]);
    let mut n = [0u8; SSID_MAX];
    assert!(with(&mut r, |s| s.name(&k, 1, &mut n)).unwrap().is_some(), "the newer seq wins");
}

#[test]
fn bad_credentials_are_refused_and_nothing_is_written() {
    let mut r = rig();
    let k = key_of(&mut r);
    assert_eq!(with(&mut r, |s| s.save(&k, b"", PSK)), Err(Error::BadCreds));
    assert_eq!(with(&mut r, |s| s.save(&k, b"lab", b"short")), Err(Error::BadCreds));
    assert!(r.netram.iter().all(|&b| b == 0xFF));
}

#[test]
fn the_scratch_is_wiped_after_every_operation() {
    let mut r = rig();
    let k = key_of(&mut r);
    let mut flash = Nor::new(0, &mut r.netram).unwrap();
    let mut scratch = new_scratch();
    {
        let mut s = WifiStore::new(&mut flash, &mut scratch);
        s.save(&k, b"lab", PSK).unwrap();
        let mut ps = [0u8; PSK_MAX];
        s.select(&k, b"lab", &mut ps).unwrap();
    }
    assert!(scratch.iter().all(|&b| b == 0));
}

#[test]
fn a_corrupt_list_is_reported_and_erase_all_starts_over() {
    let mut r = rig();
    let k = key_of(&mut r);
    with(&mut r, |s| s.save(&k, b"lab", PSK).unwrap());
    let sector = newest_sector(&r.netram);
    r.netram[sector * NOR_SECTOR + 20] ^= 1;
    let mut n = [0u8; SSID_MAX];
    assert_eq!(with(&mut r, |s| s.name(&k, 0, &mut n)).unwrap_err(), Error::Corrupt);
    with(&mut r, |s| s.erase_all()).unwrap();
    assert_eq!(with(&mut r, |s| s.name(&k, 0, &mut n)).unwrap(), None);
    with(&mut r, |s| s.save(&k, b"lab", PSK)).unwrap();
}

#[test]
fn the_key_conditioner_refuses_a_missing_or_stuck_source_and_depends_on_every_word() {
    let mut n = 0u32;
    let a = key_from_words(&mut || {
        n += 1;
        Some(n.wrapping_mul(2_654_435_761))
    })
    .unwrap();
    let mut m = 0u32;
    let b = key_from_words(&mut || {
        m += 1;
        Some(if m == 200 { 7 } else { m.wrapping_mul(2_654_435_761) })
    })
    .unwrap();
    assert_ne!(a, b, "one different word changes the key");
    assert_eq!(key_from_words(&mut || Some(5)), None, "a stuck source");
    let mut k = 0;
    assert_eq!(
        key_from_words(&mut || {
            k += 1;
            (k < 100).then_some(k)
        }),
        None,
        "a source that stops"
    );
}
