extern crate std;
use super::*;
use sha2::{Digest, Sha256};
use std::vec::Vec;

fn entry(name: &str, role: u8, svc: u16, window: u8, place: u8, restart: u8) -> [u8; crate::sysimg::ENTRY_LEN] {
    let mut e = [0u8; crate::sysimg::ENTRY_LEN];
    e[..name.len()].copy_from_slice(name.as_bytes());
    e[20..24].copy_from_slice(&4u32.to_le_bytes());
    e[24..56].copy_from_slice(&Sha256::digest(b"abcd"));
    (e[56], e[57]) = (role, place);
    e[58..60].copy_from_slice(&svc.to_le_bytes());
    (e[80], e[81]) = (restart, window);
    e
}

fn table(es: &[[u8; crate::sysimg::ENTRY_LEN]]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(&crate::sysimg::MAGIC);
    t.extend_from_slice(&1u16.to_le_bytes());
    t.extend_from_slice(&(es.len() as u16).to_le_bytes());
    t.extend_from_slice(&(crate::sysimg::ENTRY_LEN as u16).to_le_bytes());
    t.extend_from_slice(&[0, 0]);
    es.iter().for_each(|e| t.extend_from_slice(e));
    t
}

const ECHO: u16 = 6;
const FS: u16 = 3;
/// The place that the launch-only core apps from Status on share.
const SHARED: usize = CORE_APPS[CORE_APPS.len() - 1].1;

fn sup() -> (Supervisor, Vec<u8>) {
    let b = table(&[entry("echo", 1, ECHO, 1, 0, 1), entry("rogue", 1, FS, 1, 1, 1)]);
    let t = SysTable::parse(&b).unwrap();
    (Supervisor::new(&t), b)
}

#[test]
fn services_start_in_table_order() {
    let (mut s, _b) = sup();
    assert_eq!(s.next(0), Some(Start { index: index_of(0), entry: 0, place: 0, service: ECHO }));
    assert_eq!(s.next(0), Some(Start { index: index_of(1), entry: 1, place: 1, service: FS }));
    assert_eq!(s.next(0), None);
    s.started(ECHO);
    assert!(s.running(ECHO) && !s.running(FS));
    assert_eq!((index_of(0), index_of(1)), (3, 4), "the ordinal, not the place");
    assert_eq!(index_of(SERVICE_SLOTS - 1), 7, "the last one before the places of the apps from the card");
}

#[test]
fn a_crash_loop_restarts_at_1_4_16_s_then_fails_and_the_other_service_is_untouched() {
    let (mut s, _b) = sup();
    s.next(0);
    s.next(0);
    s.started(ECHO);
    s.started(FS);
    let rogue = index_of(1);
    let mut now = 10;
    for wait in [1_000u64, 4_000, 16_000] {
        assert_eq!(s.ended(rogue, now), Ended::Restarting(FS));
        assert_eq!(s.due(), Some(now + wait));
        assert_eq!(s.next(now + wait - 1), None, "not before the backoff");
        assert_eq!(s.next(now + wait), Some(Start { index: index_of(1), entry: 1, place: 1, service: FS }));
        s.started(FS);
        now += wait + 1;
    }
    assert_eq!(s.ended(rogue, now), Ended::Failed { service: FS, bound: true });
    assert!(s.failed(FS) && !s.failed(ECHO));
    assert_eq!(s.next(u64::MAX), None);
    assert!(s.running(ECHO));
    assert_eq!(s.ended(index_of(3), now), Ended::Unknown);
}

#[test]
fn a_deferred_or_failed_start_is_told_apart() {
    let (mut s, _b) = sup();
    s.next(0);
    s.defer(ECHO, 20);
    assert_eq!(
        s.next(19),
        Some(Start { index: index_of(1), entry: 1, place: 1, service: FS }),
        "the other service goes on"
    );
    assert_eq!(s.next(20), Some(Start { index: index_of(0), entry: 0, place: 0, service: ECHO }));
    assert_eq!(s.start_failed(ECHO, 20), Ended::Restarting(ECHO));
    assert_eq!(s.due(), Some(1_020));
}

#[test]
fn an_empty_table_supervises_nothing() {
    let b = table(&[]);
    let mut s = Supervisor::new(&SysTable::parse(&b).unwrap());
    assert_eq!(s.next(0), None);
    assert_eq!(s.due(), None);
    assert!(!s.failed(ECHO));
}

