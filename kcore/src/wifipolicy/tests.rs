extern crate std;
use super::*;

fn up_with_wish() -> Policy {
    let mut p = Policy::new();
    assert_eq!(p.want(Want::New), Act::Nothing, "no link yet: nothing to send");
    assert_eq!(p.link_up(), Act::Join, "resent at link-up");
    p
}

#[test]
fn reasons_are_classified_the_way_a_person_acts_on_them() {
    for r in [14, 15, 23, 202, 204, 210] {
        assert_eq!(classify(r), FailKind::Auth, "{r}");
    }
    assert_eq!(classify(201), FailKind::NoAp);
    for r in [4, 8, 34, 39, 200] {
        assert_eq!(classify(r), FailKind::Lost, "{r}");
    }
    assert_eq!(
        (classify(0), classify(203), classify(205), classify(99), classify(2)),
        (FailKind::None, FailKind::Other, FailKind::Other, FailKind::Other, FailKind::Other)
    );
    assert_eq!(FailKind::Auth.name(), "auth");
}

#[test]
fn the_wish_is_resent_at_every_link_up_and_a_leave_when_none() {
    let mut p = up_with_wish();
    p.link_down();
    assert_eq!(p.link_up(), Act::Join, "a C6 that rebooted knows nothing");
    assert_eq!(p.want(Want::Nothing), Act::Leave);
    p.link_down();
    assert_eq!(p.link_up(), Act::Leave, "a C6 left joined by an earlier boot goes quiet");
}

#[test]
fn a_changed_wish_is_sent_at_once_only_with_a_link() {
    let mut p = Policy::new();
    assert_eq!(p.want(Want::New), Act::Nothing);
    p.link_up();
    assert_eq!(p.want(Want::New), Act::Join);
}

#[test]
fn repeated_auth_failures_stop_the_asking_and_a_new_wish_starts_over() {
    let mut p = up_with_wish();
    assert_eq!(p.status(Sta::Joining, 0, 0, 0), Act::Nothing);
    for n in 1..AUTH_FAILS_MAX {
        assert_eq!(p.status(Sta::Retry, 15, u16::from(n), 0), Act::Nothing, "failure {n}");
        assert_eq!(p.last_failure(), FailKind::Auth);
    }
    assert_eq!(p.status(Sta::Retry, 15, u16::from(AUTH_FAILS_MAX), 0), Act::Leave);
    assert_eq!(p.halted(), Some(Halt::BadPassphrase));
    // nothing more happens until someone asks again, not at a tick and not at a status
    assert_eq!(p.tick(1_000_000), Act::Nothing);
    assert_eq!(p.status(Sta::Retry, 15, 99, 0), Act::Nothing);
    // a link-up sends LEAVE, not the wish that fails
    p.link_down();
    assert_eq!(p.link_up(), Act::Leave);
    // asking again (a new passphrase, say) clears it
    assert_eq!(p.want(Want::New), Act::Join);
    assert_eq!((p.halted(), p.last_failure()), (None, FailKind::None));
}

#[test]
fn other_failures_and_a_success_reset_the_auth_streak() {
    let mut p = up_with_wish();
    for n in 1..AUTH_FAILS_MAX {
        p.status(Sta::Retry, 15, u16::from(n), 0);
    }
    // one failure of another kind (the AP vanished) breaks the run
    assert_eq!(p.status(Sta::Retry, 201, u16::from(AUTH_FAILS_MAX), 0), Act::Nothing);
    assert_eq!(p.last_failure(), FailKind::NoAp);
    for n in 1..AUTH_FAILS_MAX {
        assert_eq!(p.status(Sta::Retry, 15, 10 + u16::from(n), 0), Act::Nothing);
    }
    // a join that works clears the count
    p.status(Sta::Up, 0, 10 + u16::from(AUTH_FAILS_MAX), 0);
    for n in 1..AUTH_FAILS_MAX {
        assert_eq!(p.status(Sta::Retry, 204, 100 + u16::from(n), 0), Act::Nothing);
    }
    assert_eq!(p.halted(), None);
}

#[test]
fn a_status_that_repeats_the_same_failure_count_is_not_a_second_failure() {
    let mut p = up_with_wish();
    for _ in 0..20 {
        assert_eq!(p.status(Sta::Retry, 15, 1, 0), Act::Nothing);
    }
    assert_eq!(p.halted(), None, "rssi or mac republications are not failures");
}

