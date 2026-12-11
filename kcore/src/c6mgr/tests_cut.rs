//! A power cut at every step of every boot-time session (the flip, the recovery install with a stage rewrite, the GOOD
//! step): the next boots converge on a running C6 in the target's slot, the other slot is never touched, the C6 never
//! boots a torn image (the model's stage parks on it), and the sim's oracles hold throughout.
extern crate std;
use super::sim::*;
use super::*;

const MAX: usize = 200;

/// Boot once, cutting the power at action `cut` (None: no cut), with the P4's GOOD at the end when it got there.
fn boot_cut(s: &mut Sim, cut: Option<usize>) -> bool {
    s.new_boot();
    let mut m = Manager::new(s.record());
    let mut a = s.start(&mut m);
    let mut n = 0;
    let mut good_done = false;
    loop {
        if cut == Some(n) {
            s.partial(a);
            return false;
        }
        n += 1;
        match s.exec(a) {
            Some(ev) => a = m.next(ev),
            None if !good_done => match m.pair_good() {
                Some(g) => {
                    good_done = true;
                    a = g;
                }
                None => return true,
            },
            None => return true,
        }
        assert!(n < MAX);
    }
}

fn scenarios() -> std::vec::Vec<Sim> {
    let flip = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    let rescue = Sim::new(Cell::Whole(O), Cell::Erased, Some(0), 1);
    let mut rescue_stage = Sim::new(Cell::Erased, Cell::Whole(O), Some(1), 0);
    rescue_stage.stage = Cell::Whole(u32::from(STAGE_OLD));
    let mut trial = Sim::new(Cell::Whole(O), Cell::Whole(T), Some(0), 1);
    trial.p4_trial = true;
    // the selected slot itself is torn (the C6 parks): the recovery image goes into the very slot that boots
    let selected_torn = Sim::new(Cell::Torn, Cell::Whole(O), Some(0), 0);
    std::vec![flip, rescue, rescue_stage, trial, selected_torn]
}

#[test]
fn a_cut_at_any_step_converges_and_never_touches_the_other_slot() {
    for (k, base) in scenarios().into_iter().enumerate() {
        let other = 1 - usize::from(base.slot);
        // how many actions an uncut boot takes, so every one of them gets its cut
        let mut probe = base.clone();
        let mut steps = 0;
        while !boot_cut(&mut probe, Some(steps)) {
            steps += 1;
            probe = base.clone();
            if steps > MAX {
                break;
            }
        }
        for cut in 0..steps {
            let mut s = base.clone();
            assert!(!boot_cut(&mut s, Some(cut)));
            // power comes back: the C6 boots its own flash first, the P4 boots (no longer on trial: a cut boot never
            // reached its GOOD, the P4 repeats or rolls back; this model repeats with the same slot)
            s.power_on();
            for _ in 0..3 {
                boot_cut(&mut s, None);
            }
            let want = [T, R];
            match s.mode {
                Mode::Running { fw, slot } => {
                    assert!(want.contains(&fw), "scenario {k} cut {cut}: runs {fw:#x}");
                    assert_eq!(slot, s.slot, "scenario {k} cut {cut}: from the target's slot");
                }
                m => panic!("scenario {k} cut {cut}: not running after three boots: {m:?}"),
            }
            assert_eq!(s.slots[other], base.slots[other], "scenario {k} cut {cut}: the other slot changed");
            assert!(s.record().is_none_or(|(_, r)| !r.installing()), "scenario {k} cut {cut}: the record stays set");
        }
    }
}