#[test]
fn an_end_that_overtakes_its_start_reply_leaves_the_endpoint_unbound() {
    let (mut s, _b) = sup();
    s.next(0);
    assert!(s.is_starting(ECHO), "handed out");
    // the process ended before core 1's reply reached core 0
    assert_eq!(s.ended(index_of(0), 5), Ended::Restarting(ECHO));
    assert!(!s.is_starting(ECHO), "the reply that follows must not bind: the endpoint is dead");
    // the restart's own start, and its reply, bind
    assert_eq!(s.next(1_005), Some(Start { index: index_of(0), entry: 0, place: 0, service: ECHO }));
    assert!(s.is_starting(ECHO));
    s.started(ECHO);
    assert!(!s.is_starting(ECHO) && s.running(ECHO));
}

#[test]
fn a_start_that_is_always_put_off_gives_up() {
    let (mut s, _b) = sup();
    let first = Start { index: index_of(0), entry: 0, place: 0, service: ECHO };
    assert_eq!(s.next(0), Some(first));
    for n in 0..MAX_DEFERS as u64 {
        assert!(s.defer(ECHO, n), "{n}");
        assert_eq!(s.next(n), Some(first), "due again at once");
    }
    assert!(!s.defer(ECHO, 999), "past the cap the caller counts a failed start");
    assert_eq!(s.start_failed(ECHO, 1_000), Ended::Restarting(ECHO));
    assert_eq!(s.next(2_000), Some(first));
    assert!(s.defer(ECHO, 2_050), "the count starts over with the next start");
}

#[test]
fn each_services_backoff_is_its_own() {
    let (mut s, _b) = sup();
    s.next(0);
    s.next(0);
    // the first service fails to start at 0 and again at its first retry; the other one crashes later
    assert_eq!(s.start_failed(ECHO, 0), Ended::Restarting(ECHO));
    assert_eq!(s.due_of(ECHO), Some(1_000));
    assert_eq!(s.ended(index_of(1), 900), Ended::Restarting(FS));
    assert_eq!(s.due_of(FS), Some(1_900), "not the other service's earlier deadline");
    assert_eq!(s.due(), Some(1_000), "the timer's earliest is the minimum");
    assert_eq!(s.next(1_000).map(|x| x.service), Some(ECHO));
    assert_eq!(s.start_failed(ECHO, 1_000), Ended::Restarting(ECHO));
    assert_eq!(s.due_of(ECHO), Some(5_000), "4 s after the second failure");
    assert_eq!(s.next(1_900).map(|x| x.service), Some(FS));
    s.started(FS);
    assert_eq!(s.next(5_000).map(|x| x.service), Some(ECHO));
    assert_eq!(s.start_failed(ECHO, 5_000), Ended::Restarting(ECHO));
    assert_eq!(s.due_of(ECHO), Some(21_000), "16 s after the third");
}

#[test]
fn an_image_refused_for_good_fails_at_once_and_spends_nothing() {
    let (mut s, _b) = sup();
    s.next(0);
    assert_eq!(s.give_up(ECHO), Ended::Failed { service: ECHO, bound: false });
    assert!(s.failed(ECHO) && !s.failed(FS));
    assert_eq!(s.next(u64::MAX).map(|x| x.service), Some(FS), "the other service still starts");
    assert_eq!(s.next(u64::MAX), None, "the failed one never");
    assert_eq!(s.give_up(99), Ended::Unknown);
}

#[test]
fn the_restart_time_logged_is_the_failing_services_own() {
    let (mut s, _b) = sup();
    s.next(0);
    s.next(0);
    assert_eq!(s.start_failed(ECHO, 0), Ended::Restarting(ECHO));
    assert_eq!(s.ended(index_of(1), 50), Ended::Restarting(FS));
    // at 60 ms: ECHO restarts at 1000, FS at 1050; the minimum (what `due()` gives) is ECHO's, wrong for FS
    assert_eq!(s.restart_in(ECHO, 60), 940);
    assert_eq!(s.restart_in(FS, 60), 990, "not 940, the other service's deadline");
    assert_eq!(s.restart_in(ECHO, 5_000), 0, "already due");
    assert_eq!(s.restart_in(99, 60), 0, "no such service");
}

#[test]
fn only_deterministic_image_checks_fail_a_service_for_good() {
    use crate::svcsup::{retry_of, LoadFail::*, Retry};
    for f in [FlashRead, NoStaging, NoBundle, HashMismatch] {
        assert_eq!(retry_of(f), Retry::Backoff, "{f:?} can be a bad read");
    }
    for f in [OutsideBundle, NoPlace, Elf, Manifest, ColdNotReady] {
        assert_eq!(retry_of(f), Retry::ForBoot, "{f:?} fails again on the same bytes");
    }
}