#[test]
fn a_lost_ap_is_the_c6s_to_retry_and_the_p4_only_notes_it() {
    let mut p = up_with_wish();
    p.status(Sta::Up, 0, 0, 0);
    assert_eq!(p.status(Sta::Retry, 200, 1, 0), Act::Nothing);
    assert_eq!(p.last_failure(), FailKind::Lost);
    assert_eq!(p.tick(10_000), Act::Nothing);
    assert_eq!(p.status(Sta::Up, 0, 1, 0), Act::Nothing);
    assert_eq!(p.last_failure(), FailKind::None);
}

#[test]
fn a_radio_that_could_not_start_is_asked_again_on_a_growing_backoff() {
    let mut p = up_with_wish();
    let mut now = 0u32;
    let mut waited = std::vec::Vec::new();
    for _ in 0..6 {
        assert_eq!(p.status(Sta::Fault, 0, 0, now), Act::Nothing);
        let start = now;
        loop {
            now += 500;
            if p.tick(now) == Act::Join {
                break;
            }
        }
        waited.push(now - start);
    }
    assert_eq!(waited, [1000, 4000, 16_000, 60_000, 60_000, 60_000]);
    // a wish dropped meanwhile cancels the retry
    p.status(Sta::Fault, 0, 0, now);
    p.want(Want::Nothing);
    assert_eq!(p.tick(now + 1_000_000), Act::Nothing);
}

#[test]
fn the_backoff_clock_wraps() {
    let mut p = up_with_wish();
    let t = u32::MAX - 200;
    p.status(Sta::Fault, 0, 0, t);
    assert_eq!(p.tick(t.wrapping_add(900)), Act::Nothing);
    assert_eq!(p.tick(t.wrapping_add(1000)), Act::Join);
}

#[test]
fn nothing_is_sent_without_a_link() {
    let mut p = up_with_wish();
    p.status(Sta::Fault, 0, 0, 0);
    p.link_down();
    assert_eq!(p.tick(100_000), Act::Nothing);
}

#[test]
fn authentication_timeouts_never_halt_the_wish_so_the_tx_power_ladder_can_climb() {
    // the C6 climbs one rung per reason-2 failure, seven rungs from 8.5 to 20 dBm: far more than AUTH_FAILS_MAX of them
    let mut p = up_with_wish();
    for n in 1..=20u16 {
        assert_eq!(p.status(Sta::Retry, 2, n, 0), Act::Nothing, "failure {n}");
    }
    assert_eq!(p.halted(), None);
}

#[test]
fn a_blocked_radio_never_joins_and_leaves_what_it_is_on() {
    // boot with the switch saved off: told before the wish, and before the link
    let mut p = Policy::new();
    assert_eq!(p.block(true), Act::Nothing);
    assert_eq!(p.want(Want::New), Act::Nothing);
    assert_eq!(p.link_up(), Act::Leave);
    assert_eq!(p.want(Want::New), Act::Leave, "a person asking again is no way round it");
    for st in [Sta::Joining, Sta::Up, Sta::Retry] {
        assert_eq!(p.status(st, 0, 0, 0), Act::Leave, "{st:?}");
    }
    for st in [Sta::Off, Sta::Fault] {
        assert_eq!(p.status(st, 0, 0, 0), Act::Nothing, "{st:?}");
    }
    assert_eq!(p.tick(u32::MAX / 2), Act::Nothing);
}

#[test]
fn switching_off_and_on_again_rejoins_the_kept_wish() {
    let mut p = up_with_wish();
    p.status(Sta::Fault, 0, 1, 0);
    assert_eq!(p.block(true), Act::Leave);
    assert_eq!(p.block(true), Act::Nothing, "told every pass, sent once");
    assert_eq!(p.tick(100_000), Act::Nothing, "the pending restart is dropped");
    assert_eq!(p.block(false), Act::Join);
    assert_eq!(p.block(false), Act::Nothing);
    // no wish: nothing to join
    let mut p = Policy::new();
    p.link_up();
    p.block(true);
    assert_eq!(p.block(false), Act::Nothing);
    // switched while the link is down: the next link-up says it
    let mut p = up_with_wish();
    p.link_down();
    assert_eq!(p.block(true), Act::Nothing);
    assert_eq!(p.link_up(), Act::Leave);
    p.link_down();
    assert_eq!(p.block(false), Act::Nothing);
    assert_eq!(p.link_up(), Act::Join);
}

/// Reports `n` more failures with `reason`, counted on from `fails`: the last answer.
fn failures(p: &mut Policy, fails: &mut u16, reason: u8, n: u8, now: u32) -> Act {
    let mut last = Act::Nothing;
    for i in 1..=n {
        *fails += 1;
        last = p.status(Sta::Retry, reason, *fails, now);
        assert!(i == n || last == Act::Nothing, "failure {i}: {last:?}");
    }
    last
}

