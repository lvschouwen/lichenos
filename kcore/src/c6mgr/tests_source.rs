//! The repair's three sources (#984) on the A/B model: the tail of the booted P4 slot, then two files on the card. The
//! kernel's part (`kernel/src/c6/mgr/cold.rs`) is `boot` below: it reads the source `auto_due` names, holds the bundle to
//! the manifest (`matches`) and its body to the pre-read, and only then installs.
extern crate std;
use super::sim::*;
use super::*;
use crate::c6gate::{Closed, Gate};
use std::vec::Vec;

const MAX: usize = 200;
const ORDER: [RepairSource; 3] = [RepairSource::Slot, RepairSource::System, RepairSource::Update];

/// What lies where a source looks: nothing (or no bundle), the bundle of `fw`, or that bundle with a body that is not
/// what its header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lies {
    Nothing,
    Bundle(u32),
    Damaged(u32),
}
use Lies::{Bundle, Damaged, Nothing};

/// C6 slot A holds c6rec, P4 slot a names pair `fw`: a first installation, or a pair that was lost.
fn on_c6rec(fw: u32) -> (Sim, Target) {
    let mut s = Sim::new(Cell::Whole(R), Cell::Whole(O), Some(0), 0);
    (s.p4_trial, s.pair) = (true, fw);
    (s, target_fw(0, fw))
}

/// The answer of a source: whether an install may begin.
fn readable(t: &Target, lies: Lies) -> bool {
    let (Bundle(fw) | Damaged(fw)) = lies else { return false };
    let b = target_fw(t.slot, fw);
    matches(t, fw, b.stage, b.kernel).is_ok() && lies == Bundle(fw)
}

/// One boot with `t` as the P4 slot's pair, cut after `cut` actions of the install when one is given: the sources it
/// asked, and the manager after it (None: cut).
pub(super) fn boot(
    s: &mut Sim,
    t: Target,
    lies: [Lies; 3],
    cut: Option<usize>,
) -> (Vec<RepairSource>, Option<Manager>) {
    s.new_boot();
    let mut m = Manager::new(s.record());
    m.arm_auto();
    let a = m.start(Ok(t), Some(rescue(t.slot)), s.p4_trial);
    assert_eq!(drive(&mut m, s, a, MAX), Action::Idle);
    let mut asked = Vec::new();
    while let Some(from) = m.auto_due() {
        assert_eq!(m.auto_repair(), Some(Ok(t.fw_id)));
        asked.push(from);
        if readable(&t, lies[from as usize]) {
            let mut a = m.install(t).unwrap();
            for _ in 0..cut.unwrap_or(0) {
                let Some(ev) = s.exec(a) else { break };
                a = m.next(ev);
            }
            if cut.is_some() && !matches!(a, Action::Idle | Action::Hold) {
                s.partial(a);
                return (asked, None);
            }
            drive(&mut m, s, a, MAX);
        }
        m.auto_over();
    }
    (asked, Some(m))
}

fn tries(s: &Sim) -> Option<(u32, u8)> {
    s.record().and_then(|(_, r)| r.card_tries)
}

pub(super) fn runs(s: &Sim) -> Option<u32> {
    match s.mode {
        Mode::Running { fw, .. } => Some(fw),
        _ => None,
    }
}

#[test]
fn each_source_alone_repairs_and_the_ones_before_it_cost_nothing() {
    let wrong = [Nothing, Bundle(O), Bundle(R), Damaged(T)];
    for (n, before) in (0..3).flat_map(|n| wrong.map(|w| (n, w))) {
        for after in [Nothing, Bundle(O), Bundle(T)] {
            let mut lies = [before; 3];
            lies[n] = Bundle(T);
            lies[n + 1..].fill(after);
            let (mut s, t) = on_c6rec(T);
            let (asked, m) = boot(&mut s, t, lies, None);
            let m = m.unwrap();
            assert_eq!(asked, ORDER[..=n], "{lies:?}: in order, up to the one that has it");
            assert_eq!((runs(&s), m.diag().rescue, m.gate()), (Some(T), false, Gate::Open), "{lies:?}");
            assert_eq!(tries(&s), None, "{lies:?}");
            // one image was written, and the next boot has nothing to repair
            assert_eq!(s.slots, [Cell::Whole(T), Cell::Whole(O)]);
            assert_eq!(boot(&mut s, t, lies, None).0, []);
        }
    }
}