#[test]
fn a_failure_says_whether_the_service_was_bound_in_the_life_that_ended() {
    let (mut s, _b) = sup();
    // never started: refused for good at once, nothing was bound
    s.next(0);
    assert_eq!(s.give_up(ECHO), Ended::Failed { service: ECHO, bound: false });
    // ran, then crashed out of restarts: bound in its last life
    let (mut s, _b) = sup();
    s.next(0);
    s.started(ECHO);
    let mut now = 0;
    let end = loop {
        match s.ended(index_of(0), now) {
            Ended::Restarting(_) => {
                now += 100_000;
                s.next(now);
                // each restart is a life that binds and then dies
                s.started(ECHO);
            }
            e => break e,
        }
    };
    assert_eq!(end, Ended::Failed { service: ECHO, bound: true });
    // a restart whose start fails never binds: the earlier life's binding is gone, so this failure is unbound
    let (mut s, _b) = sup();
    s.next(0);
    s.started(ECHO);
    assert_eq!(s.ended(index_of(0), 10), Ended::Restarting(ECHO));
    s.next(2_000);
    let mut e = s.start_failed(ECHO, 2_000);
    let mut now = 2_000;
    while let Ended::Restarting(_) = e {
        now += 100_000;
        s.next(now);
        e = s.start_failed(ECHO, now);
    }
    assert_eq!(e, Ended::Failed { service: ECHO, bound: false });
}

#[test]
fn a_service_id_finds_its_process_index_and_an_unknown_id_finds_none() {
    let (s, _b) = sup();
    assert_eq!(s.index_of_service(ECHO), Some(index_of(0)));
    assert_eq!(s.index_of_service(FS), Some(index_of(1)));
    assert_eq!(s.index_of_service(99), None);
    assert_eq!(Supervisor::EMPTY.index_of_service(ECHO), None, "no services at all");
}

#[test]
fn the_cold_entrys_answers_map_to_the_load_failures_with_the_right_retry() {
    use crate::svcsup::{
        cold_result, retry_of, LoadFail::*, Retry, COLD_ELF, COLD_HASH, COLD_MANIFEST, COLD_OK, COLD_PLACE,
    };
    assert_eq!(cold_result(COLD_OK), Ok(()));
    let table = [
        (COLD_HASH, HashMismatch, Retry::Backoff), // a bit flip in staging fails it once
        (COLD_PLACE, NoPlace, Retry::ForBoot),
        (COLD_ELF, Elf, Retry::ForBoot),
        (COLD_MANIFEST, Manifest, Retry::ForBoot),
    ];
    for (code, fail, retry) in table {
        assert_eq!(cold_result(code), Err(fail), "code {code}");
        assert_eq!(retry_of(fail), retry);
    }
    for unknown in [-1, 5, 99, i32::MAX, i32::MIN] {
        let f = cold_result(unknown).unwrap_err();
        assert_eq!(retry_of(f), Retry::ForBoot, "unknown code {unknown} is never a transient fault");
    }
}

/// Home (a core app, app place 0) between two services, as a prod table will carry it.
fn sup_with_home() -> Supervisor {
    let b = table(&[entry("echo", 1, ECHO, 1, 0, 1), entry("Home", 0, 0, 0, 0, 0), entry("rogue", 1, FS, 1, 1, 1)]);
    Supervisor::new(&SysTable::parse(&b).unwrap())
}

#[test]
fn a_core_app_starts_in_table_order_at_its_own_index_and_a_service_keeps_its_index() {
    let mut s = sup_with_home();
    let home = core_key(0);
    assert_eq!(s.next(0), Some(Start { index: index_of(0), entry: 0, place: 0, service: ECHO }));
    assert_eq!(s.next(0), Some(Start { index: 0, entry: 1, place: 0, service: home }), "process 0, app place 0");
    assert_eq!(
        s.next(0),
        Some(Start { index: index_of(1), entry: 2, place: 1, service: FS }),
        "the ordinal among services only"
    );
    assert_eq!(s.next(0), None);
    assert_eq!(s.index_of_service(home), Some(0));
    assert_eq!(s.at_index(0), Some((home, 1)));
    assert_eq!(s.at_index(index_of(1)), Some((FS, 2)));
    assert_eq!(s.at_index(1), None);
    assert!(is_core_key(home) && !is_core_key(ECHO));
}

#[test]
fn a_core_app_that_ends_with_restart_never_fails_for_good_and_its_end_is_found_by_index() {
    let mut s = sup_with_home();
    let home = core_key(0);
    while s.next(0).is_some() {}
    for k in [ECHO, home, FS] {
        s.started(k);
    }
    assert!(s.running(home));
    assert_eq!(s.ended(0, 100), Ended::Failed { service: home, bound: true });
    assert!(s.failed(home) && !s.failed(ECHO));
    assert_eq!(s.next(1_000_000), None, "never restarts");
    assert_eq!(s.ended(1, 100), Ended::Unknown, "no core app at index 1");
}

