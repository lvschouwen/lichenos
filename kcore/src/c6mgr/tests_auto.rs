//! The repair from the card (#938): once per boot, on c6rec only, the GOOD gate waiting for it, on the A/B model.
extern crate std;
use super::sim::*;
use super::*;
use crate::c6gate::{Closed, Gate};

const MAX: usize = 200;

/// A boot of P4 slot a whose C6 slot A holds c6rec: the boot check comes to rest on it. `armed`: a kernel with the card.
fn on_rescue(trial: bool, armed: bool) -> (Sim, Manager) {
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    s.p4_trial = trial;
    s.new_boot();
    let mut m = Manager::new(s.record());
    if armed {
        m.arm_auto();
    }
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert!(m.diag().rescue);
    (s, m)
}

#[test]
fn on_c6rec_the_repair_comes_once_and_puts_the_pair_back() {
    let (mut s, mut m) = on_rescue(true, true);
    assert_eq!(m.gate(), Gate::Wait, "the trial's gate waits for the repair");
    assert_eq!(m.auto_repair(), Some(Ok(T)), "the first rest on c6rec: the working pair's own image");
    let t = target_fw(0, T);
    assert_eq!(m.auto_repair(), None, "once");
    assert_eq!(m.gate(), Gate::Wait, "still waiting while it runs");
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    m.auto_over();
    assert_eq!(s.slots, [Cell::Whole(T), Cell::Whole(O)]);
    let d = m.diag();
    assert_eq!((d.up, d.rescue, d.state), (Up::Done, false, State::Running));
    assert_eq!(m.gate(), Gate::Open, "the pair proved itself after the repair");
    assert_eq!(m.auto_repair(), None);
}

/// A missing file or a bundle that does not match: no install began, the C6 stays on c6rec and the gate closes on it;
/// nothing comes again this boot.
#[test]
fn a_repair_that_never_began_leaves_c6rec_and_does_not_retry() {
    let (mut s, mut m) = on_rescue(true, true);
    assert!(matches!(m.auto_repair(), Some(Ok(_))));
    let writes = s.boot_writes.len();
    m.auto_over(); // the kernel's end: `sd_read`, `fw_id`, `kernel`, ...
    assert_eq!(m.gate(), Gate::Closed(Closed::Rescue));
    assert_eq!(m.auto_repair(), None, "no second try this boot");
    assert_eq!((s.boot_writes.len(), m.diag().rescue), (writes, true));
    // the next boot tries once more
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert!(matches!(m.auto_repair(), Some(Ok(_))));
}

#[test]
fn without_the_card_or_off_c6rec_nothing_changes() {
    // an image without fs: the gate closes on c6rec at once, as before #938
    let (_, mut m) = on_rescue(true, false);
    assert_eq!(m.gate(), Gate::Closed(Closed::Rescue));
    assert_eq!(m.auto_repair(), None);
    // a working pair on its own image: nothing to repair, the gate as before
    let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert_eq!((m.auto_repair(), m.diag().rescue), (None, false));
    // armed before the boot check is at rest: not yet
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    assert_eq!(m.auto_repair(), None, "the boot check has not run");
    let a = s.start(&mut m);
    drive(&mut m, &mut s, a, MAX);
    assert!(matches!(m.auto_repair(), Some(Ok(_))), "and at rest it comes");
}

#[test]
fn the_card_path_names_the_fw_id() {
    assert_eq!(&card_path(0xcf56_7b09), b"/sys/c6/cf567b09.c6img");
    assert_eq!(&card_path(0), b"/sys/c6/00000000.c6img");
    assert_eq!(&card_path(u32::MAX), b"/sys/c6/ffffffff.c6img");
    let p = card_path(0x0123_abcd);
    let p = core::str::from_utf8(&p).unwrap();
    assert_eq!(crate::jobpath::path_ok(p), Ok(p), "a path the storage jobs take");
    assert_eq!(p.len(), CARD_PATH_LEN);
}

/// review-938 HIGH-1: a card repair that fails past its erase (here a write that does not verify) is held for the boot;
/// the next boot puts c6rec back, releases the C6 onto it and does not try the card again for that fw_id, its gate
/// closing at once. A verified repair (`c6up`) clears the mark.
#[test]
fn a_card_repair_that_failed_past_its_erase_is_not_tried_again() {
    let (mut s, mut m) = on_rescue(true, true);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    s.write_fail_left = 1;
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Hold);
    m.auto_over();
    assert_eq!((m.diag().state, s.slots[0]), (State::Held, Cell::Torn));
    assert_eq!(s.record().and_then(|(_, r)| r.card_failed), Some(T), "marked before the erase");
    // the next boot: c6rec back in the slot and released, the mark kept, no card repair
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = s.start(&mut m);
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert_eq!((running(&s), m.diag().rescue), (Some((R, 0)), true), "released onto c6rec");
    assert_eq!(s.record().and_then(|(_, r)| r.card_failed), Some(T), "the boot's c6rec session keeps the mark");
    assert_eq!(m.gate(), Gate::Closed(Closed::Rescue), "nothing to wait for");
    assert_eq!(m.auto_repair(), Some(Err("card_failed")));
    assert_eq!(m.auto_repair(), None, "said once");
    // a repair by hand that verifies clears the mark, and a later boot may use the card again
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    assert_eq!((running(&s), m.diag().up), (Some((T, 0)), Up::Done));
    assert_eq!(s.record().and_then(|(_, r)| r.card_failed), None);
}

/// A card repair that ends before its erase (a ROM that never answers) changed nothing on the C6: no mark, so the
/// next boot may try the card again.
#[test]
fn a_card_repair_that_ended_before_its_erase_leaves_no_mark() {
    let (mut s, mut m) = on_rescue(true, true);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    s.rom_fail_left = 2;
    let a = m.install(t).unwrap();
    assert_eq!(drive(&mut m, &mut s, a, MAX), Action::Idle);
    m.auto_over();
    assert_eq!((m.diag().up_reason, running(&s)), (Some("sync"), Some((R, 0))));
    assert_eq!(s.record().and_then(|(_, r)| r.card_failed), None);
    // a record write that fails: nothing erased, no mark in memory either (a later record would persist it)
    let (mut s, mut m) = on_rescue(true, true);
    let t = target_fw(0, m.auto_repair().unwrap().unwrap());
    s.record_fail = true;
    let a = m.install(t).unwrap();
    drive(&mut m, &mut s, a, MAX);
    m.auto_over();
    assert_eq!(m.diag().up_reason, Some("record"));
    s.record_fail = false;
    let a = m.install(t).unwrap();
    assert!(matches!(a, Action::WriteRecord { record, .. } if record.card_failed.is_none()), "{a:?}");
}

fn running(s: &Sim) -> Option<(u32, u8)> {
    match s.mode {
        Mode::Running { fw, slot } => Some((fw, slot)),
        _ => None,
    }
}