/// #965: a stranger's access point with the name of a known network and another passphrase.
#[test]
fn a_network_that_has_joined_before_is_asked_again_slowly_and_never_given_up() {
    let mut p = Policy::new();
    p.want(Want::Known);
    p.link_up();
    let (mut now, mut fails) = (0u32, 0u16);
    for round in 0..30 {
        assert_eq!(failures(&mut p, &mut fails, 15, AUTH_FAILS_MAX, now), Act::Leave, "round {round}");
        assert_eq!((p.halted(), p.auth_waiting(), p.last_failure()), (None, true, FailKind::Auth));
        // the LEAVE is done; the C6 says so with the reason and the count it had
        assert_eq!(p.status(Sta::Off, 15, fails, now), Act::Nothing);
        assert_eq!(p.tick(now + AUTH_WAIT_MS - 1), Act::Nothing);
        now += AUTH_WAIT_MS;
        assert_eq!(p.tick(now), Act::Join);
        assert_eq!(p.tick(now), Act::Nothing, "once");
        assert!(!p.auth_waiting());
    }
    // the stranger is gone
    assert_eq!(p.status(Sta::Up, 0, fails, now), Act::Nothing);
    assert_eq!(p.last_failure(), FailKind::None);
}

#[test]
fn a_new_network_that_was_up_once_is_known_from_then_on() {
    let mut p = up_with_wish();
    let mut fails = 0;
    p.status(Sta::Up, 0, 0, 0);
    assert_eq!(failures(&mut p, &mut fails, 204, AUTH_FAILS_MAX, 0), Act::Leave);
    assert_eq!((p.halted(), p.auth_waiting()), (None, true));
    // the next network a person types is new again: a wrong passphrase ends with an answer
    assert_eq!(p.want(Want::New), Act::Join);
    assert_eq!(failures(&mut p, &mut fails, 204, AUTH_FAILS_MAX, 0), Act::Leave);
    assert_eq!((p.halted(), p.auth_waiting()), (Some(Halt::BadPassphrase), false));
    assert_eq!(p.tick(AUTH_WAIT_MS), Act::Nothing);
}

#[test]
fn whatever_changes_meanwhile_ends_the_slow_wait() {
    let waiting = || {
        let mut p = Policy::new();
        p.want(Want::Known);
        p.link_up();
        failures(&mut p, &mut 0, 15, AUTH_FAILS_MAX, 0);
        assert!(p.auth_waiting());
        p
    };
    // a person asks again, leaves, or switches the radio off and on
    let mut p = waiting();
    assert_eq!((p.want(Want::Known), p.auth_waiting()), (Act::Join, false));
    let mut p = waiting();
    assert_eq!((p.want(Want::Nothing), p.auth_waiting()), (Act::Leave, false));
    assert_eq!(p.tick(AUTH_WAIT_MS), Act::Nothing);
    let mut p = waiting();
    assert_eq!((p.block(true), p.auth_waiting()), (Act::Leave, false));
    assert_eq!(p.tick(AUTH_WAIT_MS), Act::Nothing);
    assert_eq!(p.block(false), Act::Join);
    // the C6 went away and came back
    let mut p = waiting();
    p.link_down();
    assert!(!p.auth_waiting());
    assert_eq!(p.link_up(), Act::Join);
}

#[test]
fn a_leave_that_was_lost_is_said_again_and_a_join_that_got_through_is_kept() {
    let mut p = Policy::new();
    p.want(Want::Known);
    p.link_up();
    let mut fails = 0;
    failures(&mut p, &mut fails, 15, AUTH_FAILS_MAX, 0);
    for st in [Sta::Joining, Sta::Retry] {
        assert_eq!(p.status(st, 15, fails + 1, 10), Act::Leave, "{st:?}");
    }
    assert!(p.auth_waiting(), "the wait goes on");
    // it was up just before the LEAVE arrived: the wish is sent again, or nobody would
    assert_eq!(p.status(Sta::Up, 0, fails + 1, 20), Act::Join);
    assert!(!p.auth_waiting());
}

#[test]
fn an_up_from_the_network_before_the_join_is_not_the_new_one() {
    let mut p = up_with_wish();
    p.status(Sta::Up, 0, 0, 0);
    // the user joins another network; the old one's "up" is still on its way
    p.switched();
    assert_eq!(p.want(Want::New), Act::Join);
    assert_eq!(p.status(Sta::Up, 0, 0, 0), Act::Nothing);
    assert!(!p.joined(), "nothing to remember as joined");
    // so a wrong password still ends the asking
    p.status(Sta::Off, 0, 0, 0);
    for n in 1..AUTH_FAILS_MAX {
        p.status(Sta::Retry, 15, u16::from(n), 0);
    }
    assert_eq!(p.status(Sta::Retry, 15, u16::from(AUTH_FAILS_MAX), 0), Act::Leave);
    assert_eq!(p.halted(), Some(Halt::BadPassphrase));
}

