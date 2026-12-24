//! The manager's scenarios on the A/B model (`sim`): a normal boot does no ROM entry, a rollback only flips the
//! selector, the recovery image goes into the target's slot only, the right image is never rewritten, trial and GOOD,
//! the bounds.
extern crate std;
use super::sim::*;
use super::*;

const MAX: usize = 200;

/// One P4 boot: the manager from the record on "flash", run to rest; then the P4's pair GOOD (`pair_good`) when
/// `good`, run to rest too.
fn boot(s: &mut Sim, good: bool) -> (Manager, Action) {
    s.new_boot();
    let mut m = Manager::new(s.record());
    let a = s.start(&mut m);
    let mut rest = drive(&mut m, s, a, MAX);
    if good && let Some(a) = m.pair_good() {
        rest = drive(&mut m, s, a, MAX);
    }
    (m, rest)
}

fn running(s: &Sim) -> Option<(u32, u8)> {
    match s.mode {
        Mode::Running { fw, slot } => Some((fw, slot)),
        _ => None,
    }
}

#[test]
fn a_normal_boot_with_the_pair_running_does_no_rom_entry() {
    for slot in [0, 1] {
        let (a, b) = if slot == 0 { (Cell::Whole(T), Cell::Whole(O)) } else { (Cell::Whole(O), Cell::Whole(T)) };
        let mut s = Sim::new(a, b, Some(slot), slot);
        let (m, rest) = boot(&mut s, true);
        assert_eq!(rest, Action::Idle);
        assert_eq!((m.diag().state, m.diag().via), (State::Running, Via::Hello));
        assert_eq!((s.boot_resets, s.boot_writes.len()), (0, 0), "no ROM entry, no write");
        // without a HELLO, the UART ID (right image, right slot) is enough
        s.hello_ok = false;
        let (m, _) = boot(&mut s, true);
        assert_eq!((m.diag().via, s.boot_resets), (Via::Uart, 0));
    }
}

#[test]
fn a_rollback_flips_the_selector_and_writes_no_image() {
    // P4 rolled back to slot B; the C6 still runs the other pair from slot A, slot B still holds this pair's image
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    let (m, rest) = boot(&mut s, true);
    assert_eq!(rest, Action::Idle);
    assert_eq!(s.boot_writes, [0x9000], "only the selector, into the sector not in use");
    assert_eq!(running(&s), Some((T, 1)));
    assert_eq!(s.slots[0], Cell::Whole(O), "the other slot keeps its image");
    assert_eq!((m.diag().via, m.diag().rescue, m.diag().link_up), (Via::Installed, false, true));
    assert!(s.record().is_some_and(|(_, r)| !r.installing()), "the record is clear again");
    // the next boot: no ROM entry
    let (_, _) = boot(&mut s, true);
    assert_eq!(s.boot_resets, 0);
}

#[test]
fn a_bad_slot_gets_the_recovery_image_in_that_slot_only() {
    for bad in [Cell::Erased, Cell::Torn, Cell::Whole(O)] {
        let mut s = Sim::new(Cell::Whole(O), bad, Some(0), 1);
        let (m, rest) = boot(&mut s, true);
        assert_eq!(rest, Action::Idle, "{bad:?}");
        assert_eq!(s.boot_writes, [0x40_0000, 0x9000], "the kernel into slot B, then the selector");
        assert_eq!(s.slots[0], Cell::Whole(O), "slot A, the rollback pair's image, untouched");
        assert_eq!(running(&s), Some((R, 1)));
        assert!(m.diag().rescue, "the console says the C6 runs on c6rec");
        // the next boot accepts the recovery image without a ROM entry; the full image is #640's
        let (m, _) = boot(&mut s, true);
        assert_eq!((s.boot_resets, m.diag().rescue), (0, true));
    }
}

/// The selector record names what the slot holds: the target, or the recovery image once it was written there.
#[test]
fn the_selector_record_names_the_image_in_the_slot() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.new_boot();
    let mut m = Manager::new(s.record());
    let mut a = s.start(&mut m);
    assert_eq!(m.slot_fw_id(), T);
    let mut named = None;
    for _ in 0..MAX {
        if let Action::WriteSelector { .. } = a {
            named = Some(m.slot_fw_id());
        }
        match exec(&mut s, a) {
            Some(ev) => a = m.next(ev),
            None => break,
        }
    }
    assert_eq!(named, Some(R), "the selector after the recovery kernel names c6rec's fw_id");
}

