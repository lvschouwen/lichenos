//! Named cases of the C6 manager (#734 done-when), the install record and the plan.
extern crate std;
use super::sim::{boot, plan_of, Cell, Mode, Sim, A, B, C, LAYOUT, MAJOR};
use super::*;
use crate::c6rom::Part;

fn running(m: &Manager, sim: &Sim, img: sim::Img, via: Via) {
    let d = m.diag();
    assert_eq!((d.state, d.via), (State::Running, via), "{d}");
    assert_eq!(sim.mode, Mode::Running);
    assert_eq!(sim.image(), Some(img));
}

#[test]
fn a_normal_boot_makes_no_rom_entry_and_no_write() {
    // the C6 already runs the paired image: HELLO, or the UART ID without a link (before #636)
    for (hello, uart, via) in [(true, true, Via::Hello), (false, true, Via::Uart)] {
        let mut sim = Sim::new(B, B);
        (sim.hello_ok, sim.uart_ok) = (hello, uart);
        let (m, a) = boot(&mut sim);
        assert_eq!(a, Action::Idle);
        running(&m, &sim, B, via);
        assert_eq!((sim.boot_resets, sim.boot_erases, sim.boot_writes), (0, 0, 0));
        assert_eq!(m.diag().rom_entries, 0);
        assert_eq!(sim.record(), None, "a normal boot writes no record");
    }
}

#[test]
fn a_different_image_is_installed_parts_that_differ_and_the_commit_part_last() {
    let mut sim = Sim::new(A, B);
    let (m, _) = boot(&mut sim);
    running(&m, &sim, B, Via::Installed);
    let d = m.diag();
    // ota_data and app differ; sector 0 is rewritten because it was erased first; nothing else is touched
    assert_eq!((d.mismatched, d.written, sim.boot_writes, sim.boot_erases), (2, 3, 3, 1));
    assert_eq!((d.tries, d.sessions, d.installs_ok, d.rom_entries), (1, 1, 1, 1));
    let r = sim.record().unwrap().1;
    assert!(!r.installing() && r.fw_id == B.fw && r.sessions == 0, "cleared on verify: {r:?}");
}

#[test]
fn the_install_order_is_record_erase_parts_commit_clear_release() {
    let mut sim = Sim::new(A, B);
    sim.new_boot();
    let mut m = Manager::new(None);
    let mut a = m.start(sim.bundle());
    let mut seen = std::vec::Vec::new();
    while !matches!(a, Action::Idle | Action::Hold) {
        seen.push(a);
        let plan = m.plan().copied();
        a = m.next(sim.exec(plan.as_ref(), a).unwrap());
    }
    let p = plan_of(B);
    let rec = |seq, install, sessions| Record { seq, install, fw_id: B.fw, sessions, total: sessions };
    let want = [
        Action::Release,
        Action::Hello,
        Action::Rom { reset: true, baud: ROM_BAUD },
        Action::Md5(p.part(0)),
        Action::Md5(p.part(1)),
        Action::Md5(p.part(2)),
        Action::Md5(p.part(3)),
        Action::Md5(p.part(4)),
        Action::CheckParts { mask: 0b11001 },
        Action::WriteRecord { sector: 0, record: rec(1, Install::Installing, 1) },
        Action::Rom { reset: false, baud: FAST_BAUD },
        Action::EraseCommit,
        Action::WritePart(p.part(3)),
        Action::WritePart(p.part(4)),
        Action::WritePart(p.part(0)),
        Action::WriteRecord { sector: 1, record: rec(2, Install::Clean, 0) },
        Action::Release,
        Action::Hello,
    ];
    assert_eq!(seen, want);
}

#[test]
fn an_md5_match_on_a_hung_c6_is_reported_and_never_reflashed() {
    let mut sim = Sim::new(B, B);
    sim.hung = true;
    let (m, a) = boot(&mut sim);
    assert_eq!(a, Action::Idle);
    let d = m.diag();
    assert!(d.hung && d.state == State::Running && d.via == Via::Md5, "{d}");
    assert_eq!((sim.boot_erases, sim.boot_writes, sim.boot_releases), (0, 0, 2));
    assert_eq!(sim.record(), None);
    assert!(std::format!("{d}").contains(" hung=1 "));
}

