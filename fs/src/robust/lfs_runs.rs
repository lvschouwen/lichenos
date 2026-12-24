//! A power cut inside a run (#830). The card gets several sectors with one command and programs them in its own order, so a cut
//! may leave a later one without an earlier one. The other sweeps cut between sectors, in order; here any part of the run
//! is there. LittleFS has to live with it: a commit counts only when its checksum is right.
use super::disk::Disk;
use super::lfs::{creates_at_open, Lfs};
use super::suite::*;
use std::format;
use std::string::String;
use std::vec;

const SEEDS: u64 = 12;

/// `got` without the files that only `new` has and that are still empty: LittleFS makes the entry at the open.
fn unopened(old: &Tree, new: &Tree, mut got: Tree) -> Tree {
    got.retain(|name, node| !(*node == Node::File(vec![]) && new.contains_key(name) && !old.contains_key(name)));
    got
}

#[test]
fn a_cut_in_a_run_leaves_the_old_or_the_new() {
    for sc in SCENARIOS {
        let p = prepare::<Lfs>(sc);
        for (cut, seed) in (0..p.writes).flat_map(|cut| (1..=SEEDS).map(move |seed| (cut, seed))) {
            let fault = Fault::CutInRun(cut, seed);
            let r = point_by::<Lfs>(sc, &p, &fault, |got| {
                let got = if creates_at_open(sc.name) { unopened(&p.old, &p.new, got.clone()) } else { got.clone() };
                old_or_new(&p.old, &p.new, &got, sc.keep_one_of)
            });
            assert_eq!((r.mounts, r.data), (Ok(()), Ok(())), "{}: {}", sc.name, fault.label());
        }
    }
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }

    /// Long names, so that commits and compactions take several sectors.
    fn name(&mut self) -> String {
        let i = self.roll(24);
        format!("/{}{i}", "n".repeat(20 + (i as usize * 37) % 180))
    }

    fn bytes(&mut self, len: usize) -> std::vec::Vec<u8> {
        pat(self.roll(250) as u8, len)
    }
}

/// One change of the volume and of `model`. None: the dice asked for something that is not there.
fn change(o: &mut dyn Ops, dice: &mut Dice, model: &mut Tree) -> Option<Result<(), String>> {
    let (a, b) = (dice.name(), dice.name());
    let r = match dice.roll(8) {
        0..=3 => {
            let len = [40, 300, 900, 5000, 9000, 40_000][dice.roll(6) as usize];
            let data = dice.bytes(len);
            let r = o.put(&a, &data);
            model.insert(a, Node::File(data));
            r
        }
        4 => {
            let len = 1 + dice.roll(3000) as usize;
            let more = dice.bytes(len);
            let Some(Node::File(data)) = model.get_mut(&a) else { return None };
            data.extend_from_slice(&more);
            o.append(&a, &more)
        }
        5 if a != b => {
            let node = model.remove(&a)?;
            model.insert(b.clone(), node);
            o.rename(&a, &b)
        }
        6 => {
            model.remove(&a)?;
            o.remove(&a)
        }
        _ => return None,
    };
    Some(r.and_then(|()| o.sync()).map_err(|e| format!("{e:?}")))
}

/// Volumes that live on through 40 cuts each: after every one all that was synced is there, and of the change that the cut
/// fell in all or nothing, or its new file still empty.
fn lives(lives: core::ops::Range<u64>) {
    let mut cuts = 0;
    for life in lives {
        let mut dice = Dice(life.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut disk = Disk::blank(SECTORS);
        <Lfs as Kind>::format(disk.clone()).unwrap();
        let mut model = Tree::new();
        for round in 0..40 {
            disk = disk.fork();
            disk.cut_in_run(dice.roll(150) as usize, dice.roll(1 << 40));
            let (mut old, mut new) = (model.clone(), model);
            let cut = session::<Lfs, _>(&disk, |o| {
                (0..60).any(|_| {
                    old = new.clone();
                    matches!(change(o, &mut dice, &mut new), Some(Err(_)))
                })
            });
            // the mount only reads, so it never meets the cut
            let cut = cut.unwrap_or_else(|e| panic!("life {life} round {round}: {e:?}"));
            cuts += u32::from(cut);
            disk = disk.fork();
            let got = session::<Lfs, _>(&disk, |o| dump(o)).expect("mounts").expect("reads");
            let whole = got == new || cut && (got == old || unopened(&old, &new, got.clone()) == old);
            assert!(whole, "life {life} round {round}, cut {cut}");
            model = got;
        }
    }
    assert!(cuts > 300, "{cuts} cuts");
}

#[test]
fn a_volume_lives_through_cuts_in_its_runs_1() {
    lives(1..16);
}

#[test]
fn a_volume_lives_through_cuts_in_its_runs_2() {
    lives(16..31);
}

#[test]
fn a_volume_lives_through_cuts_in_its_runs_3() {
    lives(31..46);
}

#[test]
fn a_volume_lives_through_cuts_in_its_runs_4() {
    lives(46..61);
}