#[test]
fn a_core_app_is_in_the_health_window_so_good_waits_for_it() {
    use crate::health::{Health, WINDOW_MS};
    let mut s = sup_with_home();
    let mut h = Health::for_supervisor(&s);
    while s.next(0).is_some() {}
    for k in [ECHO, FS] {
        s.started(k);
    }
    // the services alone are up: Home is not, so no GOOD however long the window runs
    for t in (0..=WINDOW_MS + 1000).step_by(100) {
        h.observe(&s, t);
    }
    assert!(!h.may_confirm_good(WINDOW_MS + 1000), "Home is not up");
    s.started(core_key(0));
    let t0 = WINDOW_MS + 1000;
    for t in (t0..=t0 + WINDOW_MS + 1000).step_by(100) {
        h.observe(&s, t);
    }
    assert!(h.may_confirm_good(t0 + WINDOW_MS + 1000), "all three up for the window");
    // Home ends before GOOD (a trial) and never restarts: GOOD is out for the boot (#863: after GOOD it does restart)
    s.ended(0, t0 + WINDOW_MS + 1100);
    h.observe(&s, t0 + WINDOW_MS + 1200);
    assert!(!h.may_confirm_good(t0 + WINDOW_MS + 1200));
}

#[test]
fn home_ending_before_good_is_gone_for_good_and_after_good_it_comes_back_with_backoff() {
    // before GOOD: the old rule, one end and it is failed
    let mut trial = sup_with_home();
    let home = core_key(0);
    while trial.next(0).is_some() {}
    trial.started(ECHO);
    trial.started(home);
    trial.started(FS);
    assert_eq!(trial.ended(0, 50_000), Ended::Failed { service: home, bound: true });
    assert!(trial.failed(home));
    // after GOOD: three restarts with the services' 1, 4 and 16 s, then it is failed for good
    let mut s = sup_with_home();
    while s.next(0).is_some() {}
    s.started(ECHO);
    s.started(home);
    s.started(FS);
    s.good_written();
    let mut now = 50_000;
    for wait in crate::restart::BACKOFF_MS {
        assert_eq!(s.ended(0, now), Ended::Restarting(home));
        assert_eq!(s.next(now + wait - 1), None, "not before its backoff");
        assert_eq!(s.next(now + wait), Some(Start { index: 0, entry: 1, place: 0, service: home }));
        s.started(home);
        now += wait + 100;
    }
    assert_eq!(s.ended(0, now), Ended::Failed { service: home, bound: true });
    assert!(s.failed(home));
}

#[test]
fn a_core_app_that_already_failed_is_not_revived_by_good() {
    let mut s = sup_with_home();
    let home = core_key(0);
    while s.next(0).is_some() {}
    s.started(ECHO);
    s.started(home);
    s.started(FS);
    s.ended(0, 50_000);
    s.good_written();
    assert!(s.failed(home));
    assert_eq!(s.next(1_000_000), None);
}

#[test]
fn a_core_app_that_hits_enoent_while_its_service_is_in_backoff_is_restarted_once_it_is_up() {
    let mut s = sup_with_home();
    let home = core_key(0);
    // echo and Home start; fs (rogue) fails its first start and is in backoff
    while s.next(0).is_some() {}
    s.started(ECHO);
    s.started(home);
    assert!(matches!(s.start_failed(FS, 10), Ended::Restarting(FS)));
    // Home ends (ENOENT): restart policy is Never, yet it waits, free of restarts
    assert_eq!(s.ended(0, 100), Ended::Restarting(home));
    assert!(!s.failed(home));
    assert_eq!(s.next(500), None);
    assert_eq!(s.next(1_100), Some(Start { index: 0, entry: 1, place: 0, service: home }));
    // the service is still down: Home ends again and waits again
    assert_eq!(s.ended(0, 1_150), Ended::Restarting(home));
    assert_eq!(s.next(1_010), Some(Start { index: index_of(1), entry: 2, place: 1, service: FS }));
    s.started(FS);
    assert_eq!(s.next(2_200), Some(Start { index: 0, entry: 1, place: 0, service: home }));
    s.started(home);
    assert!(s.running(home) && s.running(FS));
}

#[test]
fn a_core_app_whose_service_failed_for_good_fails_for_good_too() {
    let mut s = sup_with_home();
    let home = core_key(0);
    while s.next(0).is_some() {}
    s.started(ECHO);
    s.started(home);
    assert_eq!(s.give_up(FS), Ended::Failed { service: FS, bound: false });
    assert_eq!(s.ended(0, 100), Ended::Failed { service: home, bound: true }, "ForBoot: the diag screen");
}