#[test]
fn a_failing_write_gets_two_tries_per_boot_then_three_sessions_then_a_hold() {
    let mut sim = Sim::new(A, B);
    sim.write_fail_left = u32::MAX;
    for session in 1..=SESSIONS_PER_FW {
        let (m, a) = boot(&mut sim);
        let d = m.diag();
        assert_eq!(a, Action::Hold, "session {session}: {d}");
        assert_eq!((d.state, d.tries, d.sessions, d.installs_failed), (State::Held, 2, session, 1));
        assert_eq!(sim.boot_erases, 2);
        assert_eq!(sim.record().unwrap().1.sessions, session);
        sim.power_on(); // the cut C6 does not boot
        assert_eq!(sim.mode, Mode::Dead);
    }
    // the fourth boot: held without touching the C6's flash
    let (m, a) = boot(&mut sim);
    assert_eq!((a, m.diag().reason), (Action::Hold, Some("exhausted")));
    assert_eq!((sim.boot_erases, sim.boot_writes), (0, 0));
    // `c6 install` lifts the bound
    sim.write_fail_left = 0;
    let mut m = m;
    let a = m.install(sim.bundle()).unwrap();
    assert_eq!(drive(&mut m, &mut sim, a, 200), Action::Idle);
    running(&m, &sim, B, Via::Installed);
}

#[test]
fn a_try_that_fails_once_is_retried_from_a_fresh_rom_entry_at_the_rom_rate() {
    let mut sim = Sim::new(A, B);
    sim.write_fail_left = 1;
    let (m, _) = boot(&mut sim);
    running(&m, &sim, B, Via::Installed);
    assert_eq!((m.diag().tries, sim.boot_resets, sim.boot_erases), (2, 2, 2));
}

#[test]
fn a_second_try_checks_the_flash_again_and_writes_only_what_differs() {
    // try 1 fails and also damages the partition table, which matched before: try 2 re-MD5s from its fresh ROM
    // entry, rewrites the table, and does not rewrite what try 1 already verified
    let mut sim = Sim::new(A, B);
    sim.write_fail_left = 1;
    sim.fail_tears = Some(2);
    let (m, _) = boot(&mut sim);
    running(&m, &sim, B, Via::Installed);
    assert_eq!(m.diag().tries, 2);
    // try 1: ota_data (fails); try 2: ota_data, table, app, commit
    assert_eq!(sim.boot_writes, 1 + 4);
    // try 2's set (now with the table) is checked against the P4's copy before its erase (rev-734 L4)
    assert_eq!(sim.boot_checks, [0b11001, 0b11101]);
}

#[test]
fn a_freshly_installed_image_that_hangs_is_reported_hung_and_not_written_again() {
    // rev-734 M1: the installed image gives no ID after its release
    let mut sim = Sim::new(A, B);
    sim.hung = true;
    let (m, a) = boot(&mut sim);
    let d = m.diag();
    assert_eq!((a, d.state, d.via, d.hung, d.link_up), (Action::Idle, State::Running, Via::Installed, true, false));
    assert_eq!((sim.boot_writes, sim.boot_erases, sim.image()), (3, 1, Some(B)));
    // a set record that verifies is confirmed the same way
    let mut sim = Sim::new(B, B);
    sim.hung = true;
    sim.sectors[0] = Record { seq: 1, install: Install::Installing, fw_id: B.fw, sessions: 1, total: 1 }.encode();
    let (m, _) = boot(&mut sim);
    assert_eq!((m.diag().via, m.diag().hung, sim.boot_writes), (Via::Md5, true, 0));
}

