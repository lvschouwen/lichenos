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

mod cadence {
    //! The kernel-level cadence test (#791): the kernel's poll and its end/start reports drive a real `Supervisor`
    //! and `Health::observe`, the same calls `kernel/src/prod/svc.rs` makes.
    extern crate std;
    use super::super::*;
    use crate::sysimg::{SysTable, ENTRY_LEN, MAGIC};
    use sha2::{Digest, Sha256};
    use std::vec::Vec;

    fn table(restart: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(&MAGIC);
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&(restart.len() as u16).to_le_bytes());
        t.extend_from_slice(&(ENTRY_LEN as u16).to_le_bytes());
        t.extend_from_slice(&[0, 0]);
        for (n, r) in restart.iter().enumerate() {
            let mut e = [0u8; ENTRY_LEN];
            e[0] = b'a' + n as u8;
            e[20..24].copy_from_slice(&4u32.to_le_bytes());
            e[24..56].copy_from_slice(&Sha256::digest(b"abcd"));
            (e[56], e[57]) = (1, n as u8);
            e[58..60].copy_from_slice(&(3 + n as u16).to_le_bytes());
            (e[80], e[81]) = (*r, 1);
            t.extend_from_slice(&e);
        }
        t
    }

    /// Both services started at 2 s and bound; the poll runs every `period` ms until `until`. Returns the first
    /// time `may_confirm_good` held.
    fn run(period: u64, until: u64, restart_at: Option<u64>) -> Option<u64> {
        let b = table(&[1, 1]);
        let t = SysTable::parse(&b).unwrap();
        let mut sup = Supervisor::new(&t);
        let mut h = Health::for_supervisor(&sup);
        while sup.next(2_000).is_some() {}
        sup.started(3);
        sup.started(4);
        h.observe(&sup, 2_000);
        let mut now = 2_000;
        let mut restarted = false;
        while now <= until {
            now += period;
            if restart_at.is_some_and(|r| now >= r) && !restarted {
                restarted = true;
                sup.ended(crate::svcsup::index_of(1), now);
                h.observe(&sup, now); // the end hook
            }
            if let Some(s) = sup.next(now) {
                sup.started(s.service);
                h.observe(&sup, now); // the start hook
            }
            h.observe(&sup, now);
            if h.may_confirm_good(now) {
                return Some(now);
            }
        }
        None
    }

    #[test]
    fn a_poll_every_second_confirms_ten_seconds_after_the_starts() {
        assert_eq!(run(1_000, 30_000, None), Some(12_000));
        assert_eq!(run(250, 30_000, None), Some(12_000));
    }

    #[test]
    fn a_poll_slower_than_the_gap_never_confirms() {
        assert_eq!(run(MAX_TICK_GAP_MS + 1_000, 120_000, None), None);
    }

    #[test]
    fn a_restart_resets_the_window_and_the_kernel_waits_for_a_whole_new_one() {
        // service 1 ends at 9 s (poll grid 1 s), restarts after 1 s of backoff, the window runs from the restart
        let at = run(1_000, 60_000, Some(9_000)).unwrap();
        assert!(at >= 9_000 + 1_000 + WINDOW_MS, "{at}");
    }

    #[test]
    fn a_service_that_never_restarts_never_confirms() {
        let b = table(&[0, 1]); // service 0 is Restart::Never
        let t = SysTable::parse(&b).unwrap();
        let mut sup = Supervisor::new(&t);
        let mut h = Health::for_supervisor(&sup);
        while sup.next(0).is_some() {}
        sup.started(3);
        sup.started(4);
        sup.ended(crate::svcsup::index_of(0), 500);
        for now in (1..=60).map(|s| s * 1_000) {
            h.observe(&sup, now);
        }
        assert!(!h.may_confirm_good(60_000));
    }

    #[test]
    fn a_table_without_services_confirms_at_once() {
        let b = table(&[]);
        let t = SysTable::parse(&b).unwrap();
        let sup = Supervisor::new(&t);
        let mut h = Health::for_supervisor(&sup);
        h.observe(&sup, 0);
        assert!(h.may_confirm_good(0));
    }

    #[test]
    fn a_refused_table_never_confirms_but_a_valid_empty_one_does() {
        let mut bad = table(&[]);
        bad[0] ^= 0xff; // wrong magic
        assert!(SysTable::parse(&bad).is_err());
        assert!(SysTable::parse(&bad[..5]).is_err());
        let mut h = Health::refused();
        h.observe(&Supervisor::EMPTY, 0);
        assert!(!h.may_confirm_good(0));
        assert!(!h.may_confirm_good(1_000_000));
        let good = table(&[]);
        assert!(SysTable::parse(&good).unwrap().is_empty());
        assert!(Health::new(0).may_confirm_good(0));
    }

    use core::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    fn clock() -> u64 {
        CLOCK.load(Ordering::Relaxed)
    }

    #[test]
    fn one_clock_survives_a_clock_switch_and_two_offset_clocks_do_not() {
        let b = table(&[1]);
        let t = SysTable::parse(&b).unwrap();
        let mut sup = Supervisor::new(&t);
        while sup.next(0).is_some() {}
        sup.started(3);
        // the Gate: one clock, which jumps by a constant offset (a #655 switch) in the middle of the window
        let mut g = Gate::new(Health::for_supervisor(&sup), clock);
        let mut offset = 0;
        for s in 0..=12u64 {
            if s == 5 {
                offset = 1_000_000;
            }
            CLOCK.store(s * 1_000 + offset, Ordering::Relaxed);
            g.observe(&sup);
        }
        // the jump is a tick gap: the window restarts at it, so GOOD cannot come early
        assert!(!g.may_confirm_good());
        for s in 13..=24u64 {
            CLOCK.store(s * 1_000 + offset, Ordering::Relaxed);
            g.observe(&sup);
        }
        assert!(g.may_confirm_good());
        // the old wiring: observe on one clock, ask on another that differs by an offset: never confirms
        let mut h = Health::for_supervisor(&sup);
        for s in 0..=12u64 {
            h.observe(&sup, s * 1_000);
        }
        assert!(h.may_confirm_good(12_000));
        assert!(!h.may_confirm_good(12_000 + 1_000_000));
    }
}

