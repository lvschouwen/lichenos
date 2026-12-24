//! The full-image install (#734): a new pair streamed into the other C6 slot while the working pair runs, then the
//! paired P4 slot's trial boot, its GOOD and a rollback, all on the A/B model (`sim`), with a cut at every step.
extern crate std;
use super::sim::*;
use super::*;

const MAX: usize = 200;

fn boot(s: &mut Sim, good: bool) -> Manager {
    s.new_boot();
    let mut m = Manager::new(s.record());
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, s, a, MAX), Action::Idle);
    if good && let Some(a) = m.pair_good() {
        drive(&mut m, s, a, MAX);
    }
    m
}

fn running(s: &Sim) -> Option<(u32, u8)> {
    match s.mode {
        Mode::Running { fw, slot } => Some((fw, slot)),
        _ => None,
    }
}

/// The working pair T from C6 slot A (P4 slot a, GOOD), the other slot holding an old pair.
fn working() -> (Sim, Manager) {
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    let m = boot(&mut s, true);
    assert_eq!(m.diag().state, State::Running);
    (s, m)
}

fn install(s: &mut Sim, m: &mut Manager, t: Target) -> Action {
    s.boot_writes.clear();
    let a = m.install(t).expect("an install from rest");
    drive(m, s, a, MAX)
}

#[test]
fn an_install_writes_only_the_other_slot_and_the_working_pair_runs_on() {
    let (mut s, mut m) = working();
    let sel = s.sel;
    assert_eq!(install(&mut s, &mut m, target_fw(1, N)), Action::Idle);
    assert_eq!(s.slots, [Cell::Whole(T), Cell::Whole(N)]);
    assert_eq!(s.boot_writes, [SLOT_AT[1]], "the slot's kernel only: no stage, no selector");
    assert_eq!(s.sel, sel, "the selector still names the working slot");
    assert_eq!(running(&s), Some((T, 0)), "released onto the working pair");
    assert!(s.record().is_none_or(|(_, r)| !r.installing()), "no install record for the other slot");
    let d = m.diag();
    assert_eq!((d.state, d.up, d.up_slot, d.up_fw, d.link_up), (State::Running, Up::Done, 1, N, true));
    assert!(std::format!("{d}").ends_with(" up=done up_slot=b up_fw=0x0000c0c0 up_reason=-"), "{d}");
}

#[test]
fn the_installed_pair_trial_boots_gets_good_and_rolls_back_without_a_reflash() {
    let (mut s, mut m) = working();
    install(&mut s, &mut m, target_fw(1, N));
    // the P4 trial-boots its slot b, whose manifest names N: the selector moves to slot B as TRIAL, no image write
    (s.slot, s.pair, s.p4_trial) = (1, N, true);
    let mut m = boot(&mut s, false);
    assert_eq!(running(&s), Some((N, 1)));
    assert_eq!(s.boot_writes, [0x9000], "the selector only");
    assert!(m.diag().good_due);
    // GOOD withheld: the P4 rolls back to slot a; the selector moves back, again without a reflash
    (s.slot, s.pair, s.p4_trial) = (0, T, false);
    let _ = boot(&mut s, true);
    assert_eq!(running(&s), Some((T, 0)));
    assert_eq!(s.boot_writes.len(), 1, "the selector only: {:x?}", s.boot_writes);
    assert_eq!(s.slots, [Cell::Whole(T), Cell::Whole(N)], "both images stay");
    // the trial again, this time to GOOD: the selector's GOOD record follows the P4's
    (s.slot, s.pair, s.p4_trial) = (1, N, true);
    m = boot(&mut s, true);
    assert_eq!(Sim::choice(s.sel), Some((1, false)));
    assert!(!m.diag().good_due);
    // and a normal boot of the new pair does no ROM entry
    s.p4_trial = false;
    let _ = boot(&mut s, true);
    assert_eq!((s.boot_resets, s.boot_writes.len(), running(&s)), (0, 0, Some((N, 1))));
}