#[test]
fn c6_install_after_an_install_this_boot_verifies_without_writing_and_releases_on_a_refusal() {
    let mut sim = Sim::new(A, B);
    let (mut m, _) = boot(&mut sim);
    // everything matches: no write, and the diag does not claim an install (rev-734 L4)
    let a = m.install(sim.bundle()).unwrap();
    assert_eq!(drive(&mut m, &mut sim, a, 200), Action::Idle);
    assert_eq!((m.diag().via, m.diag().written, sim.boot_writes), (Via::Md5, 0, 3));
    // the ROM refuses the next one: the whole, verified image runs on instead of going dark (rev-734 L3)
    sim.rom_fail_left = 1;
    let a = m.install(sim.bundle()).unwrap();
    assert_eq!(drive(&mut m, &mut sim, a, 200), Action::Idle);
    assert_eq!((m.diag().state, m.diag().reason, sim.mode), (State::Running, Some("sync"), Mode::Running));
}

#[test]
fn slots_flipping_between_failing_pairs_are_held_after_the_total_bound() {
    // rev-734 L2: each flip resets the per-fw_id count, the total does not
    let mut sim = Sim::new(A, B);
    sim.write_fail_left = u32::MAX;
    for n in 1..=SESSIONS_TOTAL {
        sim.want = if n % 2 == 1 { B } else { C };
        let (m, _) = boot(&mut sim);
        assert_eq!((m.diag().reason, sim.record().unwrap().1.total), (Some("md5"), n));
    }
    let erases = sim.total_erases;
    let (m, a) = boot(&mut sim);
    assert_eq!((a, m.diag().reason, sim.total_erases), (Action::Hold, Some("exhausted_total"), erases));
    // a verified install clears it
    sim.write_fail_left = 0;
    let mut m = m;
    let a = m.install(sim.bundle()).unwrap();
    assert_eq!(drive(&mut m, &mut sim, a, 200), Action::Idle);
    assert_eq!(sim.record().unwrap().1.total, 0);
}

#[test]
fn a_second_try_that_finds_everything_matching_only_clears() {
    // try 1's last write (the commit part) reports a failure although the flash took it
    let mut sim = Sim::new(A, B);
    sim.new_boot();
    let mut m = Manager::new(sim.record());
    let mut a = m.start(sim.bundle());
    let mut commit_fails = true;
    while !matches!(a, Action::Idle | Action::Hold) {
        let plan = m.plan().copied();
        let mut ev = sim.exec(plan.as_ref(), a).unwrap();
        if matches!(a, Action::WritePart(p) if p.offset == 0) && commit_fails {
            commit_fails = false;
            ev = Event::Done(Err("md5"));
        }
        a = m.next(ev);
    }
    running(&m, &sim, B, Via::Installed);
    assert_eq!((m.diag().tries, sim.boot_writes, sim.boot_erases), (2, 3, 1));
}

#[test]
fn a_rollback_to_a_slot_with_another_fw_id_reinstalls_its_pair() {
    // B runs; the P4 rolls back to the slot paired with A
    let mut sim = Sim::new(B, A);
    let (m, _) = boot(&mut sim);
    running(&m, &sim, A, Via::Installed);
    // and on to a slot whose image shares nothing
    sim.want = C;
    let (m, _) = boot(&mut sim);
    running(&m, &sim, C, Via::Installed);
    assert_eq!(m.diag().mismatched, 5);
}

#[test]
fn a_rollback_mid_install_or_from_held_starts_a_new_count() {
    // B's sessions are used up and the C6 is cut
    let mut sim = Sim::new(A, B);
    sim.write_fail_left = u32::MAX;
    for _ in 0..=SESSIONS_PER_FW {
        boot(&mut sim);
    }
    assert_eq!(sim.record().unwrap().1.sessions, SESSIONS_PER_FW);
    // the P4 rolls back to A's slot: a new fw_id, a new count, installed
    sim.write_fail_left = 0;
    sim.want = A;
    let (m, _) = boot(&mut sim);
    running(&m, &sim, A, Via::Installed);
    assert_eq!(m.diag().sessions, 1);
}

