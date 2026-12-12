use super::*;

fn grants() -> Grants {
    Grants {
        caps: manifest::cap::NET,
        services: 0,
        limits: Limits { heap_max: 1 << 20, shm_max: 1 << 18, handles: 16, cpu_permille: 500 },
        heap_block: 0,
    }
}

fn rec<'a>(phase: Phase, floor: &'a str, version: &'a str) -> AppRecord<'a> {
    AppRecord {
        phase,
        publisher: [7; ID_LEN],
        elf_len: 1000,
        elf_sha256: [9; 32],
        grants: grants(),
        floor,
        version,
        title: "Tetris",
    }
}

#[test]
fn record_round_trips_and_stays_within_max() {
    let r = rec(Phase::Installed, "1.2.3", "1.2.3");
    let mut b = [0u8; MAX_LEN];
    let n = r.encode(&mut b).unwrap();
    assert_eq!(AppRecord::decode(&b[..n]), Ok(r));
    let long = "9".repeat(VERSION_MAX);
    let big = AppRecord { floor: &long, version: &long, title: &"t".repeat(TITLE_MAX), ..r };
    assert!(big.encode(&mut b).unwrap() <= MAX_LEN);
}

#[test]
fn decode_refuses_damage() {
    let r = rec(Phase::Installed, "1.0", "1.0");
    let mut b = [0u8; MAX_LEN];
    let n = r.encode(&mut b).unwrap();
    for i in 0..n {
        let mut c = b;
        c[i] ^= 1;
        assert!(AppRecord::decode(&c[..n]).is_err(), "flip {i}");
    }
    for cut in 0..n {
        assert!(AppRecord::decode(&b[..cut]).is_err(), "cut {cut}");
    }
}

#[test]
fn decode_refuses_an_unparsable_version() {
    let r = rec(Phase::Installed, "1.x", "1.0");
    let mut b = [0u8; MAX_LEN];
    let n = r.encode(&mut b).unwrap();
    assert!(AppRecord::decode(&b[..n]).is_err());
}

#[test]
fn versions_compare_numerically_and_refuse_junk() {
    let v = |s| Version::parse(s).unwrap();
    assert!(v("1.10") > v("1.9"));
    assert_eq!(v("1.2"), v("1.2.0"));
    assert!(v("2") > v("1.99.99.99"));
    for bad in ["", "1.", ".1", "1..2", "01", "1.2.3.4.5", "1.2-rc1", "v1", "1 ", "1234567890", "+1"] {
        assert!(Version::parse(bad).is_none(), "{bad:?}");
    }
}

#[test]
fn decide_install_update_downgrade() {
    let p = [7; ID_LEN];
    assert_eq!(decide(None, &p, "1.0"), Ok(Action::Install));
    assert_eq!(decide(None, &p, "1.0-x"), Err(Refusal::BadVersion));
    let old = rec(Phase::Installed, "1.5", "1.5");
    assert_eq!(decide(Some(&old), &p, "1.6"), Ok(Action::Update));
    assert_eq!(decide(Some(&old), &p, "1.5.0"), Err(Refusal::SameVersion));
    assert_eq!(decide(Some(&old), &p, "1.4.9"), Err(Refusal::Downgrade));
    assert_eq!(decide(Some(&old), &[8; ID_LEN], "2.0"), Err(Refusal::PublisherChanged));
}

#[test]
fn a_cut_install_keeps_the_floor_and_can_be_repaired() {
    let p = [7; ID_LEN];
    let old = rec(Phase::Installed, "1.5", "1.5");
    let attempt = installing(Some(&old), rec(Phase::Installed, "2.0", "2.0"));
    assert_eq!((attempt.phase, attempt.floor, attempt.version), (Phase::Installing, "1.5", "2.0"));
    // the cut left Installing: a downgrade below the floor is still refused, the same or a newer one repairs
    assert_eq!(decide(Some(&attempt), &p, "1.4"), Err(Refusal::Downgrade));
    assert_eq!(decide(Some(&attempt), &p, "1.5"), Ok(Action::Repair));
    assert_eq!(decide(Some(&attempt), &p, "2.0"), Ok(Action::Repair));
    let done = committed(&attempt);
    assert_eq!((done.phase, done.floor, done.version), (Phase::Installed, "2.0", "2.0"));
    assert_eq!(decide(Some(&done), &p, "1.5"), Err(Refusal::Downgrade));
    assert_eq!(installing(None, rec(Phase::Installed, "1.0", "1.0")).floor, "1.0");
}

#[test]
fn health_covers_every_half_state() {
    let ok = rec(Phase::Installed, "1.0", "1.0");
    let cut = rec(Phase::Installing, "1.0", "1.1");
    assert_eq!(health(Some(&ok), Some(1000)), Health::Ready);
    assert_eq!(health(Some(&ok), Some(999)), Health::Torn);
    assert_eq!(health(Some(&cut), Some(1000)), Health::Torn);
    assert_eq!(health(Some(&ok), None), Health::Dangling);
    assert_eq!(health(None, Some(1)), Health::Unregistered);
    assert_eq!(health(None, None), Health::Absent);
}

#[test]
fn remove_deletes_the_elf_first_and_not_while_running() {
    assert_eq!(REMOVE_ORDER, [Part::Elf, Part::Rec]);
    assert_eq!(may_remove(true), Err(RemoveRefusal::Running));
    assert_eq!(may_remove(false), Ok(()));
}

#[test]
fn grants_show_the_ceiling_cut() {
    use manifest::cap;
    let m = Manifest {
        abi: crate::ABI_VERSION,
        caps: cap::NET | cap::POWER | cap::SHELL,
        services: 0,
        heap_max: 2 << 20,
        shm_max: 8 << 20,
        handles: 32,
        cpu_permille: 900,
        name: "x",
        version: "1",
    };
    let g = Grants::of(&m);
    assert_eq!(g.caps, cap::NET);
    assert_eq!(Grants::refused_caps(m.caps), cap::POWER | cap::SHELL);
    assert_eq!(g.limits.shm_max, manifest::SD_LIMITS.shm_max);
    assert_eq!((g.limits.handles, g.limits.cpu_permille), (16, 500));
    assert_eq!((g.limits.heap_max, g.heap_block), (2 << 20, 2 << 20));
}

#[test]
fn paths() {
    let mut o = [0u8; 64];
    let n = path("tetris", REC_FILE, &mut o).unwrap();
    assert_eq!(&o[..n], b"/apps/tetris/app.rec");
    assert!(path("a/b", REC_FILE, &mut o).is_none());
    assert!(path("", REC_FILE, &mut o).is_none());
    assert!(path("tetris", REC_FILE, &mut o[..10]).is_none());
}