#[test]
fn an_install_is_refused_outside_rest_into_the_working_slot_or_onto_a_foreign_stage() {
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.new_boot();
    let mut m = Manager::new(s.record());
    assert_eq!(m.install(target_fw(1, N)), Err("busy"), "before the boot check");
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert_eq!(m.install(target_fw(0, N)), Err("active_slot"));
    // a stage of another link major than the working pair's is never written (it boots both pairs)
    s.stage = Cell::Whole(u32::from(STAGE_OLD));
    let other_major = Target { link_major: MAJOR + 1, ..target_fw(1, N) };
    assert_eq!(install(&mut s, &mut m, other_major), Action::Idle);
    assert_eq!((s.slots[1], s.boot_writes.len()), (Cell::Whole(O), 0));
    assert_eq!((m.diag().up, m.diag().up_reason), (Up::Failed, Some("stage_major")));
    assert_eq!(running(&s), Some((T, 0)));
    // without a pair of its own the manager knows no working slot
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.no_manifest = true;
    let mut m = boot(&mut s, true);
    assert_eq!(m.install(target_fw(1, N)), Err("no_target"));
}

#[test]
fn a_failed_or_abandoned_install_leaves_the_working_pair_and_a_quiet_next_boot() {
    let (mut s, mut m) = working();
    s.write_fail_left = 1;
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!((m.diag().up, m.diag().up_reason, s.slots[1]), (Up::Failed, Some("md5"), Cell::Torn));
    assert_eq!(running(&s), Some((T, 0)));
    // a source that gives up mid-write
    let a = m.install(target_fw(1, N)).unwrap();
    let mut a = a;
    while !matches!(a, Action::Stream(_)) {
        let ev = s.exec(a).unwrap();
        a = m.next(ev);
    }
    s.partial(a);
    let a = m.install_abort("upload_timeout").expect("an install runs");
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert_eq!((m.diag().up, m.diag().up_reason), (Up::Failed, Some("upload_timeout")));
    assert_eq!(m.install_abort("x"), None, "nothing to abort at rest");
    // the next boot of the working pair: no ROM entry, no write
    let _ = boot(&mut s, true);
    assert_eq!((s.boot_resets, s.boot_writes.len(), running(&s)), (0, 0, Some((T, 0))));
    // the torn slot's own P4 slot trial-boots: its check finds no image of its pair there, and the C6 gets the
    // recovery image in that slot (the working slot untouched); no GOOD gate opens for it
    (s.slot, s.pair, s.p4_trial) = (1, N, true);
    let m = boot(&mut s, false);
    assert_eq!(s.slots[0], Cell::Whole(T));
    assert!(m.diag().rescue);
    assert_ne!(m.gate(), crate::c6gate::Gate::Open);
}

#[test]
fn a_refused_rom_entry_is_tried_once_more_at_the_roms_rate() {
    let (mut s, mut m) = working();
    s.rom_fail_left = 1;
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!((m.diag().up, s.slots[1]), (Up::Done, Cell::Whole(N)));
    s.rom_fail_left = 2;
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!((m.diag().up, m.diag().up_reason), (Up::Failed, Some("sync")));
    assert_eq!(running(&s), Some((T, 0)));
}

/// A power cut at every step of an install: the next boot of the working pair does no ROM entry and no write, and
/// runs the working pair; the other slot holds the new image whole or nothing bootable of it.
#[test]
fn a_cut_at_any_step_of_an_install_leaves_a_quiet_working_pair() {
    for cut in 0.. {
        let (mut s, mut m) = working();
        let mut a = m.install(target_fw(1, N)).unwrap();
        let mut n = 0;
        let finished = loop {
            if n == cut {
                s.partial(a);
                break false;
            }
            n += 1;
            match s.exec(a) {
                Some(ev) => a = m.next(ev),
                None => break true,
            }
            assert!(n < MAX);
        };
        s.power_on();
        let _ = boot(&mut s, true);
        assert_eq!((s.boot_resets, s.boot_writes.len()), (0, 0), "cut {cut}: the next boot is quiet");
        assert_eq!(running(&s), Some((T, 0)), "cut {cut}");
        assert!(matches!(s.slots[1], Cell::Whole(N) | Cell::Whole(O) | Cell::Torn), "cut {cut}");
        if finished {
            assert_eq!(s.slots[1], Cell::Whole(N));
            break;
        }
    }
}