#[test]
fn a_bad_bundle_or_a_secured_chip_erases_nothing() {
    let mut sim = Sim::new(A, B);
    sim.bundle_bad = true;
    let (m, _) = boot(&mut sim);
    assert_eq!((m.diag().via, m.diag().reason), (Via::Unchecked, Some("bundle")));
    assert_eq!((sim.mode, sim.image(), sim.boot_resets), (Mode::Running, Some(A), 0));

    let mut sim = Sim::new(A, B);
    sim.secured = true;
    let (m, _) = boot(&mut sim);
    assert_eq!(m.diag().reason, Some("secure_boot"));
    assert_eq!((sim.mode, sim.image(), sim.total_erases), (Mode::Running, Some(A), 0));

    let mut sim = Sim::new(A, B);
    sim.parts_bad = true;
    let (m, _) = boot(&mut sim);
    assert_eq!(m.diag().reason, Some("part_crc"));
    assert_eq!((sim.mode, sim.image(), sim.total_erases, sim.record()), (Mode::Running, Some(A), 0, None));
}

#[test]
fn a_record_that_does_not_write_stops_the_session_before_any_erase() {
    let mut sim = Sim::new(A, B);
    sim.record_fail = true;
    let (m, _) = boot(&mut sim);
    assert_eq!(m.diag().reason, Some("record"));
    assert_eq!((sim.mode, sim.image(), sim.total_erases), (Mode::Running, Some(A), 0));
}

#[test]
fn a_set_record_skips_the_cheap_checks_and_verifies_in_the_rom() {
    // the cut came after the commit part verified and before the clear: the C6 answers, but is checked in the ROM
    let mut sim = Sim::new(B, B);
    sim.sectors[0] = Record { seq: 4, install: Install::Installing, fw_id: B.fw, sessions: 1, total: 1 }.encode();
    let (m, _) = boot(&mut sim);
    running(&m, &sim, B, Via::Md5);
    assert!(!m.diag().hung, "a verify after a cut install is not a hang");
    assert_eq!((sim.boot_resets, sim.boot_writes), (1, 0));
    let r = sim.record().unwrap();
    assert_eq!((r.0, r.1.install, r.1.seq), (1, Install::Clean, 5));
}

#[test]
fn a_bad_bundle_with_a_set_record_holds() {
    let mut sim = Sim::new(B, B);
    sim.flash[0] = Cell::Erased;
    sim.power_on();
    sim.sectors[1] = Record { seq: 2, install: Install::Installing, fw_id: B.fw, sessions: 1, total: 1 }.encode();
    sim.bundle_bad = true;
    let (_, a) = boot(&mut sim);
    assert_eq!((a, sim.boot_releases), (Action::Hold, 0));
}

#[test]
fn a_runtime_reset_rehandshakes_rate_limited_and_never_installs() {
    let mut sim = Sim::new(B, B);
    let (mut m, _) = boot(&mut sim);
    // the C6 now reports another image: reported, no ROM entry
    sim.want = A;
    assert_eq!(m.c6_reset(10_000), Some(Action::Hello));
    assert_eq!(m.next(Event::Hello(Some((A.fw, MAJOR)))), Action::Idle);
    assert_eq!(m.c6_reset(11_000), None, "inside the gap");
    assert_eq!(m.tick(12_000), None);
    assert_eq!(m.tick(10_000 + REHANDSHAKE_GAP_MS), Some(Action::Hello), "after the gap");
    assert_eq!(m.tick(10_000 + REHANDSHAKE_GAP_MS), None, "the held-back re-handshake is issued once");
    assert_eq!(m.next(Event::Hello(None)), Action::Idle);
    let d = m.diag();
    assert_eq!((d.resets, d.rehandshakes, d.suppressed, d.link_up), (2, 2, 1, false));
    assert_eq!((d.state, d.rom_entries, sim.boot_resets), (State::Running, 0, 0));
    // a HELLO with the right id and major brings the link back
    assert_eq!(m.c6_reset(30_000), Some(Action::Hello));
    m.next(Event::Hello(Some((m.diag().fw_id, MAJOR))));
    assert!(m.diag().link_up);
}

#[test]
fn a_reset_during_the_rehandshake_runs_another_after_the_gap() {
    // rev-734 L1: the second reset lands while the HELLO is awaited; that HELLO times out on the rebooting C6
    let mut sim = Sim::new(B, B);
    let (mut m, _) = boot(&mut sim);
    assert_eq!(m.c6_reset(10_000), Some(Action::Hello));
    assert_eq!(m.c6_reset(10_300), None);
    assert_eq!(m.next(Event::Hello(None)), Action::Idle);
    assert_eq!(m.tick(10_000 + REHANDSHAKE_GAP_MS - 1), None);
    assert_eq!(m.tick(10_000 + REHANDSHAKE_GAP_MS), Some(Action::Hello));
    m.next(Event::Hello(Some((B.fw, MAJOR))));
    assert!(m.diag().link_up);
}