/// The first bench image's report-only manager stops before the first action that writes or holds the C6: on a boot
/// that needs the recovery image, nothing on either flash changed when it stops.
#[test]
fn a_report_only_run_stops_before_anything_is_written() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.new_boot();
    let mut m = Manager::new(s.record());
    let mut a = s.start(&mut m);
    for _ in 0..MAX {
        if a.mutates() {
            break;
        }
        match exec(&mut s, a) {
            Some(ev) => a = m.next(ev),
            None => break,
        }
    }
    assert!(matches!(a, Action::WriteRecord { .. }), "the install marker is the first write: {a:?}");
    assert!(s.boot_writes.is_empty() && s.record().is_none(), "no C6 write, no sysdata record");
    assert!(!Action::Release.mutates() && !Action::Md5(target(0).stage).mutates() && Action::Hold.mutates());
}

#[test]
fn the_right_image_hung_or_crash_looping_is_never_rewritten() {
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    s.hung = true;
    let (m, _) = boot(&mut s, true);
    assert_eq!((s.boot_resets, s.boot_writes.len()), (1, 0), "one ROM check, nothing written");
    assert!(m.diag().hung);
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    (s.hello_ok, s.watchdog) = (false, true);
    let (m, _) = boot(&mut s, true);
    assert_eq!(s.boot_writes.len(), 0, "a watchdog reset is checked in the ROM, not rewritten");
    assert!(m.diag().hung);
}

#[test]
fn without_a_recovery_bundle_the_c6_keeps_what_it_has() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.no_rescue = true;
    let (m, rest) = boot(&mut s, true);
    assert_eq!(s.boot_writes.len(), 0);
    assert_eq!((rest, m.diag().reason), (Action::Idle, Some("no_rescue")), "released onto its own flash");
    assert_eq!(running(&s), Some((O, 0)));
    // a bad c6rec (CRC) is refused before anything is erased
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.rescue_bad = true;
    let (m, _) = boot(&mut s, true);
    assert_eq!((s.boot_writes.len(), m.diag().reason), (0, Some("rescue_crc")));
}

#[test]
fn an_old_stage_is_rewritten_and_a_corrupt_selector_is_replaced() {
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    s.stage = Cell::Whole(u32::from(STAGE_OLD));
    s.hello_ok = false;
    s.uart_ok = false;
    let (_, rest) = boot(&mut s, true);
    assert_eq!((rest, s.boot_writes.as_slice()), (Action::Idle, &[0][..]), "the stage only");
    assert_eq!(running(&s), Some((T, 0)));
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    s.sel = [SelRec::Corrupt, SelRec::Absent];
    s.power_on();
    assert_eq!(s.mode, Mode::Dead, "the stage parks on a corrupt selector");
    let (_, rest) = boot(&mut s, true);
    assert_eq!((rest, s.boot_writes.as_slice()), (Action::Idle, &[0x8000][..]), "over the corrupt record");
    assert_eq!(running(&s), Some((T, 0)));
}

#[test]
fn no_manifest_releases_unchecked() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 0);
    s.no_manifest = true;
    let (m, rest) = boot(&mut s, true);
    assert_eq!((rest, m.diag().via, m.diag().reason), (Action::Idle, Via::Unchecked, Some("no_manifest")));
    assert_eq!((s.boot_resets, s.boot_writes.len()), (0, 0));
}

#[test]
fn a_trial_pair_gets_its_good_record_after_the_p4s_good() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    s.p4_trial = true;
    let (m, _) = boot(&mut s, false);
    assert_eq!(Sim::choice(s.sel), Some((1, true)), "the flip is TRIAL while the P4 is on trial");
    assert!(m.diag().good_due);
    assert!(s.record().is_some_and(|(_, r)| r.good_pending));
    // the P4 checked the C6 and wrote its own GOOD: the selector's GOOD follows in the same boot
    let mut m = m;
    let a = m.pair_good().expect("GOOD due");
    drive(&mut m, &mut s, a, MAX);
    assert_eq!(Sim::choice(s.sel), Some((1, false)));
    assert!(!m.diag().good_due && s.record().is_some_and(|(_, r)| !r.good_pending));
    assert_eq!(running(&s), Some((T, 1)));
    assert!(m.pair_good().is_none(), "nothing due any more");
}

#[test]
fn a_cut_between_the_p4_good_and_the_c6_good_is_finished_by_the_next_boot() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    s.p4_trial = true;
    let _ = boot(&mut s, false); // power lost before pair_good
    s.p4_trial = false; // the P4 wrote its GOOD; the C6's did not follow
    s.hello_ok = true;
    let (m, _) = boot(&mut s, true);
    assert_eq!(Sim::choice(s.sel), Some((1, false)), "the next boot's pair_good wrote GOOD");
    assert!(!m.diag().good_due);
    // and a TRIAL seen only on the UART line (another writer, #640) makes it due too
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.sel = [SelRec::Valid { slot: 0, trial: true, seq: 4 }, SelRec::Absent];
    s.power_on();
    s.hello_ok = false;
    let (_, _) = boot(&mut s, true);
    assert_eq!(Sim::choice(s.sel), Some((0, false)));
}

