//! #634: the process manager's start, list and kill, on a book of the kernel's size (`MAX_PROCS` = 16).
extern crate std;
use super::*;
use lichen_abi::manifest::{cap, Manifest};
use lichen_abi::ABI_VERSION;
use proptest::prelude::*;
use std::string::String;
use std::vec::Vec;

const N: usize = 16;
const BUILTIN: &[&str] = &["home", "settings", "status", "updater", "apps", "wi-fi", "files", "logs", "notices"];

/// The kernel's install check (rev-634b L3): a system app at any place of the table, an SD app only at places 8-15 (0-2 core apps, 3-7 services).
#[test]
fn may_install_keeps_sd_apps_off_system_places() {
    for i in 0..N + 2 {
        assert_eq!(may_install(Origin::System, i), i < N, "system at {i}");
        assert_eq!(may_install(Origin::Sd, i), (8..N).contains(&i), "SD at {i}");
    }
}

/// rev-634b L2: the built-in names these tests use are the core apps, each at its own system place.
#[test]
fn the_core_apps_are_the_built_ins_at_system_places() {
    let names: Vec<&str> = CORE_APPS.iter().map(|c| c.0).collect();
    assert_eq!(names, BUILTIN);
    for (name, place) in CORE_APPS {
        assert!(SYSTEM_PLACES & 1 << place != 0 && !sd_place(place), "{name} at {place}");
    }
}

fn grant(origin: Origin, caps: u32) -> Grant {
    let m = Manifest {
        abi: ABI_VERSION,
        caps,
        services: 0,
        heap_max: 1 << 16,
        shm_max: 0,
        handles: 4,
        cpu_permille: 100,
        name: "x",
        version: "",
    };
    Grant::of(&m, origin)
}

fn sd() -> Grant {
    grant(Origin::Sd, cap::SPAWN | cap::POWER)
}

#[test]
fn start_list_kill_and_reap() {
    let mut p = Procs::<N>::new();
    assert_eq!(p.begin(0, "home", grant(Origin::System, cap::ALL), BUILTIN), Ok(()));
    assert_eq!(p.begin(8, "doom", sd(), BUILTIN), Ok(()));
    let rows: Vec<_> = p.list().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[1].place, rows[1].name, rows[1].phase), (8, "doom", Phase::Starting));
    assert_eq!(rows[1].caps, cap::SPAWN, "the grant is the cut one");
    assert_eq!(rows[0].origin, Origin::System);
    p.sent(8, 7).unwrap();
    p.started(8, true, 7).unwrap();
    assert_eq!(p.find("doom"), Some(8));
    assert_eq!(p.kill(8), Ok(true));
    assert_eq!(p.kill(8), Ok(false), "OP_KILL once");
    p.ended(8, End::Killed).unwrap();
    assert_eq!(p.list().find(|r| r.place == 8).map(|r| r.phase), Some(Phase::Reaping), "listed until its reap");
    assert_eq!(p.reaped(8, Reap::Wait), Ok(false));
    assert!(p.grant(8).is_some());
    assert_eq!(p.reaped(8, Reap::Done { zeroed: true }), Ok(true));
    assert_eq!(p.find("doom"), None);
    assert_eq!(p.grant(8), None);
    assert_eq!(p.begin(8, "doom", sd(), BUILTIN), Ok(()), "the place and the name are free again");
    p.start_failed(8).unwrap();
    assert_eq!(p.find("doom"), None, "a failed start leaves nothing");
    p.start_failed(0).unwrap();
    assert!(p.book().settled());
}

#[test]
fn each_refused_start_leaves_nothing() {
    let mut p = Procs::<N>::new();
    assert_eq!(p.begin(8, "home", sd(), BUILTIN), Err(ProcError::Shadow), "an SD app named like a built-in");
    assert_eq!(p.begin(0, "home", grant(Origin::System, 0), BUILTIN), Ok(()), "the built-in itself");
    assert_eq!(p.begin(1, "home", grant(Origin::System, 0), BUILTIN), Err(ProcError::Running(0)));
    assert_eq!(p.begin(5, "", sd(), BUILTIN), Err(ProcError::Name));
    let long = String::from_utf8(std::vec![b'a'; NAME_MAX + 1]).unwrap();
    assert_eq!(p.begin(5, &long, sd(), BUILTIN), Err(ProcError::Name));
    let sys = grant(Origin::System, 0);
    assert_eq!(p.begin(0, "other", sys, BUILTIN), Err(ProcError::Life(LifeError::Phase(Phase::Starting))));
    assert_eq!(p.begin(N, "far", sys, BUILTIN), Err(ProcError::Life(LifeError::BadPlace)));
    assert_eq!(p.list().count(), 1);
}

