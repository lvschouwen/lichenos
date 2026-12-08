use super::*;

/// Ticks service `i` once a second from `from` to `to` (ms), as the kernel's poll would.
fn tick(h: &mut Health, i: usize, from: u64, to: u64) {
    let mut t = from;
    while t <= to {
        h.alive(i, t);
        t += 1_000;
    }
}

#[test]
fn alive_for_the_window_gives_good() {
    let mut h = Health::new(1);
    h.bound(0, 0);
    tick(&mut h, 0, 1_000, 9_000);
    assert!(!h.may_confirm_good(9_000));
    h.alive(0, 10_000);
    assert!(h.may_confirm_good(10_000));
}

#[test]
fn a_restart_at_9s_resets_the_window() {
    let mut h = Health::new(1);
    h.bound(0, 0);
    tick(&mut h, 0, 1_000, 9_000);
    h.restarting(0);
    assert!(!h.may_confirm_good(10_000));
    h.bound(0, 10_000);
    tick(&mut h, 0, 11_000, 19_000);
    assert!(!h.may_confirm_good(19_000));
    h.alive(0, 20_000);
    assert!(h.may_confirm_good(20_000));
}

#[test]
fn failed_is_never_good() {
    let mut h = Health::new(2);
    h.bound(0, 0);
    h.bound(1, 0);
    h.failed(1);
    tick(&mut h, 0, 1_000, 60_000);
    assert!(!h.may_confirm_good(60_000));
    h.bound(1, 60_000); // a late bound cannot revive a failed service
    tick(&mut h, 1, 61_000, 80_000);
    assert!(!h.may_confirm_good(80_000));
}

#[test]
fn no_services_gives_good_at_once() {
    assert!(Health::new(0).may_confirm_good(0));
}

#[test]
fn every_service_needs_the_window() {
    let mut h = Health::new(2);
    h.bound(0, 0);
    tick(&mut h, 0, 1_000, 12_000);
    assert!(!h.may_confirm_good(12_000)); // service 1 never bound
    h.bound(1, 5_000);
    tick(&mut h, 0, 13_000, 14_000);
    tick(&mut h, 1, 6_000, 14_000);
    assert!(!h.may_confirm_good(14_000));
    h.alive(0, 15_000);
    h.alive(1, 15_000);
    assert!(h.may_confirm_good(15_000));
}

#[test]
fn a_silent_service_is_a_gap() {
    let mut h = Health::new(1);
    h.bound(0, 0);
    h.alive(0, 1_000);
    assert!(!h.may_confirm_good(10_000)); // no tick for 9 s: hung
    h.alive(0, 10_000); // the gap restarts the window
    assert!(!h.may_confirm_good(10_000));
    tick(&mut h, 0, 11_000, 20_000);
    assert!(h.may_confirm_good(20_000));
}

#[test]
fn alive_before_bound_and_bad_index_are_ignored() {
    let mut h = Health::new(1);
    h.alive(0, 0);
    h.bound(5, 0);
    h.failed(5);
    assert!(!h.may_confirm_good(20_000));
}

#[test]
fn an_oversized_table_never_confirms() {
    let mut h = Health::new(MAX_SERVICES + 1);
    for i in 0..MAX_SERVICES {
        h.bound(i, 0);
    }
    for t in (1..=12).map(|s| s * 1_000) {
        for i in 0..MAX_SERVICES {
            h.alive(i, t);
        }
    }
    assert!(!h.may_confirm_good(12_000));
}

#[test]
fn an_out_of_range_report_poisons_the_boot() {
    for call in 0..3 {
        let mut h = Health::new(1);
        h.bound(0, 0);
        match call {
            0 => h.failed(1),
            1 => h.bound(1, 0),
            _ => h.alive(1, 0),
        }
        tick(&mut h, 0, 1_000, 30_000);
        assert!(!h.may_confirm_good(30_000));
    }
}

#[test]
fn a_one_second_cadence_over_ten_seconds_confirms() {
    let mut h = Health::new(2);
    h.bound(0, 0);
    h.bound(1, 0);
    for t in (1..=10).map(|s| s * POLL_PERIOD_MAX_MS) {
        h.alive(0, t);
        h.alive(1, t);
    }
    assert!(h.may_confirm_good(10_000));
    assert_eq!(MAX_TICK_GAP_MS, 3 * POLL_PERIOD_MAX_MS);
}

#[test]
fn time_going_backwards_never_confirms_early() {
    let mut h = Health::new(1);
    h.bound(0, 5_000);
    assert!(!h.may_confirm_good(1_000));
    h.alive(0, 2_000);
    assert!(!h.may_confirm_good(100_000 - 95_000));
}

#[test]
fn a_duplicate_bound_mid_window_restarts_it() {
    let mut h = Health::new(1);
    h.bound(0, 0);
    tick(&mut h, 0, 1_000, 8_000);
    h.bound(0, 8_000);
    tick(&mut h, 0, 9_000, 17_000);
    assert!(!h.may_confirm_good(17_000));
    h.alive(0, 18_000);
    assert!(h.may_confirm_good(18_000));
}

#[test]
fn the_exact_boundaries() {
    let mut h = Health::new(1);
    h.bound(0, 0);
    tick(&mut h, 0, 1_000, 9_000);
    assert!(!h.may_confirm_good(WINDOW_MS - 1));
    assert!(h.may_confirm_good(WINDOW_MS));
    // exactly MAX_TICK_GAP_MS of silence is still fine, one ms more is a gap
    assert!(h.may_confirm_good(9_000 + MAX_TICK_GAP_MS));
    assert!(!h.may_confirm_good(9_000 + MAX_TICK_GAP_MS + 1));
    h.alive(0, 9_000 + MAX_TICK_GAP_MS); // not a gap: the window keeps its start
    assert!(h.may_confirm_good(9_000 + MAX_TICK_GAP_MS));
    h.alive(0, 12_000 + MAX_TICK_GAP_MS + 1); // a gap
    assert!(!h.may_confirm_good(12_000 + MAX_TICK_GAP_MS + 1));
}

#[test]
fn alive_after_restarting_needs_a_bound() {
    let mut h = Health::new(1);
    h.bound(0, 0);
    h.restarting(0);
    tick(&mut h, 0, 1_000, 30_000);
    assert!(!h.may_confirm_good(30_000));
}

#[test]
fn gone_and_failed_restarters_map_to_failed() {
    use crate::restart::Restarter;
    use crate::sysimg::Restart;
    let mut never = Restarter::new(Restart::Never);
    never.started();
    never.ended(0);
    assert!(never.is_failed());
    let mut h = Health::new(1);
    h.bound(0, 0);
    if never.is_failed() {
        h.failed(0);
    }
    tick(&mut h, 0, 1_000, 30_000);
    assert!(!h.may_confirm_good(30_000));
}
