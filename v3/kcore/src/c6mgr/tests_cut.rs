//! A power cut or P4 reset at every step of a boot (#734 done-when). The steps are not listed by hand: an uncut boot
//! is run to count its actions, then each one is cut in three ways (before it starts, half done, done but not
//! answered), followed by a power cut (the C6 reboots its own flash) or a P4 reset (the C6 stays as it was). The model
//! checks its oracles on every action (sim.rs); after the cut the next boots must end with the paired image running.
extern crate std;
use super::sim::{boot, Img, Mode, Sim, A, B, C};
use super::*;
use std::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    Before,
    Partial,
    After,
}
const CUTS: [Cut; 3] = [Cut::Before, Cut::Partial, Cut::After];

/// One boot cut at its `k`-th action (counting from 0), then the cut applied to the C6. The actions run, and
/// whether the cut came (a boot with fewer actions ends at rest).
fn cut_boot(sim: &mut Sim, k: usize, how: Cut, power: bool) -> (Vec<Action>, bool) {
    sim.new_boot();
    let mut m = Manager::new(sim.record());
    let mut a = m.start(sim.bundle());
    let mut seen = Vec::new();
    while !matches!(a, Action::Idle | Action::Hold) {
        let plan = m.plan().copied();
        if seen.len() == k {
            match how {
                Cut::Before => {}
                Cut::Partial => sim.partial(a),
                Cut::After => {
                    sim.exec(plan.as_ref(), a);
                }
            }
            if power {
                sim.power_on();
            }
            seen.push(a);
            return (seen, true);
        }
        seen.push(a);
        a = m.next(sim.exec(plan.as_ref(), a).unwrap());
    }
    (seen, false)
}

fn settled(sim: &mut Sim, want: Img, ctx: &dyn core::fmt::Debug) {
    let (m, a) = boot(sim);
    let d = m.diag();
    assert_eq!((a, d.state), (Action::Idle, State::Running), "{ctx:?}: {d}");
    assert!(!d.hung, "{ctx:?}: a whole image that boots is not hung: {d}");
    assert_eq!((sim.mode, sim.image()), (Mode::Running, Some(want)), "{ctx:?}: {d}");
    assert!(!sim.record().is_some_and(|(_, r)| r.installing()), "{ctx:?}: record left set");
}

/// The uncut boot's action count for a start.
fn steps(on_c6: Img, want: Img, hello: bool) -> usize {
    let mut sim = Sim::new(on_c6, want);
    sim.hello_ok = hello;
    cut_boot(&mut sim, usize::MAX, Cut::Before, false).0.len()
}

#[test]
fn a_cut_at_every_step_of_an_install_recovers_on_the_next_boot() {
    let mut runs = 0;
    for (on_c6, want, hello) in [(A, B, true), (A, C, true), (A, B, false), (C, A, true)] {
        let n = steps(on_c6, want, hello);
        assert!(n >= 17, "an install boot has at least 17 actions, saw {n}");
        for k in 0..n {
            for how in CUTS {
                for power in [true, false] {
                    let mut sim = Sim::new(on_c6, want);
                    sim.hello_ok = hello;
                    let (seen, cut) = cut_boot(&mut sim, k, how, power);
                    assert!(cut);
                    let ctx = (on_c6.fw, want.fw, hello, k, seen.last().copied(), how, power);
                    settled(&mut sim, want, &ctx);
                    assert!(sim.total_erases <= 2 * u32::from(TRIES_PER_BOOT), "{ctx:?}");
                    runs += 1;
                }
            }
        }
    }
    assert!(runs >= 4 * 17 * 6);
}

#[test]
fn two_cuts_in_a_row_still_recover_within_the_session_bound() {
    let n = steps(A, B, true);
    for k1 in 0..n {
        for k2 in 0..n {
            for (how1, how2) in [(Cut::Partial, Cut::Partial), (Cut::After, Cut::Before), (Cut::Before, Cut::After)] {
                let mut sim = Sim::new(A, B);
                cut_boot(&mut sim, k1, how1, true);
                cut_boot(&mut sim, k2, how2, k2 % 2 == 0);
                let ctx = (k1, how1, k2, how2);
                settled(&mut sim, B, &ctx);
            }
        }
    }
}

#[test]
fn the_same_cut_on_every_boot_is_held_after_three_sessions() {
    let mut sim = Sim::new(A, B);
    for session in 1..=SESSIONS_PER_FW {
        // cut half-way through the first part write of every boot
        sim.new_boot();
        let mut m = Manager::new(sim.record());
        let mut a = m.start(sim.bundle());
        while !matches!(a, Action::WritePart(_)) {
            let plan = m.plan().copied();
            a = m.next(sim.exec(plan.as_ref(), a).unwrap());
        }
        sim.partial(a);
        sim.power_on();
        assert_eq!(sim.mode, Mode::Dead, "a cut install never boots");
        assert_eq!(sim.record().unwrap().1.sessions, session);
    }
    let erases = sim.total_erases;
    let (m, a) = boot(&mut sim);
    assert_eq!((a, m.diag().reason, sim.total_erases), (Action::Hold, Some("exhausted"), erases));
}

#[test]
fn a_rollback_after_a_cut_installs_the_other_pair() {
    let n = steps(A, B, true);
    for k in 0..n {
        let mut sim = Sim::new(A, B);
        cut_boot(&mut sim, k, Cut::Partial, true);
        sim.want = C; // the P4 falls back to the slot paired with C
        settled(&mut sim, C, &k);
    }
}