/// rev-634 M2: images are linked for fixed places, so system places are places, not a count. An SD app is refused at
/// each of them even with every place free, and each system app then starts at its own place; past the process table
/// nothing starts.
#[test]
fn sd_apps_never_take_a_system_place() {
    let mut p = Procs::<N>::new();
    for i in 0..N {
        let want = if SYSTEM_PLACES & 1 << i != 0 { Err(ProcError::SystemPlace) } else { Ok(()) };
        assert_eq!(p.begin(i, &std::format!("sd{i}"), sd(), BUILTIN), want, "SD app at place {i}");
        if want.is_ok() {
            p.start_failed(i).unwrap();
        }
    }
    // SD apps at every SD place, then the system apps at their own places.
    let sd_places: Vec<usize> = (0..N).filter(|&i| sd_place(i)).collect();
    for &i in &sd_places {
        assert_eq!(p.begin(i, &std::format!("sd{i}"), sd(), BUILTIN), Ok(()), "SD app at place {i}");
    }
    // there are more core apps than system places: the ones that share a place never run at once
    for (i, name) in BUILTIN.iter().enumerate().filter(|&(i, _)| !sd_place(i)) {
        assert_eq!(p.begin(i, name, grant(Origin::System, 0), BUILTIN), Ok(()), "{name} at its place {i}");
    }
    assert_eq!(p.begin(N, "far", sd(), BUILTIN), Err(ProcError::SystemPlace));
}

/// rev-634b L1: the system places are kept by place, so SD apps may fill every SD place (no reserved count on top).
#[test]
fn sd_apps_may_fill_every_sd_place() {
    let mut p = Procs::<N>::new();
    let sd_places: Vec<usize> = (0..N).filter(|&i| sd_place(i)).collect();
    // system apps first, so that free places run out while SD places are still open
    // (the core apps from Status on share a place: one process holds it at a time)
    for (i, name) in BUILTIN.iter().take(CORE_APP_PLACES.count_ones() as usize).enumerate() {
        p.begin(i, name, grant(Origin::System, 0), BUILTIN).unwrap();
    }
    for &i in &sd_places {
        assert_eq!(p.begin(i, &std::format!("sd{i}"), sd(), BUILTIN), Ok(()), "SD app at place {i}");
    }
    assert_eq!(sd_places.len(), 8);
    assert_eq!(p.free(), SERVICE_SLOTS, "only the services' indices are left");
}

/// rev-634 L2: an SD app's name is `[a-z0-9._-]` with no dot at the end: case, spaces, invisible characters and escapes cannot dodge the
/// built-in check or reach a console raw. A system app's name is not restricted.
#[test]
fn sd_names_are_plain_lowercase() {
    let mut p = Procs::<N>::new();
    for bad in ["Home", "home ", "home\u{200b}", "h\x1b[2Jx", "caf\u{e9}", "a/b", "", "home.", "doom.."] {
        assert_eq!(p.begin(8, bad, sd(), BUILTIN), Err(ProcError::Name), "{bad:?}");
    }
    for good in ["doom", "my-app_2.0", "0"] {
        assert_eq!(p.begin(8, good, sd(), BUILTIN), Ok(()), "{good}");
        p.start_failed(8).unwrap();
    }
    assert_eq!(p.begin(0, "Home Screen", grant(Origin::System, 0), BUILTIN), Ok(()));
}

#[derive(Clone, Debug)]
enum Op {
    Begin(usize, u8, bool),
    Fail(usize),
    Start(usize, bool),
    Kill(usize),
    End(usize),
    Reap(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..N + 1, 0u8..6, any::<bool>()).prop_map(|(i, n, s)| Op::Begin(i, n, s)),
        (0..N).prop_map(Op::Fail),
        (0..N, any::<bool>()).prop_map(|(i, ok)| Op::Start(i, ok)),
        (0..N).prop_map(Op::Kill),
        (0..N).prop_map(Op::End),
        (0..N).prop_map(Op::Reap),
    ]
}