#[test]
fn a_source_matches_only_the_manifest_of_its_p4_slot() {
    let t = target_fw(1, N);
    let (stage, kernel) = (t.stage, crate::c6rom::Part { offset: SLOT_AT[0], ..t.kernel });
    assert_eq!(matches(&t, N, stage, kernel), Ok(()), "where the bundle puts a part does not matter");
    assert_eq!(matches(&t, T, stage, kernel), Err("fw_id"));
    assert_eq!(matches(&t, N, crate::c6rom::Part { md5: [0; 16], ..stage }, kernel), Err("stage"));
    assert_eq!(matches(&t, N, stage, crate::c6rom::Part { len: kernel.len - 4, ..kernel }), Err("kernel"));
    assert_eq!(matches(&t, N, stage, crate::c6rom::Part { crc32: 1, ..kernel }), Err("kernel"));
}

/// The working pair on c6rec (its slot lost the full image, no SD): the C6 runs the recovery image in slot A.
fn on_rescue() -> (Sim, Manager) {
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    let m = boot(&mut s, true);
    assert!(m.diag().rescue && running(&s) == Some((R, 0)));
    (s, m)
}

/// #734 recovery: with the C6 on c6rec in the working slot, an install of exactly the working pair's image repairs
/// that slot as a session (record first, selector checked, release rule), and the full image runs again.
#[test]
fn a_repair_puts_the_full_image_back_into_the_working_slot() {
    let (mut s, mut m) = on_rescue();
    assert_eq!(m.install(target_fw(0, N)), Err("not_paired"), "only the pair's own image");
    assert_eq!(install(&mut s, &mut m, target_fw(0, T)), Action::Idle);
    assert_eq!(s.slots, [Cell::Whole(T), Cell::Whole(O)], "the other slot untouched");
    assert_eq!(running(&s), Some((T, 0)));
    assert!(s.record().is_some_and(|(_, r)| !r.installing()), "the record is clear again");
    let d = m.diag();
    assert_eq!((d.up, d.rescue, d.state), (Up::Done, false, State::Running));
    // the next boot: the pair runs, no ROM entry
    let m = boot(&mut s, true);
    assert_eq!((s.boot_resets, m.diag().rescue), (0, false));
    // a working pair not on c6rec is never rewritten in place
    let (mut s, mut m) = working();
    assert_eq!(m.install(target_fw(0, T)), Err("active_slot"));
    assert_eq!(s.boot_writes.len(), 0);
    let _ = &mut s;
}

/// A repair that fails after the erase holds the C6 (the slot is torn; the rule), and the next boot's check puts c6rec
/// back; one that fails before the erase clears its record and leaves the C6 on c6rec.
#[test]
fn a_failed_repair_is_held_then_the_next_boot_restores_c6rec() {
    let (mut s, mut m) = on_rescue();
    s.write_fail_left = 1;
    assert_eq!(install(&mut s, &mut m, target_fw(0, T)), Action::Hold);
    assert_eq!((m.diag().state, s.slots[0]), (State::Held, Cell::Torn));
    assert!(s.record().is_some_and(|(_, r)| r.installing()));
    let m = boot(&mut s, true);
    assert_eq!(running(&s), Some((R, 0)));
    assert!(m.diag().rescue);
    assert_eq!(s.slots[1], Cell::Whole(O));
    // a ROM that never answers: nothing erased, the record cleared, c6rec runs on
    let (mut s, mut m) = on_rescue();
    s.rom_fail_left = 2;
    assert_eq!(install(&mut s, &mut m, target_fw(0, T)), Action::Idle);
    assert_eq!((m.diag().up, m.diag().up_reason), (Up::Failed, Some("sync")));
    assert!(s.record().is_some_and(|(_, r)| !r.installing()));
    assert_eq!(running(&s), Some((R, 0)));
}

