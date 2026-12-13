use super::*;
use proptest::prelude::*;

const PHASES: [Phase; 4] = [Phase::Foreground, Phase::Background, Phase::Suspended, Phase::Terminated];
const CAUSES: [Cause; 7] = [
    Cause::FocusLost,
    Cause::FocusGained,
    Cause::MemoryPressure,
    Cause::Thermal,
    Cause::User,
    Cause::Resume,
    Cause::Exit,
];
const ACTORS: [Actor; 3] = [Actor::App, Actor::Shell, Actor::Kernel];

#[test]
fn the_table_of_the_policy() {
    use Cause::*;
    use Phase::*;
    let k = Actor::Kernel;
    assert_eq!(next(Foreground, FocusLost, k), Ok(Step { phase: Background, notice: Some(Notice::Background) }));
    assert_eq!(next(Background, FocusGained, k), Ok(Step { phase: Foreground, notice: Some(Notice::Foreground) }));
    assert_eq!(next(Background, MemoryPressure, k), Ok(Step { phase: Suspended, notice: Some(Notice::Suspending) }));
    assert_eq!(next(Background, Thermal, k), Ok(Step { phase: Suspended, notice: Some(Notice::Suspending) }));
    assert_eq!(next(Background, User, Actor::Shell), Ok(Step { phase: Suspended, notice: Some(Notice::Suspending) }));
    assert_eq!(next(Suspended, Resume, Actor::Shell), Ok(Step { phase: Background, notice: Some(Notice::Resumed) }));
    assert_eq!(next(Suspended, FocusGained, k), Ok(Step { phase: Foreground, notice: Some(Notice::Resumed) }));
    // repeats change nothing and tell the app nothing
    assert_eq!(next(Background, FocusLost, k), Ok(Step { phase: Background, notice: None }));
    assert_eq!(next(Foreground, FocusGained, k), Ok(Step { phase: Foreground, notice: None }));
    assert_eq!(next(Suspended, MemoryPressure, k), Ok(Step { phase: Suspended, notice: None }));
    for p in [Foreground, Background, Suspended] {
        assert_eq!(next(p, Exit, k), Ok(Step { phase: Terminated, notice: None }));
    }
}

#[test]
fn an_app_never_suspends_itself_or_moves_its_own_focus() {
    for p in PHASES {
        for c in [
            Cause::FocusLost,
            Cause::FocusGained,
            Cause::MemoryPressure,
            Cause::Thermal,
            Cause::User,
            Cause::Resume,
            Cause::Exit,
        ] {
            if p == Phase::Terminated {
                continue; // the end answers before the actor is looked at
            }
            assert_eq!(next(p, c, Actor::App), Err(Refused::NotAllowed), "{p:?} {c:?}");
        }
    }
    // memory pressure and thermal are the kernel's alone
    assert_eq!(next(Phase::Background, Cause::MemoryPressure, Actor::Shell), Err(Refused::NotAllowed));
    assert_eq!(next(Phase::Background, Cause::Thermal, Actor::Shell), Err(Refused::NotAllowed));
    // a shell does not end a process through this table either
    assert_eq!(next(Phase::Background, Cause::Exit, Actor::Shell), Err(Refused::NotAllowed));
}

#[test]
fn a_focused_app_is_never_suspended_and_the_end_is_final() {
    for c in [Cause::MemoryPressure, Cause::Thermal, Cause::User] {
        assert_eq!(next(Phase::Foreground, c, Actor::Kernel), Err(Refused::WrongState), "{c:?}");
    }
    assert_eq!(next(Phase::Foreground, Cause::Resume, Actor::Kernel), Err(Refused::WrongState));
    assert_eq!(next(Phase::Background, Cause::Resume, Actor::Kernel), Err(Refused::WrongState));
    for c in CAUSES {
        for a in ACTORS {
            let r = next(Phase::Terminated, c, a);
            if c == Cause::Exit {
                assert_eq!(r, Ok(Step { phase: Phase::Terminated, notice: None }));
            } else {
                assert_eq!(r, Err(Refused::WrongState));
            }
        }
    }
}

#[test]
fn the_share_follows_the_state() {
    use Origin::*;
    assert_eq!(permille(500, Sd, Phase::Foreground), 500);
    assert_eq!(permille(500, Sd, Phase::Background), BG_PERMILLE);
    assert_eq!(permille(100, Sd, Phase::Background), 100, "a small grant is not raised");
    assert_eq!(permille(500, System, Phase::Background), 500, "a flash core app keeps its grant");
    assert_eq!(permille(500, Sd, Phase::Suspended), 0);
    assert_eq!(permille(500, System, Phase::Terminated), 0);
}

fn any_phase() -> impl Strategy<Value = Phase> {
    prop::sample::select(PHASES.to_vec())
}
fn any_cause() -> impl Strategy<Value = Cause> {
    prop::sample::select(CAUSES.to_vec())
}
fn any_actor() -> impl Strategy<Value = Actor> {
    prop::sample::select(ACTORS.to_vec())
}

proptest! {
    #[test]
    fn no_sequence_leaves_the_end_or_suspends_a_focused_app(
        steps in proptest::collection::vec((any_cause(), any_actor()), 0..60)
    ) {
        let mut p = Phase::Foreground;
        for (c, a) in steps {
            let was = p;
            if let Ok(step) = next(p, c, a) {
                p = step.phase;
                // the end is final
                prop_assert!(was != Phase::Terminated || p == Phase::Terminated);
                // a focused app goes to Background or the end, never straight to Suspended
                prop_assert!(!(was == Phase::Foreground && p == Phase::Suspended));
                // an app never caused a change
                prop_assert!(a != Actor::App || p == was);
                // a notice is told exactly when the phase changed (and never for the end)
                prop_assert_eq!(step.notice.is_some(), p != was && p != Phase::Terminated);
            }
        }
    }

    #[test]
    fn the_share_never_exceeds_the_grant_or_the_background_cap(grant in 0u16..=1000, sd in any::<bool>(), p in any_phase()) {
        let origin = if sd { Origin::Sd } else { Origin::System };
        let s = permille(grant, origin, p);
        prop_assert!(s <= grant);
        if sd && p == Phase::Background {
            prop_assert!(s <= BG_PERMILLE);
        }
        if matches!(p, Phase::Suspended | Phase::Terminated) {
            prop_assert_eq!(s, 0);
        }
    }
}

/// #880 slice 2: who has the focus decides each process's share; with no focus owner nobody is slowed.
#[test]
fn the_share_follows_the_focus() {
    let sd = |pid, focus| permille_for(500, Origin::Sd, pid, focus);
    assert_eq!(sd(7, Some(7)), 500, "focused");
    assert_eq!(sd(7, Some(9)), BG_PERMILLE, "behind another");
    assert_eq!(sd(7, None), 500, "no owner: nobody is in the background");
    assert_eq!(permille_for(100, Origin::Sd, 7, Some(9)), 100, "never raised");
    assert_eq!(permille_for(900, Origin::System, 7, Some(9)), 900, "a flash app keeps its grant");
}
