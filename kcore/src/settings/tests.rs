extern crate std;
use super::*;
use std::collections::BTreeMap;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

const WINDOW: usize = 2 * SECTOR_BYTES;

fn get(s: &Settings, f: &mut impl Flash, key: &str) -> Option<Vec<u8>> {
    let mut out = [0u8; VALUE_MAX];
    s.get(f, key, &mut out).unwrap().map(|n| out[..n].to_vec())
}

fn reopen(ram: &mut [u8]) -> (Settings, Nor<'_>) {
    let mut f = Nor::new(0, ram).unwrap();
    (Settings::open(&mut f).unwrap(), f)
}

#[test]
fn erased_flash_is_an_empty_store_and_a_set_survives_a_reopen() {
    let mut ram = vec![0xFFu8; WINDOW];
    let (mut s, mut f) = reopen(&mut ram);
    assert!(s.is_empty());
    assert_eq!(get(&s, &mut f, "display.brightness"), None);
    s.set(&mut f, "display.brightness", b"80").unwrap();
    assert_eq!(get(&s, &mut f, "display.brightness"), Some(b"80".to_vec()));
    let (s, mut f) = reopen(&mut ram);
    assert_eq!(get(&s, &mut f, "display.brightness"), Some(b"80".to_vec()));
}

#[test]
fn foreign_bytes_in_both_sectors_read_as_empty_and_the_first_set_takes_over() {
    let mut ram: Vec<u8> = (0..WINDOW).map(|i| (i * 7 + 3) as u8).collect();
    ram[..4].copy_from_slice(&MAGIC.to_le_bytes()); // a magic without a valid CRC is still foreign
    let (mut s, mut f) = reopen(&mut ram);
    assert!(s.is_empty());
    s.set(&mut f, "ui.theme", b"dark").unwrap();
    s.set(&mut f, "ui.theme", b"light").unwrap();
    let (s, mut f) = reopen(&mut ram);
    assert_eq!(get(&s, &mut f, "ui.theme"), Some(b"light".to_vec()));
}

#[test]
fn damage_in_the_magic_itself_is_no_fresh_badge() {
    // #955: a store that never compacted has the magic in one sector only
    let mut ram = vec![0xFF; 2 * SECTOR as usize];
    {
        let (mut s, mut f) = reopen(&mut ram);
        s.set(&mut f, "radio.airplane", b"1").unwrap();
    }
    for bit in 0..32 {
        let mut hurt = ram.clone();
        hurt[bit / 8] ^= 1 << (bit % 8);
        let (mut s, mut f) = reopen(&mut hurt);
        assert!(s.damaged() && s.is_empty(), "bit {bit}");
        s.set(&mut f, "radio.airplane", b"0").unwrap();
        let (s, mut f) = reopen(&mut hurt);
        assert_eq!((s.damaged(), get(&s, &mut f, "radio.airplane")), (false, Some(b"0".to_vec())), "bit {bit}");
    }
    // the very first SET, cut before its header: nothing was ever in force, so nothing is lost
    let mut first = ram.clone();
    first[..HEADER as usize].fill(0xFF);
    assert!(!reopen(&mut first).0.damaged());
}

#[test]
fn many_updates_compact_and_every_key_keeps_its_last_value() {
    let mut ram = vec![0xFFu8; WINDOW];
    let mut want = BTreeMap::new();
    for round in 0..400u32 {
        let key = ["a.one", "b.two", "c.three", "net.wifi.psk"][round as usize % 4];
        let value: Vec<u8> = (0..(round % 150) as u8 + 1).map(|b| b ^ round as u8).collect();
        let (mut s, mut f) = reopen(&mut ram);
        s.set(&mut f, key, &value).unwrap();
        want.insert(key, value);
        for (k, v) in &want {
            assert_eq!(get(&s, &mut f, k).as_ref(), Some(v), "round {round} {k}");
        }
    }
    let (s, mut f) = reopen(&mut ram);
    assert_eq!(s.len(), 4);
    for (k, v) in &want {
        assert_eq!(get(&s, &mut f, k).as_ref(), Some(v));
    }
}

#[test]
fn an_empty_value_deletes_and_the_delete_survives_compaction() {
    let mut ram = vec![0xFFu8; WINDOW];
    let (mut s, mut f) = reopen(&mut ram);
    s.set(&mut f, "x.gone", b"1").unwrap();
    s.set(&mut f, "x.kept", b"2").unwrap();
    s.set(&mut f, "x.gone", b"").unwrap();
    assert_eq!(get(&s, &mut f, "x.gone"), None);
    for i in 0..60u8 {
        s.set(&mut f, "x.filler", &[i; 120]).unwrap();
    }
    let (s, mut f) = reopen(&mut ram);
    assert_eq!((get(&s, &mut f, "x.gone"), get(&s, &mut f, "x.kept")), (None, Some(b"2".to_vec())));
    assert_eq!(s.len(), 2);
}