/// A power cut at every step of a repair: three boots later the working slot runs the pair or c6rec, the other slot
/// is untouched and no record stays set.
#[test]
fn a_cut_at_any_step_of_a_repair_converges() {
    for cut in 0.. {
        let (mut s, mut m) = on_rescue();
        let mut a = m.install(target_fw(0, T)).unwrap();
        let mut n = 0;
        let finished = loop {
            if n == cut {
                s.partial(a);
                break false;
            }
            n += 1;
            match s.exec(a) {
                Some(ev) => a = m.next(ev),
                None => break true,
            }
            assert!(n < MAX);
        };
        s.power_on();
        for _ in 0..3 {
            let _ = boot(&mut s, true);
        }
        assert!(matches!(running(&s), Some((T | R, 0))), "cut {cut}: {:?}", s.mode);
        assert_eq!(s.slots[1], Cell::Whole(O), "cut {cut}");
        assert!(s.record().is_none_or(|(_, r)| !r.installing()), "cut {cut}");
        if finished {
            assert_eq!(running(&s), Some((T, 0)));
            break;
        }
    }
}

/// The same boot wrote c6rec (the working slot was torn) and then repairs it (bench row A): the boot's own erase does
/// not count as the repair's, so a repair that fails before its erase leaves the C6 on c6rec with the record clear; one
/// that fails after it is held; one that works runs the pair.
#[test]
fn a_repair_in_the_boot_that_wrote_c6rec() {
    let fresh = || {
        let mut s = Sim::new(Cell::Torn, Cell::Whole(O), Some(0), 0);
        let m = boot(&mut s, true);
        assert!(m.diag().rescue && running(&s) == Some((R, 0)), "c6rec written this boot");
        (s, m)
    };
    let (mut s, mut m) = fresh();
    install(&mut s, &mut m, target_fw(0, T));
    assert_eq!((running(&s), m.diag().up, m.diag().rescue), (Some((T, 0)), Up::Done, false));
    let (mut s, mut m) = fresh();
    s.rom_fail_left = 2;
    assert_eq!(install(&mut s, &mut m, target_fw(0, T)), Action::Idle);
    assert_eq!(running(&s), Some((R, 0)));
    assert!(s.record().is_some_and(|(_, r)| !r.installing()), "the record cleared again");
    let (mut s, mut m) = fresh();
    s.write_fail_left = 1;
    assert_eq!(install(&mut s, &mut m, target_fw(0, T)), Action::Hold);
    let _ = boot(&mut s, true);
    assert_eq!(running(&s), Some((R, 0)), "the next boot puts c6rec back");
}

/// review-734 M3: a check that ended unchecked (the ROM refused it) leaves the C6 on whatever its selector names, here
/// the very slot an install would write: no install then. And in a session the selector is read first: one that names
/// the slot to write, or cannot be read, stops the install before anything is erased.
#[test]
fn an_install_never_writes_the_slot_the_selector_names() {
    // P4 slot a boots; the C6 runs another pair from slot B; the ROM check's sync fails: released unchecked
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(1), 0);
    s.rom_fail_left = 1;
    let mut m = boot(&mut s, true);
    assert_eq!((m.diag().state, m.diag().via, running(&s)), (State::Running, Via::Unchecked, Some((O, 1))));
    assert_eq!(m.install(target_fw(1, N)), Err("unchecked"));
    // a checked pair whose selector moved to the other slot since (a bench write): read in the session, refused
    let (mut s, mut m) = working();
    s.sel = [SelRec::Valid { slot: 1, trial: false, seq: 7 }, SelRec::Absent];
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!((m.diag().up, m.diag().up_reason, s.slots[1]), (Up::Failed, Some("selected"), Cell::Whole(O)));
    assert!(s.boot_writes.is_empty());
    let (mut s, mut m) = working();
    s.sel = [SelRec::Corrupt, SelRec::Corrupt];
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!((m.diag().up_reason, s.slots[1]), (Some("selected"), Cell::Whole(O)), "an unreadable selector");
}