#[test]
fn a_held_manager_ignores_runtime_resets() {
    let mut sim = Sim::new(A, B);
    sim.secured = true;
    sim.sectors[0] = Record { seq: 1, install: Install::Installing, fw_id: B.fw, sessions: 1, total: 1 }.encode();
    let (mut m, a) = boot(&mut sim);
    assert_eq!(a, Action::Hold);
    assert_eq!(m.c6_reset(0), None);
    assert_eq!(m.tick(1_000_000), None);
    assert_eq!(m.diag().rehandshakes, 0);
}

#[test]
fn the_record_round_trips_and_refuses_damage() {
    let r = Record { seq: 0x1234_5678, install: Install::Installing, fw_id: 0xDEAD_BEEF, sessions: 2, total: 5 };
    let b = r.encode();
    assert_eq!(Record::parse(&b), Some(r));
    for i in 0..record::LEN {
        let mut d = b;
        d[i] ^= 0x01;
        assert_eq!(Record::parse(&d), None, "byte {i}");
    }
    assert_eq!(Record::parse(&[0xFF; record::LEN]), None);
    assert_eq!(Record::parse(&b[..record::LEN - 1]), None);
}

#[test]
fn the_newer_record_wins_and_a_torn_one_leaves_the_other() {
    let r = |seq| Some(Record { seq, install: Install::Clean, fw_id: 1, sessions: 0, total: 0 });
    assert_eq!(record::current(r(1), r(2)).map(|c| c.0), Some(1));
    assert_eq!(record::current(r(3), r(2)).map(|c| c.0), Some(0));
    assert_eq!(record::current(r(2), r(2)).map(|c| c.0), Some(0));
    assert_eq!(record::current(None, r(2)).map(|c| c.0), Some(1));
    assert_eq!(record::current(None, None), None);
    assert_eq!(record::next_sector(record::current(r(1), r(2))), 0);
    assert_eq!(record::next_sector(None), 0);
}

#[test]
fn a_plan_needs_a_commit_part_and_disjoint_writable_parts() {
    let part = |offset, len| Part { offset, len, crc32: 0, md5: [0; 16] };
    let ok = [part(0, 0x1000), part(0x1000, 0x5000), part(0x10000, 0x1000)];
    let p = Plan::new(1, MAJOR, &ok).unwrap();
    assert_eq!((p.commit(), p.len()), (0, 3));
    let cases: [(&[Part], PlanError); 7] = [
        (&[], PlanError::Count),
        (&[part(0, 0x6000)], PlanError::NoCommit),
        (&[part(0x1000, 0x1000)], PlanError::NoCommit),
        (&[part(0, 0x1000), part(0x800, 0x1000)], PlanError::Range),
        (&[part(0, 0x1000), part(0, 0x2000)], PlanError::Overlap),
        (&[part(0, 0x1000), part(0x7F_F000, 0x2000)], PlanError::Range),
        (&[part(0, 0x1000), part(0x2000, 2)], PlanError::Range),
    ];
    for (parts, e) in cases {
        assert_eq!(Plan::new(1, MAJOR, parts), Err(e), "{parts:?}");
    }
    assert_eq!(Plan::new(1, MAJOR, &[part(0, 0x1000); MAX_PARTS + 1]), Err(PlanError::Count));
    let _ = LAYOUT;
}

#[test]
fn diag_prints_one_record() {
    let mut sim = Sim::new(A, B);
    let (m, _) = boot(&mut sim);
    let line = std::format!("{}", m.diag());
    assert_eq!(
        line,
        "c6mgr state=running via=installed fw=0x0000b0b0 seen=0x0000b0b0 link=1 hung=0 sessions=1 tries=1 rom=1 \
         mismatch=2 written=3 ok=1 fail=0 resets=0 rehs=0 supp=0 reason=-"
    );
}