/// #630: the card never enters the window. fs is one service of the table (gfx, fs, then Home as a core app's key): it is
/// alive when its process runs, whether it answers a request with data, ENODEV (no card) or EIO (a bad card), because the
/// window is fed by the supervisor's Running state alone and has no input for the card. Only a fs that is not running
/// (restarting) or failed for good (a crash loop, out of restarts) holds GOOD back, like any other service: a broken
/// image rolls back, a missing or bad card does not.
#[test]
fn a_card_that_is_absent_or_bad_never_holds_good_back_but_a_dead_fs_does() {
    const GFX: usize = 0;
    const FS: usize = 1;
    const HOME: usize = 2;
    let run = |fs: &dyn Fn(&mut Health, u64)| {
        let mut h = Health::new(3);
        for i in [GFX, FS, HOME] {
            h.bound(i, 0);
        }
        let mut t = 1_000;
        while t <= 10_000 {
            h.alive(GFX, t);
            h.alive(HOME, t);
            fs(&mut h, t);
            t += 1_000;
        }
        h.may_confirm_good(10_000)
    };
    // fs running with no card, or with a card that fails every request: the same ticks, GOOD at 10 s
    assert!(run(&|h, t| h.alive(FS, t)), "no card or a bad card is a running fs");
    // fs restarting once (a crash) in the window starts its window again: no GOOD at 10 s, GOOD a window later
    assert!(!run(&|h, t| {
        if t == 5_000 {
            h.restarting(FS);
            h.bound(FS, t);
        }
        h.alive(FS, t)
    }));
    // out of restarts: never
    assert!(!run(&|h, t| {
        if t == 5_000 {
            h.failed(FS)
        }
        h.alive(FS, t)
    }));
}