/// review-734 M4: while the P4 boots on trial (or the GOOD record is due) the other C6 slot is the rollback pair's:
/// no install into it.
#[test]
fn no_install_while_the_p4_pair_is_on_trial() {
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.p4_trial = true;
    s.sel = [SelRec::Valid { slot: 0, trial: true, seq: 1 }, SelRec::Absent];
    let mut m = boot(&mut s, false);
    assert!(m.diag().good_due);
    assert_eq!(m.install(target_fw(1, N)), Err("p4_trial"));
    assert_eq!(s.boot_writes.len(), 0);
    // GOOD done (the next boot, no longer on trial): allowed again
    s.p4_trial = false;
    let mut m = boot(&mut s, true);
    assert!(!m.diag().good_due);
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!(m.diag().up, Up::Done);
}

/// #734 owner directive: a stage neither pair accepts is rewritten from the image after the kernel, under an install
/// record, in the header-last order (one `WriteStage`), then checked whole; the working pair runs on it.
#[test]
fn an_install_rewrites_a_stage_neither_pair_accepts() {
    let (mut s, mut m) = working();
    s.stage = Cell::Whole(u32::from(STAGE_OLD));
    assert_eq!(install(&mut s, &mut m, target_fw(1, N)), Action::Idle);
    assert_eq!(s.boot_writes, [SLOT_AT[1], 0], "the kernel, then the stage");
    assert_eq!((s.stage, s.slots[1]), (Cell::Whole(u32::from(STAGE_OK)), Cell::Whole(N)));
    assert_eq!((m.diag().up, running(&s)), (Up::Done, Some((T, 0))));
    assert!(s.record().is_some_and(|(_, r)| !r.installing()), "the record is clear again");
    // the new pair's trial boot finds its stage: only the selector moves
    (s.slot, s.pair, s.p4_trial) = (1, N, true);
    let _ = boot(&mut s, false);
    assert_eq!((running(&s), s.boot_writes.len()), (Some((N, 1)), 1));
}

/// A stage write that fails holds the C6 (its stage is torn, the record set); the next boot's check writes the
/// recovery bundle's stage and the working pair runs again, without SD.
#[test]
fn a_failed_stage_write_is_recovered_by_the_next_boot() {
    let (mut s, mut m) = working();
    s.stage = Cell::Whole(u32::from(STAGE_OLD));
    // the kernel stream works, the stage write fails
    let a = m.install(target_fw(1, N)).unwrap();
    let mut a = a;
    while !matches!(a, Action::WriteStage { .. }) {
        let ev = s.exec(a).unwrap();
        a = m.next(ev);
    }
    s.write_fail_left = 1;
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Hold);
    assert_eq!(s.stage, Cell::Torn);
    assert!(s.record().is_some_and(|(_, r)| r.installing()));
    let m = boot(&mut s, true);
    assert_eq!(s.stage, Cell::Whole(u32::from(STAGE_REC)));
    assert_eq!((running(&s), m.diag().rescue), (Some((T, 0)), false));
    assert!(s.record().is_some_and(|(_, r)| !r.installing()));
}

/// A power cut at every step of an install with a stage rewrite: three boots later the working pair runs from its own
/// slot on a whole stage (the new one or the recovery bundle's) and no record stays set.
#[test]
fn a_cut_at_any_step_of_a_stage_rewrite_converges() {
    for cut in 0.. {
        let (mut s, mut m) = working();
        s.stage = Cell::Whole(u32::from(STAGE_OLD));
        let mut a = m.install(target_fw(1, N)).unwrap();
        let mut n = 0;
        let finished = loop {
            if n == cut {
                s.partial(a);
                break false;
            }
            n += 1;
            match s.exec(a) {
                Some(ev) => a = m.next(ev),
                None => break true,
            }
            assert!(n < MAX);
        };
        s.power_on();
        for _ in 0..3 {
            let _ = boot(&mut s, true);
        }
        assert_eq!(running(&s), Some((T, 0)), "cut {cut}: {:?} stage {:?}", s.mode, s.stage);
        assert!(matches!(s.stage, Cell::Whole(_)), "cut {cut}");
        assert!(s.record().is_none_or(|(_, r)| !r.installing()), "cut {cut}");
        if finished {
            assert_eq!(s.stage, Cell::Whole(u32::from(STAGE_OK)));
            break;
        }
    }
}