#[test]
fn a_core_app_waits_for_its_service_a_bounded_number_of_times() {
    let mut s = sup_with_home();
    let home = core_key(0);
    while s.next(0).is_some() {}
    s.started(ECHO);
    s.started(home);
    s.start_failed(FS, 0);
    for i in 0..MAX_DEP_WAITS as u64 {
        assert_eq!(s.ended(0, i), Ended::Restarting(home));
        s.next(i + DEP_WAIT_MS);
        s.started(home);
    }
    assert!(matches!(s.ended(0, 99), Ended::Failed { .. }));
}

/// #831: storage failure is not a firmware regression. The kernel's loop in miniature: every 500 ms it starts what is due,
/// ends fs `FS_LIFE_MS` after each start, reports the medium touch where `touches(life)` says so, and observes the health window.
mod storage {
    use super::*;
    use crate::health::Health;

    /// Whether GOOD may be written after 70 s, and whether storage shows as degraded.
    fn boot(crashes: bool, touches: impl Fn(u32) -> bool) -> (bool, bool) {
        let (mut s, _b) = sup();
        let mut h = Health::for_supervisor(&s);
        let (mut life, mut fs_up_at) = (0u32, None::<u64>);
        for step in 0..=140u64 {
            let now = step * 500;
            while let Some(st) = s.next(now) {
                s.started(st.service);
                if st.service == FS {
                    (life, fs_up_at) = (life + 1, Some(now));
                }
            }
            if crashes && fs_up_at.is_some_and(|t| now >= t + 200) {
                fs_up_at = None;
                if touches(life) {
                    s.medium_reached(FS);
                }
                s.ended(index_of(1), now);
            }
            h.observe(&s, now);
        }
        (h.may_confirm_good(70_000), h.storage_degraded())
    }

    #[test]
    fn fs_crashing_on_every_boot_after_touching_the_medium_still_gives_good() {
        assert_eq!(boot(true, |_| true), (true, true));
    }

    #[test]
    fn fs_crashing_before_it_touches_the_medium_holds_good_back() {
        assert_eq!(boot(true, |_| false), (false, false));
    }

    #[test]
    fn only_the_last_life_decides_so_a_late_firmware_crash_is_not_excused_by_an_early_touch() {
        // lives 1..3 touched the medium, the final life (4) died in init: firmware
        assert_eq!(boot(true, |life| life < 4), (false, false));
    }

    #[test]
    fn a_death_before_any_medium_contact_sticks_for_the_boot() {
        // lives 1 and 2 died in init, life 3 touched the medium and crashed: still firmware
        assert_eq!(boot(true, |life| life != 1), (false, false));
    }

    #[test]
    fn no_card_blank_card_or_corrupt_card_with_fs_running_gives_good() {
        // fs answers ENODEV, an empty volume or an error and stays up: nothing ends, the window fills
        assert_eq!(boot(false, |_| false), (true, false));
    }

    #[test]
    fn a_service_that_never_reached_the_medium_is_not_a_storage_failure() {
        let (mut s, _b) = sup();
        s.next(0);
        s.next(0);
        s.started(ECHO);
        s.started(FS);
        s.medium_reached(ECHO); // ignored for the verdict of fs
        let mut now = 10;
        for wait in [1_000u64, 4_000, 16_000, 0] {
            s.ended(index_of(1), now);
            now += wait;
            s.next(now);
            s.started(FS);
        }
        assert!(s.failed(FS) && !s.storage_failed(FS));
    }
}

/// #841: Settings and Status are launch-only: the supervisor never starts them, they hold no health slot (GOOD does
/// not wait for them), and the launcher is the one that knows them.
#[test]
fn launch_only_core_apps_are_not_supervised_and_not_in_the_health_window() {
    let b = table(&[
        entry("gfx", 1, 4, 1, 1, 1),
        entry("Home", 0, 0, 0, 0, 0),
        entry("Settings", 0, 0, 0, 1, 0),
        entry("Status", 0, 0, 0, 2, 0),
    ]);
    let t = SysTable::parse(&b).unwrap();
    let mut s = Supervisor::new(&t);
    assert_eq!(s.next(0), Some(Start { index: index_of(0), entry: 0, place: 1, service: 4 }));
    assert_eq!(s.next(0), Some(Start { index: 0, entry: 1, place: 0, service: core_key(0) }));
    assert_eq!(s.next(0), None, "nothing else starts at boot, now or later");
    assert_eq!(s.next(1_000_000), None);
    assert_eq!(s.services().collect::<Vec<_>>(), [(0, 4), (1, core_key(0))], "two health slots, no gaps");
    assert_eq!(s.at_index(1), None);
    assert_eq!(s.ended(2, 5), Ended::Unknown, "an end of a launch-only app is not the supervisor's");
    let l = crate::launch::Launcher::new(&t);
    assert!(!l.owns(0) && l.owns(1) && l.owns(2) && !l.owns(3));
}