#[test]
fn an_up_after_a_joining_or_an_off_is_believed() {
    for first in [Sta::Joining, Sta::Off] {
        let mut p = up_with_wish();
        p.switched();
        p.want(Want::New);
        p.status(first, 0, 0, 0);
        p.status(Sta::Up, 0, 0, 0);
        assert!(p.joined(), "{first:?}");
    }
    // the same network asked again: the C6 says nothing new, so what it says counts
    let mut p = up_with_wish();
    p.want(Want::New);
    p.status(Sta::Up, 0, 0, 0);
    assert!(p.joined());
}

/// #965: the C6 keeps only its newest unsent status, and says nothing to a JOIN for the network it has.
#[test]
fn an_up_that_still_stands_after_the_settling_time_is_believed() {
    let mut p = up_with_wish();
    p.status(Sta::Up, 0, 0, 0);
    p.switched();
    p.want(Want::New);
    p.tick(1_000);
    assert_eq!((p.tick(1_000 + JOIN_SETTLE_MS - 1), p.joined()), (Act::Nothing, false));
    p.tick(1_000 + JOIN_SETTLE_MS);
    assert!(p.joined(), "nothing new was reported: it stands");
    // an up reported later is believed at the next pass, one that did not stand is not
    let mut p = up_with_wish();
    p.status(Sta::Up, 0, 0, 0);
    p.switched();
    p.want(Want::New);
    p.tick(0);
    p.status(Sta::Retry, 201, 1, 100);
    p.tick(JOIN_SETTLE_MS);
    assert!(!p.joined(), "the last word is not up");
    p.status(Sta::Up, 0, 1, JOIN_SETTLE_MS + 5);
    p.tick(JOIN_SETTLE_MS + 6);
    assert!(p.joined());
}

/// #770: the C6 goes on with the old network's join for as long as a join may take, and leaves it only then.
#[test]
fn a_late_up_of_the_old_network_never_passes_for_the_new_one() {
    let asked = 500;
    for after in (100..=JOIN_LIMIT_MS).step_by(100) {
        let mut p = Policy::new();
        p.want(Want::New);
        p.link_up();
        p.status(Sta::Joining, 0, 0, 0);
        p.switched();
        p.want(Want::New);
        for now in (asked..asked + after).step_by(50) {
            p.tick(now);
        }
        let up = asked + after;
        p.status(Sta::Up, 0, 0, up);
        for now in (up..=up + LEAVE_LIMIT_MS).step_by(50) {
            p.tick(now);
            assert!(!p.joined(), "the old one came up {after} ms after the new one was asked for");
        }
        // so the new one's wrong passphrase is recognised
        p.status(Sta::Off, 0, 0, up + LEAVE_LIMIT_MS);
        for n in 1..=AUTH_FAILS_MAX {
            p.status(Sta::Joining, 0, u16::from(n) - 1, up + LEAVE_LIMIT_MS);
            p.status(Sta::Retry, 15, u16::from(n), up + LEAVE_LIMIT_MS);
        }
        assert_eq!(p.halted(), Some(Halt::BadPassphrase), "{after}");
    }
}

#[test]
fn the_settling_time_starts_when_the_join_can_go_out() {
    let mut p = up_with_wish();
    p.status(Sta::Up, 0, 0, 0);
    p.link_down();
    p.switched();
    p.want(Want::New);
    p.tick(0);
    p.tick(JOIN_SETTLE_MS);
    p.link_up();
    // the C6 says again what it said before the join reached it
    p.status(Sta::Up, 0, 0, JOIN_SETTLE_MS + 1);
    p.tick(JOIN_SETTLE_MS + 2);
    assert!(!p.joined());
    p.tick(2 * JOIN_SETTLE_MS + 2);
    assert!(p.joined());
}

#[test]
fn a_station_that_was_busy_has_to_report_off_first() {
    for before in [Sta::Joining, Sta::Up, Sta::Retry] {
        let mut p = up_with_wish();
        p.status(before, 0, 0, 0);
        p.switched();
        p.want(Want::New);
        // the old network's "joining" and "up" were still on their way
        p.status(Sta::Joining, 0, 0, 0);
        p.status(Sta::Up, 0, 0, 0);
        assert!(!p.joined(), "{before:?}");
        p.status(Sta::Off, 0, 0, 0);
        p.status(Sta::Up, 0, 0, 0);
        assert!(p.joined(), "{before:?}");
    }
}