/// The usual badge runs c6rec's stage (the boot check accepts it for any pair): an install whose image brings a
/// newer stage still writes it, header last, and the working pair and the new pair's trial boot run on it.
#[test]
fn an_install_replaces_the_c6rec_stage_with_the_pairs_own() {
    let (mut s, mut m) = working();
    s.stage = Cell::Whole(u32::from(STAGE_REC));
    assert_eq!(install(&mut s, &mut m, target_fw(1, N)), Action::Idle);
    assert_eq!(s.boot_writes, [SLOT_AT[1], 0], "the kernel, then the stage");
    assert_eq!((s.stage, m.diag().up, running(&s)), (Cell::Whole(u32::from(STAGE_OK)), Up::Done, Some((T, 0))));
    // the stage the install found was already the pair's: nothing more is written
    install(&mut s, &mut m, target_fw(1, N));
    assert_eq!(s.boot_writes, [SLOT_AT[1]]);
}

/// The new pair's own stage generation.
const STAGE_NEW: u8 = 3;

/// A badge on c6rec's stage installs pair N, which brings a stage of its own: written, and recorded.
fn installed_with_own_stage(rescue: bool) -> (Sim, Manager) {
    let (mut s, mut m) = working();
    s.stage = Cell::Whole(u32::from(STAGE_REC));
    s.no_rescue = !rescue;
    if !rescue {
        m = boot(&mut s, true);
    }
    install(&mut s, &mut m, target_staged(1, N, STAGE_NEW));
    assert_eq!((m.diag().up, s.stage), (Up::Done, Cell::Whole(u32::from(STAGE_NEW))));
    let st = s.record().and_then(|(_, r)| r.stage).expect("the stage is recorded");
    assert_eq!(st.link_major, MAJOR);
    (s, m)
}

/// review-734 M1/M2: pairs with stages of their own. After the install wrote N's stage, N's trial boot and the
/// rollback to T both move only the selector: T accepts the stage the P4 recorded (same link major), with and without
/// c6rec.
#[test]
fn a_rollback_keeps_the_recorded_stage_of_the_other_pair() {
    for rescue in [true, false] {
        let (mut s, _) = installed_with_own_stage(rescue);
        (s.slot, s.pair, s.pair_stage, s.p4_trial) = (1, N, STAGE_NEW, true);
        let _ = boot(&mut s, false);
        assert_eq!(running(&s), Some((N, 1)), "c6rec {rescue}");
        assert!(
            matches!(s.boot_writes[..], [0x8000 | 0x9000]),
            "c6rec {rescue}: the selector only: {:x?}",
            s.boot_writes
        );
        // GOOD withheld: the P4 rolls back to slot a, whose manifest names stage STAGE_OK
        (s.slot, s.pair, s.pair_stage, s.p4_trial) = (0, T, STAGE_OK, false);
        let _ = boot(&mut s, true);
        assert_eq!(running(&s), Some((T, 0)), "c6rec {rescue}");
        assert_eq!(s.boot_writes.len(), 1, "c6rec {rescue}: the selector only: {:x?}", s.boot_writes);
        assert_eq!(s.stage, Cell::Whole(u32::from(STAGE_NEW)), "c6rec {rescue}: the stage stays");
    }
}

/// A cut between the stage write and the record's clear: the record (set before the write) names the new stage, so
/// the next boot's ROM check accepts it and writes no stage.
#[test]
fn a_cut_between_the_stage_write_and_the_clear_keeps_the_stage() {
    let (mut s, mut m) = working();
    s.stage = Cell::Whole(u32::from(STAGE_REC));
    let mut a = m.install(target_staged(1, N, STAGE_NEW)).unwrap();
    let mut seen_stage = false;
    loop {
        seen_stage |= matches!(a, Action::WriteStage { .. });
        if seen_stage && matches!(a, Action::WriteRecord { .. }) {
            s.partial(a); // the clear torn
            break;
        }
        let ev = s.exec(a).expect("runs to the clear");
        a = m.next(ev);
    }
    assert!(s.record().is_some_and(|(_, r)| r.installing() && r.stage.is_some()));
    s.power_on();
    let _ = boot(&mut s, true);
    assert_eq!((running(&s), s.stage), (Some((T, 0)), Cell::Whole(u32::from(STAGE_NEW))));
    assert!(!s.boot_writes.contains(&0), "no stage write: {:x?}", s.boot_writes);
    assert!(s.record().is_some_and(|(_, r)| !r.installing() && r.stage.is_some()), "cleared, the stage kept");
}