fn shared_table() -> Vec<u8> {
    table(&[
        entry("gfx", 1, 4, 1, 1, 1),
        entry("Home", 0, 0, 0, 0, 0),
        entry("Settings", 0, 0, 0, 1, 0),
        entry("Status", 0, 0, 0, 2, 0),
        entry("Updater", 0, 0, 0, SHARED as u8, 0),
        entry("Apps", 0, 0, 0, SHARED as u8, 0),
    ])
}

fn held() -> crate::launch::Held {
    let h = lichen_abi::msg::Header {
        service: 0,
        version: 1,
        kind: lichen_abi::msg::Kind::Request,
        op: 0,
        len: 0,
        txn: 1,
        status: 0,
    };
    crate::launch::Held { p: 0, h }
}

/// #864: core apps share a place, Status too since #874. One runs at a time: a Spawn of the other while one is booked,
/// starting or running is refused EBUSY, and a process at that place is the app that was started, by entry and by name.
#[test]
fn core_apps_share_a_place_one_at_a_time_and_each_is_itself() {
    let b = shared_table();
    let t = SysTable::parse(&b).unwrap();
    let mut l = crate::launch::Launcher::new(&t);
    l.book_spawn(7, "Apps", held()).unwrap();
    assert_eq!(l.book_spawn(7, "Updater", held()), Err(lichen_abi::err::EBUSY), "booked: the place is taken");
    let go = l.next_start(0).unwrap();
    let want = (SHARED, SHARED, "Apps", 5);
    assert_eq!((go.index, go.place, go.name, go.entry), want, "its own entry, so its own grant");
    assert_eq!(l.book_spawn(7, "Updater", held()), Err(lichen_abi::err::EBUSY), "starting");
    assert_eq!(l.book_spawn(7, "Status", held()), Err(lichen_abi::err::EBUSY), "Status has no place of its own");
    assert_eq!(l.table_name(SHARED), Some("Apps"));
    l.started(SHARED, 0x103);
    assert_eq!(l.book_spawn(7, "Updater", held()), Err(lichen_abi::err::EBUSY), "running");
    assert_eq!(l.book_spawn(7, "Apps", held()), Err(lichen_abi::err::EBUSY), "and itself is not started twice");
    // its end is Apps's, and Updater's record is untouched
    l.ended(SHARED, crate::sched::End::Exit(0));
    assert!(matches!(l.at(SHARED).map(|r| (r.name, r.st)), Some(("Apps", crate::launch::St::Gone(0x103, _)))));
    assert_eq!(l.name(SHARED), Some("Apps"), "after the end the place still names the one that ran");
    // the other app starts once the first ended; its process is the Updater's, not Apps's
    l.book_spawn(7, "Updater", held()).unwrap();
    let go = l.next_start(1).unwrap();
    assert_eq!((go.index, go.name, go.entry), (SHARED, "Updater", 4));
    l.started(SHARED, 0x203);
    assert_eq!(l.table_name(SHARED), Some("Updater"));
    assert!(matches!(l.at(SHARED).map(|r| (r.name, r.st)), Some(("Updater", crate::launch::St::Running(0x203)))));
    // a kill at the place goes to the running one
    l.parent_ended(0);
    assert_eq!(l.take_kill(), Some(SHARED));
    l.ended(SHARED, crate::sched::End::Killed);
    assert_eq!(l.name(SHARED), Some("Updater"));
    // the other places stay their own
    assert!(l.owns(1) && l.owns(SHARED) && !l.owns(0) && !l.owns(SERVICE_BASE));
}

/// What the kernel does with a launch (`prod::svc::launch_step`): the place must be Free in the book, else "not yet".
fn try_start(
    book: &mut crate::life::Book<16>,
    l: &mut crate::launch::Launcher<'static>,
    now: u32,
    pid: u32,
) -> Option<crate::launch::Launch<'static>> {
    let go = l.next_start(now)?;
    if book.begin_start(go.index).is_err() {
        l.deferred(go.index, now);
        return None;
    }
    book.sent(go.index, 1).unwrap();
    book.started(go.index, true, 1).unwrap();
    l.started(go.index, pid);
    Some(go)
}

