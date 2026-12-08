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