/// A missing record names no stage: a pair whose stage the C6 does not run gets c6rec's (with c6rec), or the C6 is
/// left as it is (without).
#[test]
fn without_the_record_the_stage_is_c6recs_or_left_alone() {
    let (mut s, _) = installed_with_own_stage(true);
    s.sectors = [[0xFF; super::record::LEN]; 2];
    let m = boot(&mut s, true);
    let _ = m;
    assert_eq!(running(&s), Some((T, 0)));
    // T's manifest stage is STAGE_OK: the record gone, the C6's stage is rewritten from c6rec
    let mut s2 = s.clone();
    s2.pair_stage = STAGE_OK;
    s2.stage = Cell::Whole(u32::from(STAGE_NEW));
    s2.hello_ok = false;
    s2.uart_ok = false;
    let _ = boot(&mut s2, true);
    assert_eq!(s2.stage, Cell::Whole(u32::from(STAGE_REC)));
    let (mut s, _) = installed_with_own_stage(false);
    s.sectors = [[0xFF; super::record::LEN]; 2];
    s.hello_ok = false;
    s.uart_ok = false;
    let m = boot(&mut s, true);
    assert_eq!((m.diag().reason, s.stage), (Some("no_rescue"), Cell::Whole(u32::from(STAGE_NEW))));
}

/// #988: an update on a badge whose C6 runs c6rec goes into the other slot like any update. c6rec stays in the working
/// slot and runs on until the new P4 slot boots, whose check then moves the selector to the new pair.
#[test]
fn an_update_on_c6rec_writes_the_other_slot_and_the_new_pair_runs() {
    let (mut s, mut m) = on_rescue();
    assert_eq!((m.install_slot(true), m.install_slot(false)), (Ok(1), Ok(0)), "an update, and the repair");
    assert_eq!(install(&mut s, &mut m, target_staged(1, N, STAGE_NEW)), Action::Idle);
    assert_eq!((s.slots, &s.boot_writes[..]), ([Cell::Whole(R), Cell::Whole(N)], &[SLOT_AT[1], 0][..]));
    assert_eq!(running(&s), Some((R, 0)), "c6rec runs on, on the new stage");
    assert!(s.record().is_some_and(|(_, r)| !r.installing()));
    let d = m.diag();
    assert_eq!((d.state, d.up, d.up_slot, d.up_fw, d.rescue), (State::Running, Up::Done, 1, N, true));
    let installed = s.clone();
    // the P4's trial boot of the new pair
    (s.slot, s.pair, s.pair_stage, s.p4_trial) = (1, N, STAGE_NEW, true);
    let m = boot(&mut s, true);
    assert_eq!((running(&s), Sim::choice(s.sel)), (Some((N, 1)), Some((1, false))), "GOOD like any pair");
    assert!(!m.diag().rescue && s.boot_writes.iter().all(|a| matches!(a, 0x8000 | 0x9000)), "{:x?}", s.boot_writes);
    // GOOD withheld: back on the old pair with c6rec, whose repair is still possible
    s = installed;
    (s.slot, s.pair, s.pair_stage, s.p4_trial) = (1, N, STAGE_NEW, true);
    let _ = boot(&mut s, false);
    (s.slot, s.pair, s.pair_stage, s.p4_trial) = (0, T, STAGE_OK, false);
    let mut m = boot(&mut s, true);
    assert_eq!((running(&s), m.diag().rescue, m.install_slot(false)), (Some((R, 0)), true, Ok(0)));
    install(&mut s, &mut m, target_fw(0, T));
    assert_eq!((running(&s), s.slots), (Some((T, 0)), [Cell::Whole(T), Cell::Whole(N)]));
}