#[test]
fn a_set_that_changes_nothing_writes_nothing() {
    let mut ram = vec![0xFFu8; WINDOW];
    let (mut s, mut f) = reopen(&mut ram);
    s.set(&mut f, "a.b", b"v").unwrap();
    let end = s.end;
    s.set(&mut f, "a.b", b"v").unwrap();
    s.set(&mut f, "never.set", b"").unwrap();
    assert_eq!(s.end, end);
}

#[test]
fn refusals_leave_the_store_as_it_was() {
    let mut ram = vec![0xFFu8; WINDOW];
    let (mut s, mut f) = reopen(&mut ram);
    for bad in ["", "Upper.case", "sp ace", "k/slash", &"k".repeat(KEY_MAX + 1)] {
        assert_eq!(s.set(&mut f, bad, b"1"), Err(Error::BadKey), "{bad:?}");
    }
    assert_eq!(s.set(&mut f, "a.b", &[0; VALUE_MAX + 1]), Err(Error::TooLong));
    // KEYS live keys, then one more is NoSpace (the values are small, so it is the index that is full)
    for i in 0..KEYS {
        s.set(&mut f, &std::format!("k.{i}"), b"v").unwrap();
    }
    assert_eq!(s.set(&mut f, "k.extra", b"v"), Err(Error::NoSpace));
    s.set(&mut f, "k.0", b"changed").unwrap();
    assert!(!s.is_empty() && s.len() == KEYS);
}

#[test]
fn a_live_set_larger_than_a_sector_is_nospace_and_keeps_the_old_values() {
    let mut ram = vec![0xFFu8; WINDOW];
    let (mut s, mut f) = reopen(&mut ram);
    let mut stored = Vec::new();
    for i in 0..KEYS {
        let key = std::format!("big.{i:02}");
        match s.set(&mut f, &key, &[i as u8; VALUE_MAX]) {
            Ok(()) => stored.push(key),
            Err(e) => {
                assert_eq!(e, Error::NoSpace);
                break;
            }
        }
    }
    assert!(stored.len() < KEYS && stored.len() >= 19, "about 20 records of 198 bytes fit: {}", stored.len());
    let (s, mut f) = reopen(&mut ram);
    assert_eq!(s.len(), stored.len());
    for (i, k) in stored.iter().enumerate() {
        assert_eq!(get(&s, &mut f, k), Some(vec![i as u8; VALUE_MAX]));
    }
}

#[test]
fn a_record_whose_crc_fails_ends_the_log_and_the_next_set_compacts_past_it() {
    let mut ram = vec![0xFFu8; WINDOW];
    {
        let (mut s, mut f) = reopen(&mut ram);
        s.set(&mut f, "a.a", b"1").unwrap();
        s.set(&mut f, "a.b", b"2").unwrap();
    }
    // corrupt a.b's value byte in sector 0 (the active one): a.b is lost, a.a stays, the tail is dirty
    let at = HEADER as usize + (2 + 3 + 1 + 4) + 2 + 3;
    ram[at] &= 0x0F;
    let (mut s, mut f) = reopen(&mut ram);
    assert_eq!((get(&s, &mut f, "a.a"), get(&s, &mut f, "a.b")), (Some(b"1".to_vec()), None));
    assert!(!s.clean);
    s.set(&mut f, "a.c", b"3").unwrap();
    assert_eq!(s.active, Some(1), "compacted into the other sector");
    let (s, mut f) = reopen(&mut ram);
    assert_eq!((get(&s, &mut f, "a.a"), get(&s, &mut f, "a.c")), (Some(b"1".to_vec()), Some(b"3".to_vec())));
}

/// A flash that loses power after `budget` steps. A step is one erase or one `GRANULE` bytes of a program. The step
/// the power fails in is torn: an erase leaves half its sector erased and half as it was; a program writes half its
/// granule (the first half, or with `tail_first` the second, as a page program can leave either). Every operation
/// after the cut fails.
struct Cut<'a> {
    nor: Nor<'a>,
    budget: usize,
    steps: usize,
    tail_first: bool,
}

const GRANULE: usize = 16;

impl Cut<'_> {
    fn step(&mut self) -> Result<bool, Error> {
        if self.steps > self.budget {
            return Err(Error::Flash);
        }
        self.steps += 1;
        Ok(self.steps > self.budget)
    }
}

impl Flash for Cut<'_> {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Error> {
        if self.steps > self.budget {
            return Err(Error::Flash);
        }
        Flash::read(&mut self.nor, offset, buf)
    }
    fn erase(&mut self, offset: u32) -> Result<(), Error> {
        if self.step()? {
            let half = [0xFFu8; SECTOR_BYTES / 2];
            let at = if self.tail_first { offset + SECTOR / 2 } else { offset };
            self.nor.load(at, &half).map_err(|_| Error::Flash)?;
            return Err(Error::Flash);
        }
        Flash::erase(&mut self.nor, offset)
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), Error> {
        for (i, g) in data.chunks(GRANULE).enumerate() {
            let at = offset + (i * GRANULE) as u32;
            if self.step()? {
                let h = g.len() / 2;
                let (o, part) = if self.tail_first { (at + h as u32, &g[h..]) } else { (at, &g[..h]) };
                Flash::program(&mut self.nor, o, part)?;
                return Err(Error::Flash);
            }
            Flash::program(&mut self.nor, at, g)?;
        }
        Ok(())
    }
}