#[test]
fn failed_writes_are_tried_again_then_held_and_bounded_across_boots() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.write_fail_left = 1;
    let (m, rest) = boot(&mut s, true);
    assert_eq!((rest, m.diag().tries), (Action::Idle, 2), "the second try from a fresh ROM entry worked");
    assert_eq!(running(&s), Some((R, 1)));
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.write_fail_left = u32::MAX;
    for n in 1..=SESSIONS_PER_FW {
        let (m, rest) = boot(&mut s, true);
        assert_eq!(rest, Action::Hold, "boot {n}");
        assert_eq!(m.diag().sessions, n);
    }
    let (m, rest) = boot(&mut s, true);
    assert_eq!((rest, m.diag().reason), (Action::Hold, Some("exhausted")));
    assert_eq!(m.on_recovery(), Some(Recovery::Spent), "another restart ends the same way");
    assert_eq!(s.slots[0], Cell::Whole(O), "never the other slot, however often it failed");
}

#[test]
fn a_secured_or_silent_rom_releases_the_c6_onto_its_own_flash() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.secured = true;
    let (m, rest) = boot(&mut s, true);
    assert_eq!((rest, m.diag().reason, s.boot_writes.len()), (Action::Idle, Some("secure_boot"), 0));
    assert_eq!(running(&s), Some((O, 0)));
}

#[test]
fn a_runtime_reset_gets_a_rehandshake_never_a_rom_entry() {
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    let (mut m, _) = boot(&mut s, true);
    let a = m.c6_reset(10_000).unwrap();
    assert_eq!(a, Action::Hello);
    drive(&mut m, &mut s, a, MAX);
    assert!(m.c6_reset(11_000).is_none(), "inside the gap");
    assert_eq!(m.tick(15_000), Some(Action::Hello));
    assert_eq!(s.boot_resets, 0);
}

#[test]
fn the_diag_line_names_slot_rescue_and_good_due() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    let (m, _) = boot(&mut s, true);
    let line = std::format!("{}", m.diag());
    assert!(line.starts_with("c6mgr state=running via=installed fw=0x0000a0a0 slot=b seen="), "{line}");
    assert!(line.contains(" rescue=1 ") && line.contains(" good_due=0 "), "{line}");
}

/// The ROM check recognises the recovery image by an MD5 over its own length (the target's is longer): a slot and stage
/// holding c6rec, with no HELLO or ID, is the right image hung, not one to rewrite.
#[test]
fn the_recovery_image_is_recognised_by_its_own_length_and_not_rewritten() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(R), Some(1), 1);
    s.stage = Cell::Whole(u32::from(STAGE_REC));
    s.power_on();
    (s.hello_ok, s.uart_ok) = (false, false);
    let (m, _) = boot(&mut s, true);
    assert_eq!((s.boot_resets, s.boot_writes.len()), (1, 0), "one ROM check, nothing written");
    assert!(m.diag().hung && m.diag().rescue);
    // and a flip to a slot holding c6rec writes only the selector
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(R), Some(0), 1);
    s.stage = Cell::Whole(u32::from(STAGE_REC));
    s.power_on();
    let (_, _) = boot(&mut s, true);
    assert_eq!(s.boot_writes, [0x9000]);
}

/// A failed GOOD step is tried once per boot: every attempt is a ROM entry and a C6 reset.
#[test]
fn the_good_step_runs_at_most_once_per_boot() {
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    s.p4_trial = true;
    let (mut m, _) = boot(&mut s, false);
    s.rom_fail_left = 1;
    let a = m.pair_good().expect("GOOD due");
    drive(&mut m, &mut s, a, MAX);
    assert!(m.diag().good_due, "still due: the ROM refused");
    assert!(m.pair_good().is_none(), "not again this boot");
    let (m, _) = boot(&mut s, true);
    assert!(!m.diag().good_due, "the next boot finished it");
}

/// A recovery bundle that names the target's fw_id could never be told from it: it is no rescue.
#[test]
fn a_rescue_with_the_targets_identity_is_refused() {
    let mut m = Manager::new(None);
    let mut same = rescue(0);
    same.fw_id = T;
    let _ = m.start(Ok(target(0)), Some(same), false);
    assert!(m.rescue().is_none());
    let mut m = Manager::new(None);
    let _ = m.start(Ok(target(0)), Some(rescue(0)), false);
    assert_eq!(m.rescue().map(|r| r.fw_id), Some(R));
}