/// The boot check wrote c6rec's stage, and an update in the same boot wrote its own over it: the record names that one, so
/// the old pair takes it after a rollback without a session of its own.
#[test]
fn the_stage_of_an_update_is_known_after_c6recs_was_written_in_the_same_boot() {
    let mut s = Sim::new(Cell::Torn, Cell::Whole(O), Some(0), 0);
    s.stage = Cell::Torn;
    let mut m = boot(&mut s, true);
    assert!(m.diag().rescue && s.boot_writes.contains(&0), "the session wrote c6rec's stage: {:x?}", s.boot_writes);
    install(&mut s, &mut m, target_staged(1, N, STAGE_NEW));
    assert_eq!(m.diag().up, Up::Done);
    let named = s.record().and_then(|(_, r)| r.stage).map(|r| r.md5);
    assert_eq!(named, Some(target_staged(1, N, STAGE_NEW).stage.md5));
    // the P4 goes back to the old pair: nothing but the selector is written
    (s.slot, s.pair, s.pair_stage, s.p4_trial) = (1, N, STAGE_NEW, true);
    let _ = boot(&mut s, false);
    (s.slot, s.pair, s.pair_stage, s.p4_trial) = (0, T, STAGE_OK, false);
    let m = boot(&mut s, true);
    assert!(m.diag().rescue && !s.boot_writes.contains(&0), "the stage written once more: {:x?}", s.boot_writes);
}

/// The slot rule beside the other refusals: off c6rec every install takes the other slot; on trial an update waits,
/// the repair does not; without a pair of its own nothing is written.
#[test]
fn the_slot_of_an_install() {
    let (_, m) = working();
    assert_eq!((m.install_slot(true), m.install_slot(false)), (Ok(1), Ok(1)));
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    s.p4_trial = true;
    let mut m = boot(&mut s, false);
    assert_eq!((m.install_slot(true), m.install_slot(false)), (Err("p4_trial"), Ok(0)));
    assert_eq!(m.on_recovery(), Some(Recovery::Held), "no update starts here, so the advice is a restart");
    let _ = m.install(target_fw(0, T)).unwrap();
    assert_eq!((m.install_slot(true), m.install_slot(false)), (Err("busy"), Err("busy")));
    s.no_manifest = true;
    let m = boot(&mut s, true);
    assert_eq!((m.install_slot(true), m.install_slot(false)), (Err("no_target"), Err("no_target")));
}

/// An update on c6rec that fails or is cut, at every step: the working slot is never touched, and the old pair comes
/// back to c6rec with the record clear, ready for the repair or for another try.
#[test]
fn a_failed_or_cut_update_on_c6rec_leaves_c6rec_running() {
    let (mut s, mut m) = on_rescue();
    s.write_fail_left = 1;
    install(&mut s, &mut m, target_staged(1, N, STAGE_NEW));
    assert_eq!((m.diag().up, running(&s), s.slots[0]), (Up::Failed, Some((R, 0)), Cell::Whole(R)));
    assert_eq!((m.install_slot(true), m.install_slot(false)), (Ok(1), Ok(0)));
    install(&mut s, &mut m, target_staged(1, N, STAGE_NEW));
    assert_eq!((m.diag().up, s.slots), (Up::Done, [Cell::Whole(R), Cell::Whole(N)]));
    for cut in 0.. {
        let (mut s, mut m) = on_rescue();
        let mut a = m.install(target_staged(1, N, STAGE_NEW)).unwrap();
        let mut n = 0;
        let finished = loop {
            if n == cut {
                s.partial(a);
                break false;
            }
            n += 1;
            match s.exec(a) {
                Some(ev) => a = m.next(ev),
                None => break true,
            }
            assert!(n < MAX);
        };
        s.power_on();
        for _ in 0..2 {
            m = boot(&mut s, true);
        }
        assert_eq!((running(&s), s.slots[0], m.diag().rescue), (Some((R, 0)), Cell::Whole(R), true), "cut {cut}");
        assert!(s.record().is_none_or(|(_, r)| !r.installing()), "cut {cut}");
        assert_eq!((m.install_slot(true), m.install_slot(false)), (Ok(1), Ok(0)), "cut {cut}");
        if finished {
            break;
        }
    }
}