/// The SETs the cut test runs: four keys, values long enough that the run compacts several times, deletes included.
fn script() -> Vec<(String, Vec<u8>)> {
    (0..70u32)
        .map(|i| {
            let key = ["s.one", "s.two", "net.wifi.psk", "ui.theme"][i as usize % 4].to_string();
            let value = if i % 11 == 10 { Vec::new() } else { vec![i as u8; 40 + (i as usize * 13) % 110] };
            (key, value)
        })
        .collect()
}

/// Run `script` from `start` with the power failing after `budget` steps: the committed map and the SET in flight.
type CutRun = (BTreeMap<String, Vec<u8>>, Option<(String, Vec<u8>)>, bool);

fn run_cut(ram: &mut [u8], budget: usize, tail_first: bool) -> CutRun {
    let mut f = Cut { nor: Nor::new(0, ram).unwrap(), budget, steps: 0, tail_first };
    let mut committed = BTreeMap::new();
    let Ok(mut s) = Settings::open(&mut f) else { return (committed, None, false) };
    for (k, v) in script() {
        match s.set(&mut f, &k, &v) {
            Ok(()) => {
                committed.insert(k, v);
            }
            Err(_) => return (committed, Some((k, v)), false),
        }
    }
    (committed, None, true)
}

/// #955: the only header is damaged, and the power fails while the next SET makes a new store. Until that one stands, the
/// flash still reads as damaged (and so as airplane mode), never as a badge without settings.
#[test]
fn a_cut_during_the_repair_of_a_damaged_store_still_reads_as_damaged() {
    let mut cuts = 0;
    for (sector, byte, tail_first) in [0, 1]
        .into_iter()
        .flat_map(|s| [0, 5, 13].into_iter().flat_map(move |b| [false, true].into_iter().map(move |t| (s, b, t))))
    {
        let mut hurt = vec![0xFF; WINDOW];
        {
            let (mut s, mut f) = reopen(&mut hurt);
            s.set(&mut f, "radio.airplane", b"1").unwrap();
        }
        hurt.rotate_right(sector * SECTOR_BYTES);
        hurt[sector * SECTOR_BYTES + byte] ^= 0x10;
        for budget in 0.. {
            let mut ram = hurt.clone();
            let done = {
                let mut f = Cut { nor: Nor::new(0, &mut ram).unwrap(), budget, steps: 0, tail_first };
                let mut s = Settings::open(&mut f).unwrap();
                assert!(s.damaged(), "sector {sector} byte {byte}");
                s.set(&mut f, "ui.theme", b"2").is_ok()
            };
            let (s, mut f) = reopen(&mut ram);
            let new = get(&s, &mut f, "ui.theme").is_some();
            assert!(s.damaged() || new, "sector {sector} byte {byte} tail {tail_first} budget {budget}: a fresh badge");
            cuts += 1;
            if done {
                assert!(new && !s.damaged());
                break;
            }
        }
    }
    assert!(cuts > 40, "fewer cuts than expected: {cuts}");
}

fn foreign() -> Vec<u8> {
    (0..WINDOW).map(|i| (i * 31 + 5) as u8).collect()
}

/// #757 done-when: a power cut at every step of every write, then a reopen reads each key's last committed value (or
/// the interrupted SET's), and the store takes further SETs that survive another reopen.
#[test]
fn a_power_cut_at_every_step_keeps_the_last_committed_value() {
    let mut total = 0;
    for tail_first in [false, true] {
        let mut budget = 0;
        loop {
            let mut ram = foreign();
            let (committed, in_flight, finished) = run_cut(&mut ram, budget, tail_first);
            let (mut s, mut f) = reopen(&mut ram);
            let mut now = BTreeMap::new();
            for k in ["s.one", "s.two", "net.wifi.psk", "ui.theme"] {
                let got = get(&s, &mut f, k).unwrap_or_default();
                let old = committed.get(k).cloned().unwrap_or_default();
                let new = in_flight.as_ref().filter(|(ik, _)| ik == k).map(|(_, v)| v.clone());
                assert!(got == old || Some(&got) == new.as_ref(), "budget {budget} tail {tail_first} {k}: {got:?}");
                now.insert(k, got);
            }
            // the store goes on: two more SETs (enough to append or compact past any torn tail), then a reopen
            s.set(&mut f, "s.one", b"after").unwrap();
            s.set(&mut f, "ui.theme", &[7; 150]).unwrap();
            now.insert("s.one", b"after".to_vec());
            now.insert("ui.theme", vec![7; 150]);
            let (s, mut f) = reopen(&mut ram);
            for (k, v) in &now {
                assert_eq!(get(&s, &mut f, k).unwrap_or_default(), *v, "budget {budget} tail {tail_first} {k}");
            }
            if finished {
                break;
            }
            budget += 1;
        }
        total += budget;
    }
    assert!(total > 400, "the script has fewer steps than expected: {total}");
}