/// Decision (A): the P4 GOOD gate. A trial pair passes only when its C6 image proved itself at rest; the c6rec image,
/// a hung image, a hold, an unchecked release and a check still running give no GOOD (the stage then rolls back).
#[test]
fn the_good_gate_opens_only_on_the_proven_pair() {
    use crate::c6gate::{Closed, Gate};
    let gate = |s: &mut Sim| boot(s, false).0.gate();
    // the pass paths: HELLO, the ID line, a selector flip confirmed by HELLO
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    assert_eq!(gate(&mut s), Gate::Open, "hello");
    s.hello_ok = false;
    assert_eq!(gate(&mut s), Gate::Open, "uart");
    let mut s = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    assert_eq!(gate(&mut s), Gate::Open, "flipped and confirmed");
    // the roll-back paths
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    assert_eq!(gate(&mut s), Gate::Closed(Closed::Rescue));
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    s.hung = true;
    assert_eq!(gate(&mut s), Gate::Closed(Closed::Hung));
    let mut s = Sim::new(Cell::Whole(T), Cell::Erased, Some(0), 0);
    (s.hello_ok, s.watchdog) = (false, true);
    assert_eq!(gate(&mut s), Gate::Closed(Closed::Hung), "an ID line from a watchdog reset proves nothing");
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.write_fail_left = u32::MAX;
    assert_eq!(gate(&mut s), Gate::Closed(Closed::Held));
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.secured = true;
    assert_eq!(gate(&mut s), Gate::Closed(Closed::Unchecked));
    // no manifest: the C6 is no condition
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 0);
    s.no_manifest = true;
    assert_eq!(gate(&mut s), Gate::Open);
}

/// Before the manager comes to rest the gate waits, at every step of a boot check (the bound is `c6gate::decide`'s).
#[test]
fn the_good_gate_waits_while_the_manager_works() {
    use crate::c6gate::Gate;
    let mut s = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    s.new_boot();
    let mut m = Manager::new(s.record());
    let mut a = s.start(&mut m);
    let mut steps = 0;
    while !matches!(a, Action::Idle | Action::Hold) {
        assert_eq!(m.gate(), Gate::Wait, "at {a:?}");
        a = m.next(exec(&mut s, a).unwrap());
        steps += 1;
        assert!(steps < MAX);
    }
    assert_ne!(m.gate(), Gate::Wait, "a verdict at rest");
}

/// Review H1: a slot that carries a manifest which gives no target (corrupt, another version, no booted slot) is
/// released unchecked, and a trial of it gets no GOOD; only a slot without a manifest has no C6 condition.
#[test]
fn a_manifest_that_gives_no_target_closes_the_good_gate() {
    use crate::c6gate::{Closed, Gate};
    for why in ["bad_manifest", "no_slot", "plan_kernel"] {
        let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
        (s.p4_trial, s.no_target) = (true, Some(why));
        let (m, rest) = boot(&mut s, false);
        assert_eq!((rest, s.boot_resets, s.boot_writes.len()), (Action::Idle, 0, 0), "{why}: released, untouched");
        assert_eq!(m.gate(), Gate::Closed(Closed::Unchecked), "{why}");
    }
}

/// Review M1: after a P4-only update both C6 slots can hold the same fw_id, and HELLO does not name the slot. The
/// ID line does: the selector moves to the paired slot before the pair counts as proven, or the next update would
/// overwrite the slot the selector boots.
#[test]
fn the_same_image_in_the_other_slot_flips_the_selector() {
    use crate::c6gate::Gate;
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(T), Some(0), 1);
    s.p4_trial = true;
    let (m, _) = boot(&mut s, false);
    assert_eq!(s.boot_writes, [0x9000], "only the selector");
    assert_eq!(running(&s), Some((T, 1)));
    assert_eq!(m.gate(), Gate::Open);
    // the same with the recovery image in both: the selector still follows the P4's slot
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(R), Some(0), 1);
    s.stage = Cell::Whole(u32::from(STAGE_REC));
    s.power_on();
    let (m, _) = boot(&mut s, false);
    assert_eq!((s.boot_writes.as_slice(), running(&s)), (&[0x9000][..], Some((R, 1))));
    assert!(m.diag().rescue);
}

/// A HELLO alone proves no slot: with no ID line the ROM check does, and writes nothing when all is right.
#[test]
fn a_hello_without_an_id_line_is_settled_by_the_rom_check() {
    use crate::c6gate::Gate;
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.uart_ok = false;
    let (m, _) = boot(&mut s, false);
    assert_eq!((s.boot_resets, s.boot_writes.len()), (1, 0));
    assert_eq!((m.diag().hung, m.gate()), (false, Gate::Open));
}
