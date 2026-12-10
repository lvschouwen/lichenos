//! Mount never writes (#836), backend-agnostic: on blank, foreign, damaged and torn media a mount attempt, and every
//! read-only operation on whatever does mount (stat, readdir, read, Check), leave the medium byte-identical with
//! zero sector writes. Implicit recovery (fixups, repair, superblock rewrite, a clean-flag update) counts as a write;
//! recovery that modifies storage is an explicit call only. A backend plugs in with a `Kind` impl.

use super::disk::Disk;
use super::suite::{
    dump, guarded, pat, points, prepare, session, Fault, Kind, Result1, Sweep, CHAIN_STEPS, SCENARIOS, SECTORS,
};
use crate::SECTOR;
use std::format;
use std::string::String;
use std::vec::Vec;

/// Mounts `disk`, and when it mounts walks it, reads every file and runs the deep Check. The verdict: no panic, no
/// runaway, no sector written, bytes identical.
fn untouched<K: Kind>(disk: &Disk) -> Result<(), String> {
    let before = disk.image();
    let r = guarded(|| {
        let _ = session::<K, _>(disk, |o| {
            let _ = dump(o);
            let _ = o.check(true);
            let _ = o.check(false);
        });
    });
    r?;
    if disk.runaway() {
        return Err("runaway device traffic".into());
    }
    if disk.writes() != 0 {
        return Err(format!("{} sector write(s)", disk.writes()));
    }
    if disk.image() != before {
        return Err("the bytes changed".into());
    }
    Ok(())
}

fn populated<K: Kind>() -> Disk {
    let d = Disk::blank(SECTORS);
    K::format(d.clone()).expect("format");
    session::<K, _>(&d, |o| {
        for step in CHAIN_STEPS {
            step(o);
        }
        let _ = o.put("/keep.bin", &pat(9, 6000));
        let _ = o.sync();
    })
    .expect("mounts");
    d.fork()
}

pub fn run<K: Kind>(out: &mut Vec<Result1>) {
    let mut v = |name: &str, r: Result<(), String>| out.push((format!("never-writes/{name}"), r));

    v("blank", untouched::<K>(&Disk::blank(SECTORS)));

    let foreign = Disk::blank(SECTORS);
    foreign.poke(0, |s| s.copy_from_slice(&pat(5, SECTOR)));
    foreign.poke(SECTOR * 3, |s| s.fill(0xC3));
    v("foreign", untouched::<K>(&foreign));

    // A clean, populated volume: mounting and reading it is not a reason to write either.
    v("clean-volume-read-only-ops", untouched::<K>(&populated::<K>()));

    // Metadata damage over the first sectors of a populated volume: zeros, ones, junk, half a sector.
    let base = populated::<K>();
    let mut damaged = Sweep::default();
    for sector in points(64, 64) {
        for how in 0..4 {
            let d = base.fork();
            d.poke(sector * SECTOR, |s| match how {
                0 => s.fill(0),
                1 => s.fill(0xFF),
                2 => s.iter_mut().enumerate().for_each(|(i, b)| *b = (i as u8).wrapping_mul(97).wrapping_add(3)),
                _ => s[..SECTOR / 2].fill(0),
            });
            damaged.add(&format!("sector {sector} damage {how}"), untouched::<K>(&d));
        }
    }
    v("damaged-metadata", damaged.verdict());

    // Torn media: the volume as a power cut or a torn sector left it in the middle of each scenario's operation.
    let mut torn = Sweep::default();
    for sc in SCENARIOS {
        let p = prepare::<K>(sc);
        let faults: Vec<Fault> = points(p.writes, 12)
            .into_iter()
            .map(Fault::Cut)
            .chain(points(p.writes, 12).into_iter().map(Fault::Tear))
            .collect();
        for f in faults {
            let d = p.image.fork();
            f.apply(&d);
            let _ = guarded(|| {
                let _ = session::<K, _>(&d, |o| {
                    (sc.op)(o);
                    let _ = o.sync();
                });
            });
            let after = d.fork();
            torn.add(&format!("{}: {}", sc.name, f.label()), untouched::<K>(&after));
        }
    }
    v("torn-media", torn.verdict());
}