/// #864: a launch at the shared place stays "not yet" until the previous occupant is reaped, not merely until it has
/// exited, and after the wait bound it answers EBUSY; once the place is reaped and scrubbed the other app starts.
#[test]
fn a_launch_at_the_shared_place_waits_for_the_reap_and_not_only_the_exit() {
    use crate::life::{Book, Reap};
    let table: &'static [u8] = std::boxed::Box::leak(shared_table().into_boxed_slice());
    let t = SysTable::parse(table).unwrap();
    let mut l = crate::launch::Launcher::new(&t);
    let mut book = Book::<16>::new();
    l.book_spawn(7, "Updater", held()).unwrap();
    assert!(try_start(&mut book, &mut l, 0, 0x103).is_some());
    // the Updater exits: the process is over, its place is Reaping
    book.ended(SHARED, crate::sched::End::Exit(0)).unwrap();
    l.ended(SHARED, crate::sched::End::Exit(0));
    l.book_spawn(7, "Apps", held()).unwrap();
    // core 1 still holds views of its memory: the reap waits, and so does Apps
    for now in (0..4000).step_by(60) {
        assert_eq!(book.reaped(SHARED, Reap::Wait), Ok(false));
        assert!(try_start(&mut book, &mut l, now, 0x203).is_none(), "not reaped at {now}");
    }
    assert!(l.at(SHARED).is_some_and(|r| r.spawn_ans.is_none()), "still waiting inside the bound");
    // the reap finishes (its pages zeroed): the next try starts Apps, as Apps
    assert_eq!(book.reaped(SHARED, Reap::Done { zeroed: true }), Ok(true));
    let go = try_start(&mut book, &mut l, 4100, 0x203).expect("free now");
    assert_eq!((go.name, go.entry), ("Apps", 5));
    assert!(l.at(SHARED).is_some_and(|r| r.spawn_ans == Some(Ok(0x203))));
    // a place that is never reaped answers the Spawn EBUSY after the bound, not a start
    let mut l = crate::launch::Launcher::new(&t);
    let mut book = Book::<16>::new();
    l.book_spawn(7, "Updater", held()).unwrap();
    try_start(&mut book, &mut l, 0, 0x103).unwrap();
    book.ended(SHARED, crate::sched::End::Killed).unwrap();
    l.ended(SHARED, crate::sched::End::Killed);
    l.book_spawn(7, "Apps", held()).unwrap();
    for now in (0..6000).step_by(60) {
        assert!(try_start(&mut book, &mut l, now, 0x203).is_none());
    }
    assert_eq!(l.at(SHARED).and_then(|r| r.spawn_ans), Some(Err(lichen_abi::err::EBUSY)));
    // a reap whose zeroing failed still frees the place but is counted: the pages stay dirty and the allocator zeroes
    // them before any grant (palloc::scrub::a_start_on_dirty_pages_waits_for_the_scrub)
    assert_eq!(book.reaped(SHARED, Reap::Done { zeroed: false }), Ok(true));
    assert_eq!(book.counters.dirty_reaps, 1);
}

/// #864: a secret vault, like any identity a service trusts, comes from the caller's own pid and the launcher's book of
/// who it started, never from who holds the place now: a call from the old occupant's pid, or from a pid nobody started,
/// is nobody's, and the same place names the Updater and Apps by turns.
#[test]
fn identity_at_the_shared_place_is_the_pid_the_launcher_started_not_the_place() {
    use crate::life::{Book, Reap};
    let table: &'static [u8] = std::boxed::Box::leak(shared_table().into_boxed_slice());
    let t = SysTable::parse(table).unwrap();
    let mut l = crate::launch::Launcher::new(&t);
    let mut book = Book::<16>::new();
    let (updater_pid, apps_pid) = (0x103, 0x203);
    l.book_spawn(7, "Updater", held()).unwrap();
    try_start(&mut book, &mut l, 0, updater_pid).unwrap();
    assert_eq!(l.table_name_of(SHARED, updater_pid), Some("Updater"));
    assert_eq!(l.table_name_of(SHARED, apps_pid), None, "a pid nobody started");
    assert_eq!(
        crate::procman::core_app_at(SHARED, l.table_name_of(SHARED, updater_pid).unwrap_or("?")),
        Some("updater")
    );
    book.ended(SHARED, crate::sched::End::Exit(0)).unwrap();
    l.ended(SHARED, crate::sched::End::Exit(0));
    assert_eq!(l.table_name_of(SHARED, updater_pid), None, "the ended occupant's pid names nobody");
    book.reaped(SHARED, Reap::Done { zeroed: true }).unwrap();
    l.book_spawn(7, "Apps", held()).unwrap();
    try_start(&mut book, &mut l, 100, apps_pid).unwrap();
    assert_eq!(l.table_name_of(SHARED, apps_pid), Some("Apps"));
    assert_eq!(l.table_name_of(SHARED, updater_pid), None, "the old pid, still in a late call, is not Apps");
    assert_eq!(crate::procman::core_app_at(SHARED, l.table_name_of(SHARED, updater_pid).unwrap_or("?")), None);
    assert_eq!(crate::procman::core_app_at(SHARED, l.table_name_of(SHARED, apps_pid).unwrap_or("?")), Some("apps"));
}

