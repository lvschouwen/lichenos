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
    let t = m.auto_repair().expect("the first rest on c6rec");
    assert_eq!(t, target_fw(0, T), "the working pair's own image");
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
    assert!(m.auto_repair().is_some());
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
    assert!(m.auto_repair().is_some());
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
    assert!(m.auto_repair().is_some(), "and at rest it comes");
}

#[test]
fn the_card_path_names_the_fw_id() {
    assert_eq!(&card_path(0xcf56_7b09), b"/c6/cf567b09.c6img");
    assert_eq!(&card_path(0), b"/c6/00000000.c6img");
    assert_eq!(&card_path(u32::MAX), b"/c6/ffffffff.c6img");
    let p = card_path(0x0123_abcd);
    let p = core::str::from_utf8(&p).unwrap();
    assert_eq!(crate::jobpath::path_ok(p), Ok(p), "a path the storage jobs take");
    assert_eq!(p.len(), CARD_PATH_LEN);
}
