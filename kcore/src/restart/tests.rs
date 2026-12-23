use super::*;

#[test]
fn a_crash_loop_restarts_at_1_4_16_s_then_fails() {
    let mut r = Restarter::new(Restart::Backoff);
    assert!(!r.poll(0), "nothing is due before the first start");
    r.started();
    let mut now = 100;
    for (n, wait) in [1_000, 4_000, 16_000].into_iter().enumerate() {
        r.ended(now);
        assert_eq!(r.due(), Some(now + wait), "restart {}", n + 1);
        assert!(!r.poll(now + wait - 1), "not before the backoff");
        assert!(r.poll(now + wait));
        assert!(!r.poll(now + wait), "due once");
        assert_eq!(r.state(), State::Starting);
        r.started();
        assert_eq!(r.restarts(), n + 1);
        now += wait + 5;
    }
    r.ended(now);
    assert_eq!(r.state(), State::Failed);
    assert!(r.is_failed());
    assert!(!r.poll(u64::MAX), "a failed service never restarts");
    r.ended(now + 1);
    r.started();
    assert_eq!(r.state(), State::Failed, "nothing revives it in this boot");
}

#[test]
fn a_start_that_fails_costs_a_restart() {
    let mut r = Restarter::new(Restart::Backoff);
    r.ended(0); // the very first start failed
    assert_eq!(r.due(), Some(1_000));
    assert!(r.poll(1_000));
    r.ended(1_000); // the restart failed too
    assert_eq!(r.due(), Some(5_000));
    assert_eq!(r.restarts(), 2);
}

#[test]
fn a_second_end_report_while_waiting_changes_nothing() {
    let mut r = Restarter::new(Restart::Backoff);
    r.started();
    r.ended(10);
    r.ended(500);
    assert_eq!(r.due(), Some(1_010));
    assert_eq!(r.restarts(), 1);
}

#[test]
fn a_never_role_is_gone_after_its_first_end() {
    let mut r = Restarter::new(Restart::Never);
    r.started();
    r.ended(5);
    assert_eq!(r.state(), State::Gone);
    assert!(r.is_failed());
    assert!(!r.poll(u64::MAX));
}

#[test]
fn the_deadline_saturates() {
    let mut r = Restarter::new(Restart::Backoff);
    r.started();
    r.ended(u64::MAX - 1);
    assert_eq!(r.due(), Some(u64::MAX));
}

#[test]
fn a_deferred_start_costs_no_restart() {
    let mut r = Restarter::new(Restart::Backoff);
    assert!(r.begin(0));
    assert!(!r.begin(0), "once");
    r.defer(50);
    assert_eq!(r.restarts(), 0);
    assert!(!r.poll(49) && r.poll(50));
    r.started();
    r.ended(60);
    assert_eq!(r.due(), Some(1_060), "the first backoff is still 1 s");
    assert!(r.poll(1_060));
    r.defer(1_070); // the place is not reaped yet
    assert!(r.poll(1_070));
    r.started();
    assert_eq!(r.restarts(), 1);
    r.defer(5); // only a start in flight can be deferred
    assert_eq!(r.state(), State::Running);
}

#[test]
fn giving_up_is_failed_without_a_restart() {
    let mut r = Restarter::new(Restart::Backoff);
    assert!(r.begin(0));
    r.give_up();
    assert_eq!((r.state(), r.restarts(), r.due()), (State::Failed, 0, None));
    assert!(!r.poll(u64::MAX));
    let mut n = Restarter::new(Restart::Never);
    n.started();
    n.ended(1);
    n.give_up();
    assert_eq!(n.state(), State::Gone, "a Never role stays Gone");
}

/// Runs `r` for `up` ms from `now`, ends it and starts it again when its wait is over: the time after, or None when it is down
/// for good.
fn life(r: &mut Restarter, now: u64, up: u64) -> Option<u64> {
    let end = now + up;
    r.ended(end);
    let at = r.due()?;
    assert!(r.poll(at));
    r.started();
    Some(at)
}

fn running(refunds: bool) -> Restarter {
    let mut r = Restarter::new(Restart::Backoff);
    if refunds {
        r.allow_refunds();
    }
    assert!(r.begin(0));
    r.started();
    r
}

#[test]
fn a_service_that_ran_well_gets_its_restarts_back() {
    let mut r = running(true);
    let mut now = 0;
    // an outside cause every five minutes, far more often than there are restarts
    for n in 0..50 {
        let next = life(&mut r, now, WELL_MS).unwrap_or_else(|| panic!("life {n}"));
        assert_eq!(next, now + WELL_MS + BACKOFF_MS[0], "each time the first wait");
        now = next;
    }
    assert_eq!(r.restarts(), 1);
}

#[test]
fn a_service_that_keeps_failing_still_ends_as_failed() {
    let mut r = running(true);
    let mut now = 0;
    for _ in 0..MAX_RESTARTS {
        now = life(&mut r, now, WELL_MS - 1).expect("a restart is left");
    }
    assert_eq!(life(&mut r, now, WELL_MS - 1), None);
    assert!(r.is_failed());
    // and what is failed stays so, however long ago it ran
    r.ended(now + 10 * WELL_MS);
    assert!(!r.poll(u64::MAX));
}

#[test]
fn without_leave_nothing_comes_back() {
    let mut r = running(false);
    let mut now = 0;
    for _ in 0..MAX_RESTARTS {
        now = life(&mut r, now, 10 * WELL_MS).expect("a restart is left");
    }
    assert_eq!(life(&mut r, now, 10 * WELL_MS), None);
}

#[test]
fn a_start_that_hangs_did_not_run_well() {
    let mut r = running(true);
    r.ended(0);
    assert!(r.poll(1_000));
    r.ended(1_000 + 2 * WELL_MS); // never `started`
    assert_eq!(r.restarts(), 2);
}