proptest! {
    /// Whatever the order of steps: a place has an entry exactly while the book does not have it free, no two entries
    /// share a name, and an SD start succeeds only with more than the reserved places free.
    #[test]
    fn the_entries_follow_the_book(ops in proptest::collection::vec(op(), 1..80)) {
        let names = ["a", "b", "c", "home", "e", "f"];
        let mut p = Procs::<N>::new();
        let mut seq = 0;
        for o in ops {
            match o {
                Op::Begin(i, n, is_sd) => {
                    let g = if is_sd { sd() } else { grant(Origin::System, 0) };
                    if p.begin(i, names[n as usize], g, BUILTIN).is_ok() && is_sd {
                        prop_assert!(sd_place(i), "SD app at system place {}", i);
                        prop_assert!(names[n as usize] != "home");
                    }
                }
                Op::Fail(i) => { let _ = p.start_failed(i); }
                Op::Start(i, ok) => {
                    seq += 1;
                    if p.sent(i, seq).is_ok() { let _ = p.started(i, ok, seq); }
                }
                Op::Kill(i) => { let _ = p.kill(i); }
                Op::End(i) => { let _ = p.ended(i, End::Killed); }
                Op::Reap(i) => { let _ = p.reaped(i, Reap::Done { zeroed: true }); }
            }
            for i in 0..N {
                prop_assert_eq!(p.grant(i).is_some(), p.book().phase(i) != Some(Phase::Free), "place {}", i);
            }
            let listed: Vec<&str> = p.list().map(|r| r.name).collect();
            let mut uniq = listed.clone();
            uniq.sort();
            uniq.dedup();
            prop_assert_eq!(uniq.len(), listed.len());
        }
    }
}

/// rev-750 L5: a start refused `Dirty` is retried after a scrub pass, until it succeeds, fails otherwise, or the pump
/// gives up; the first success is returned and no attempt follows it.
#[test]
fn a_dirty_start_is_retried_after_a_scrub_pass() {
    use crate::palloc::Error;
    let dirty = |e: &Error| *e == Error::Dirty;
    // dirty twice (two passes), then through
    let (mut tries, mut passes) = (0, 0);
    let r = retry_dirty(
        || {
            tries += 1;
            if tries <= 2 {
                Err(Error::Dirty)
            } else {
                Ok(tries)
            }
        },
        dirty,
        || {
            passes += 1;
            true
        },
    );
    assert_eq!((r, tries, passes), (Ok(3), 3, 2));
    // another error is final at once, with no pass
    let (mut tries, mut passes) = (0, 0);
    let r: Result<(), Error> = retry_dirty(
        || {
            tries += 1;
            Err(Error::NoSpace)
        },
        dirty,
        || {
            passes += 1;
            true
        },
    );
    assert_eq!((r, tries, passes), (Err(Error::NoSpace), 1, 0));
    // out of time: the last Dirty comes back
    let (mut tries, mut passes) = (0, 0);
    let r: Result<(), Error> = retry_dirty(
        || {
            tries += 1;
            Err(Error::Dirty)
        },
        dirty,
        || {
            passes += 1;
            passes < 3
        },
    );
    assert_eq!((r, tries, passes), (Err(Error::Dirty), 3, 3));
}

/// rev-634i2 L4: a launcher that must not wait (the console's run) pumps nothing: one attempt, `Dirty` comes back.
#[test]
fn a_launcher_that_cannot_wait_makes_one_attempt() {
    use crate::palloc::Error;
    let mut tries = 0;
    let r: Result<(), Error> = retry_dirty(
        || {
            tries += 1;
            Err(Error::Dirty)
        },
        |e| *e == Error::Dirty,
        || false,
    );
    assert_eq!((r, tries), (Err(Error::Dirty), 1));
}

/// #864: the Updater and Apps share a place, so a process there is the app the launcher says, never "the one at 2": a
/// secret vault, grant or name keyed by the place would hand one app the other's.
#[test]
fn a_core_app_is_known_by_its_launched_name_and_only_a_resident_one_by_its_place() {
    assert_eq!(core_app_at(2, "Updater"), Some("updater"));
    assert_eq!(core_app_at(2, "Apps"), Some("apps"));
    assert_ne!(core_app_at(2, "Updater"), core_app_at(2, "Apps"));
    assert_eq!(core_app_at(1, "Settings"), Some("settings"));
    // Home is resident: the launcher has no name for it
    assert_eq!(core_app_at(0, "?"), Some("home"));
    // a launch-only place with no known name is nobody: not the first app that has the place
    assert_eq!(core_app_at(2, "?"), None);
    assert_eq!(core_app_at(2, "sd-app"), None);
    assert_eq!(core_app_at(9, "?"), None);
}