/// #965: a cause from outside must not use up a service's restarts for good, and a trial must gain nothing by that.
mod refunds {
    use super::*;
    use crate::health::{Health, WINDOW_MS};
    use crate::restart::{BACKOFF_MS, WELL_MS};

    /// Ends `index` after each life of `up` ms, `lives` times at most: how many ends it took to be failed for good.
    fn ends_until_failed(s: &mut Supervisor, index: usize, key: u16, up: u64, lives: usize) -> Option<usize> {
        let mut now = 0;
        for n in 1..=lives {
            now += up;
            if matches!(s.ended(index, now), Ended::Failed { .. }) {
                return Some(n);
            }
            now = s.due_of(key).unwrap();
            assert!(s.next(now).is_some());
            s.started(key);
        }
        None
    }

    fn up(good: bool) -> Supervisor {
        let mut s = sup_with_home();
        while s.next(0).is_some() {}
        for k in [ECHO, core_key(0), FS] {
            s.started(k);
        }
        if good {
            s.good_written();
        }
        s
    }

    #[test]
    fn after_good_what_runs_well_comes_back_and_what_keeps_failing_does_not() {
        for (index, key) in [(index_of(1), FS), (0, core_key(0))] {
            assert_eq!(ends_until_failed(&mut up(true), index, key, WELL_MS, 40), None, "{key:#x}");
            assert_eq!(ends_until_failed(&mut up(true), index, key, WELL_MS / 2, 40), Some(BACKOFF_MS.len() + 1));
        }
    }

    #[test]
    fn during_a_trial_the_restarts_are_per_boot_and_the_fourth_end_withholds_good() {
        let mut s = up(false);
        assert_eq!(ends_until_failed(&mut s, index_of(1), FS, 10 * WELL_MS, 40), Some(BACKOFF_MS.len() + 1));
        let mut h = Health::for_supervisor(&s);
        let t0 = 100 * WELL_MS;
        for t in (t0..=t0 + 2 * WINDOW_MS).step_by(500) {
            h.observe(&s, t);
        }
        assert!(!h.may_confirm_good(t0 + 2 * WINDOW_MS));
    }

    #[test]
    fn during_a_trial_a_long_life_gives_home_no_waits_back() {
        let mut s = up(false);
        s.start_failed(FS, 0); // from here on a service is pending
        let mut now = 0;
        for _ in 0..MAX_DEP_WAITS {
            now += WELL_MS;
            assert_eq!(s.ended(0, now), Ended::Restarting(core_key(0)));
            now += DEP_WAIT_MS;
            while let Some(st) = s.next(now) {
                if st.service != FS {
                    s.started(st.service);
                }
            }
        }
        assert!(matches!(s.ended(0, now + WELL_MS), Ended::Failed { .. }));
    }

    #[test]
    fn a_long_life_that_ends_while_a_service_is_pending_gives_the_restarts_back_too() {
        let (mut s, home) = (up(true), core_key(0));
        // Home uses up its restarts in quick ends
        let mut now = 0;
        for _ in 0..BACKOFF_MS.len() {
            assert_eq!(s.ended(0, now), Ended::Restarting(home));
            now = s.due_of(home).unwrap();
            assert!(s.next(now).is_some());
            s.started(home);
        }
        // then it runs well, and ends while a service waits for its restart
        assert_eq!(s.ended(index_of(1), now), Ended::Restarting(FS));
        now += WELL_MS;
        assert_eq!(s.ended(0, now), Ended::Restarting(home), "a wait for the service");
        now += DEP_WAIT_MS;
        while let Some(st) = s.next(now) {
            s.started(st.service);
        }
        assert!(s.running(home) && s.running(FS));
        assert_eq!(s.ended(0, now + 1), Ended::Restarting(home), "one quick end is not the last");
    }

    #[test]
    fn a_service_that_never_restarts_still_does_not() {
        let b = table(&[entry("echo", 1, ECHO, 1, 0, 0)]);
        let mut s = Supervisor::new(&SysTable::parse(&b).unwrap());
        s.next(0);
        s.started(ECHO);
        s.good_written();
        assert!(matches!(s.ended(index_of(0), WELL_MS), Ended::Failed { .. }));
    }
}