#[test]
fn without_a_right_source_every_boot_asks_all_and_writes_nothing() {
    for lies in [[Nothing; 3], [Bundle(O), Damaged(T), Nothing], [Damaged(T); 3]] {
        let (mut s, t) = on_c6rec(T);
        for _ in 0..2 * SESSIONS_PER_FW {
            let (asked, m) = boot(&mut s, t, lies, None);
            assert_eq!(asked, ORDER, "{lies:?}: no try is used up");
            assert_eq!(m.unwrap().gate(), Gate::Closed(Closed::Rescue));
            assert_eq!((runs(&s), tries(&s), s.boot_writes.as_slice()), (Some(R), None, &[][..]), "{lies:?}");
        }
        // the owner copies the update's files to the card
        let (_, m) = boot(&mut s, t, [lies[0], lies[1], Bundle(T)], None);
        assert_eq!((runs(&s), m.unwrap().gate()), (Some(T), Gate::Open));
    }
}

/// An update that could not keep the new bundle in the slot may leave the old one there (#989): it is never installed
/// for the new pair.
#[test]
fn an_older_bundle_in_the_tail_is_passed_over_after_an_update() {
    let (mut s, new) = on_c6rec(N);
    let (asked, _) = boot(&mut s, new, [Bundle(T), Nothing, Bundle(N)], None);
    assert_eq!((asked.as_slice(), runs(&s)), (&ORDER[..], Some(N)));
    let (mut s, new) = on_c6rec(N);
    let (_, m) = boot(&mut s, new, [Bundle(T), Nothing, Nothing], None);
    assert_eq!((runs(&s), m.unwrap().gate()), (Some(R), Gate::Closed(Closed::Rescue)));
    assert_eq!(s.slots[0], Cell::Whole(R), "the older image was not written");
}

/// A cut at every action of a repair from the slot's tail: the following boots end with the whole pair, without a card.
#[test]
fn a_cut_at_any_step_of_the_repair_from_flash_is_made_good_without_a_card() {
    let lies = [Bundle(T), Nothing, Nothing];
    for stage in [STAGE_OK, STAGE_REC] {
        let mut cuts = 0;
        for cut in 0.. {
            let (mut s, t) = on_c6rec(T);
            s.stage = Cell::Whole(u32::from(stage));
            if boot(&mut s, t, lies, Some(cut)).1.is_some() {
                break;
            }
            cuts += 1;
            for _ in 0..2 {
                boot(&mut s, t, lies, None);
            }
            assert_eq!((runs(&s), s.slots[0], tries(&s)), (Some(T), Cell::Whole(T), None), "stage {stage} cut {cut}");
            assert!(s.record().is_none_or(|(_, r)| !r.installing()), "stage {stage} cut {cut}");
        }
        assert!(cuts >= 5, "record, ROM, selector, stage, stream: {cuts}");
    }
}

/// Once an install began, no other source is asked this boot: past the erase the C6 is held and the try counts; before
/// it (a ROM that does not answer) nothing changed, and another source would meet the same ROM.
#[test]
fn an_install_that_began_and_failed_ends_the_repair_for_the_boot() {
    let (mut s, t) = on_c6rec(T);
    s.write_fail_left = 1;
    let (asked, m) = boot(&mut s, t, [Bundle(T); 3], None);
    assert_eq!((asked.as_slice(), m.unwrap().diag().state), (&ORDER[..1], State::Held));
    assert_eq!(tries(&s), Some((T, 1)));
    let (mut s, t) = on_c6rec(T);
    s.rom_fail_left = 2;
    // the boot check needs no ROM here: the C6 says who it is
    let (asked, m) = boot(&mut s, t, [Bundle(T); 3], None);
    assert_eq!((asked.as_slice(), m.unwrap().diag().up_reason), (&ORDER[..1], Some("sync")));
    assert_eq!((runs(&s), tries(&s)), (Some(R), None));
}
