extern crate std;
use super::*;
use std::vec::Vec;

#[test]
fn the_curve_is_monotonic_and_percent_follows_it() {
    assert!(CURVE_MV.windows(2).all(|w| w[0] < w[1]));
    assert_eq!((percent(0), percent(3_300), percent(4_200), percent(5_000)), (0, 0, 100, 100));
    assert_eq!(percent(3_500), 5);
    assert_eq!(percent(3_790), 50);
    let mut last = 0;
    for mv in 3_200..4_300 {
        let p = percent(mv);
        assert!(p >= last, "{mv} mV");
        last = p;
    }
}

#[test]
fn battery_warns_once_with_hysteresis() {
    let mut b = Battery::new();
    assert_eq!(b.update(0, 3_800, false), Event::None);
    assert_eq!(b.update(1, 3_400, false), Event::Warn);
    assert_eq!(b.update(2, 3_390, false), Event::None, "once");
    assert_eq!(b.update(3, 3_450, false), Event::None, "inside the hysteresis band");
    assert_eq!(b.update(4, 3_500, false), Event::WarnCleared);
    assert_eq!(b.update(5, 3_400, false), Event::Warn, "warns again after clearing");
}

#[test]
fn battery_powers_off_only_after_the_dwell_and_never_while_charging() {
    let mut b = Battery::new();
    assert_eq!(b.update(1_000, 3_300, false), Event::Warn);
    assert_eq!(b.update(1_000 + BATT_OFF_DWELL_MS - 1, 3_290, false), Event::None);
    // a recovery above the threshold restarts the dwell
    assert_eq!(b.update(1_000 + BATT_OFF_DWELL_MS, 3_320, false), Event::None);
    assert_eq!(b.update(20_000, 3_300, false), Event::None);
    assert_eq!(b.update(20_000 + BATT_OFF_DWELL_MS, 3_300, false), Event::PowerOff);
    assert_eq!(b.update(60_000, 3_000, false), Event::None, "latched: reported once");

    let mut c = Battery::new();
    for t in (0..60_000).step_by(1_000) {
        assert_ne!(c.update(t, 3_250, true), Event::PowerOff, "charging at {t}");
    }
    // unplugging restarts the dwell from the first low, uncharged reading
    assert_eq!(c.update(60_000, 3_250, false), Event::None);
    assert_eq!(c.update(60_000 + BATT_OFF_DWELL_MS, 3_250, false), Event::PowerOff);
}

#[test]
fn battery_ignores_a_missing_reading_and_survives_the_clock_wrapping() {
    let mut b = Battery::new();
    assert_eq!(b.update(0, 0, false), Event::None);
    let start = u32::MAX - 4_000;
    assert_eq!(b.update(start, 3_300, false), Event::Warn);
    assert_eq!(b.update(start.wrapping_add(BATT_OFF_DWELL_MS), 3_300, false), Event::PowerOff);
}

fn feed(m: &mut (Thermal, Limits), temps: &[i32]) -> Vec<Event> {
    temps.iter().map(|&c| m.0.update(&m.1, c)).collect()
}

#[test]
fn thermal_warns_and_clears_after_two_readings_at_the_die_limits() {
    use Event::{None as N, Warn, WarnCleared};
    let mut t = (Thermal::new(), DIE);
    // a die at 65 C is ordinary: the 60 C of the cell sensor must not apply to it
    assert_eq!(feed(&mut t, &[65_000, 65_000, 65_000]), [N, N, N]);
    assert_eq!(feed(&mut t, &[75_000, 74_000, 75_000, 75_000, 76_000]), [N, N, N, Warn, N]);
    assert_eq!(feed(&mut t, &[69_000, 71_000, 69_000, 69_000]), [N, N, N, WarnCleared]);
}

#[test]
fn thermal_shuts_down_on_two_readings_at_the_limit_and_latches() {
    use Event::{None as N, PowerOff};
    let mut t = (Thermal::new(), DIE);
    assert_eq!(feed(&mut t, &[90_000, 89_000, 90_000]), [N, Event::Warn, N], "one glitch is not enough");
    assert_eq!(feed(&mut t, &[91_000, 95_000]), [PowerOff, N]);
}

#[test]
fn thermal_shuts_down_on_a_fast_rise_only_from_the_floor_and_inside_the_window() {
    use Event::{None as N, PowerOff};
    let mut cold = (Thermal::new(), DIE);
    assert_eq!(feed(&mut cold, &[20_000, 45_000, 55_000]), [N, N, N], "warming below the floor");
    let mut fast = (Thermal::new(), DIE);
    assert_eq!(feed(&mut fast, &[40_000, 62_000, 63_000]), [N, N, PowerOff]);
    // the same 22 K spread over more than 60 s is no fast rise
    let mut slow = (Thermal::new(), DIE);
    let ramp: Vec<i32> = (0..23).map(|i| 50_000 + i * 1_000).collect();
    assert!(feed(&mut slow, &ramp).iter().all(|&e| e == N));
}

#[test]
fn a_missing_or_impossible_reading_restarts_the_counts_and_the_window() {
    use Event::None as N;
    let mut t = (Thermal::new(), DIE);
    assert_eq!(feed(&mut t, &[95_000, 0, 95_000, 200_000, 95_000]), [N; 5]);
    let mut r = (Thermal::new(), DIE);
    assert_eq!(feed(&mut r, &[40_000, 0, 65_000, 66_000]), [N; 4], "no rise across a gap");
}

#[test]
fn a_monitor_keeps_its_peak_and_its_steepest_rise_for_the_console() {
    let mut m = (Thermal::new(), DIE);
    assert_eq!(m.0.seen(), Seen::default());
    feed(&mut m, &[-3_000, -4_000]);
    assert_eq!(m.0.seen(), Seen { now_mc: -4_000, peak_mc: -3_000, rise_mc: 0 }, "a cold badge has a peak below zero");
    feed(&mut m, &[30_000, 59_999, 58_000]);
    assert_eq!(m.0.seen(), Seen { now_mc: 58_000, peak_mc: 59_999, rise_mc: 0 }, "the limit counts from 60 degrees up");
    // no reading: nothing now, and the window starts again, so a jump over the gap is no rise
    feed(&mut m, &[0, 61_000, 63_000, 62_000]);
    assert_eq!(m.0.seen(), Seen { now_mc: 62_000, peak_mc: 63_000, rise_mc: 2_000 });
    feed(&mut m, &[0]);
    assert_eq!(m.0.seen(), Seen { now_mc: 0, peak_mc: 63_000, rise_mc: 2_000 });
    let mut b = (Thermal::new(), BOARD);
    feed(&mut b, &[34_000, 39_000, 41_500]);
    assert_eq!(b.0.seen(), Seen { now_mc: 41_500, peak_mc: 41_500, rise_mc: 7_500 }, "10 degrees would switch off");
}

#[test]
fn the_cell_sensor_has_its_own_limits() {
    use Event::{None as N, PowerOff, Warn};
    let mut b = (Thermal::new(), BOARD);
    assert_eq!(feed(&mut b, &[50_000, 50_000, 60_000, 60_000]), [N, Warn, N, PowerOff]);
    let mut rise = (Thermal::new(), BOARD);
    assert_eq!(feed(&mut rise, &[31_000, 41_000, 42_000]), [N, N, PowerOff], "10 K in the window from 40 C");
}

#[test]
fn a_dead_sensor_is_reported_once_and_never_powers_off() {
    let mut t = (Thermal::new(), BOARD);
    let lost: Vec<Event> = feed(&mut t, &[0; 40]);
    assert_eq!(lost.iter().filter(|&&e| e != Event::None).collect::<Vec<_>>(), [&Event::Lost]);
    assert_eq!(lost[11], Event::Lost, "after 60 s");
    assert_eq!(feed(&mut t, &[30_000, 30_000]), [Event::Found, Event::None]);
}

fn run_all_done(s: &mut Sequencer, now: u32) -> Vec<Step> {
    let mut out = Vec::new();
    while let Some(step) = s.poll(now) {
        out.push(step);
        s.done(step);
    }
    out
}

#[test]
fn the_sequence_runs_every_step_once_in_order_and_ends_in_deep_sleep() {
    let mut s = Sequencer::new();
    assert_eq!(s.poll(0), None, "idle until begun");
    s.begin(100, false);
    let steps = run_all_done(&mut s, 100);
    assert_eq!(
        steps,
        [Step::StopApps, Step::Notify, Step::SyncStorage, Step::BacklightOff, Step::HoldC6, Step::DeepSleep]
    );
    assert_eq!(s.skipped(), 0);
    assert_eq!(s.poll(100_000), None, "nothing after deep sleep was handed out");
}

#[test]
fn a_step_is_not_handed_out_twice_and_a_stuck_one_is_skipped_at_its_deadline() {
    let mut s = Sequencer::new();
    s.begin(0, false);
    assert_eq!(s.poll(0), Some(Step::StopApps));
    assert_eq!(s.poll(1), None, "running");
    assert_eq!(s.poll(1_999), None);
    // the apps never finish: after 2 s the sequence moves on without them
    assert_eq!(s.poll(2_000), Some(Step::Notify));
    assert_eq!(s.skipped(), 0b1);
    s.done(Step::Notify);
    assert_eq!(s.poll(2_000), Some(Step::SyncStorage));
    assert_eq!(s.poll(5_000), Some(Step::BacklightOff), "a stuck sync does not hold the power-off");
    assert_eq!(s.skipped(), 0b101);
}

#[test]
fn the_tail_cannot_be_skipped_and_a_second_begin_changes_nothing() {
    let mut s = Sequencer::new();
    s.begin(0, false);
    for step in [Step::StopApps, Step::Notify, Step::SyncStorage, Step::BacklightOff] {
        assert_eq!(s.poll(0), Some(step));
        s.done(step);
    }
    assert_eq!(s.poll(0), Some(Step::HoldC6));
    s.begin(50_000, true);
    assert_eq!(s.poll(1_000_000), None, "the hold waits for its done, however long");
    s.done(Step::HoldC6);
    assert_eq!(s.poll(1_000_000), Some(Step::DeepSleep));
}

#[test]
fn a_thermal_shutdown_jumps_to_the_tail_after_the_backstop() {
    let mut s = Sequencer::new();
    s.begin(0, true);
    assert_eq!(s.poll(0), Some(Step::StopApps));
    // apps hang; the 2 s deadline would move on, but even with the poll starved the backstop forces the tail
    assert_eq!(s.poll(THERMAL_BACKSTOP_MS), Some(Step::HoldC6));
    assert_eq!(s.skipped(), 0b1111);
    s.done(Step::HoldC6);
    assert_eq!(s.poll(THERMAL_BACKSTOP_MS), Some(Step::DeepSleep));
}

#[test]
fn power_off_wins_over_every_restart() {
    let mut b = Book::new();
    assert_eq!(b.request(PowerOp::Reboot), Ok(()));
    assert_eq!(b.request(PowerOp::Reboot), Err(err::EBUSY));
    assert_eq!(b.request(PowerOp::PowerOff), Ok(()), "replaces a booked reboot");
    assert_eq!(b.booked(), Some(PowerOp::PowerOff));
    assert_eq!(b.request(PowerOp::Reboot), Err(err::EBUSY), "power-off then reboot stays off");
    assert_eq!(b.request(PowerOp::Sleep), Err(err::EBUSY));
    assert_eq!(b.booked(), Some(PowerOp::PowerOff));
    let mut s = Book::new();
    assert_eq!(s.request(PowerOp::Sleep), Ok(()));
    assert_eq!(s.request(PowerOp::Reboot), Ok(()));
}

#[test]
fn a_late_done_for_a_skipped_step_does_not_complete_the_next_one() {
    let mut s = Sequencer::new();
    s.begin(0, false);
    assert_eq!(s.poll(0), Some(Step::StopApps));
    s.done(Step::StopApps);
    assert_eq!(s.poll(0), Some(Step::Notify));
    s.done(Step::Notify);
    assert_eq!(s.poll(0), Some(Step::SyncStorage));
    // sync is slow; the 3 s deadline passes and the sequence moves to the backlight
    assert_eq!(s.poll(3_000), Some(Step::BacklightOff));
    s.done(Step::SyncStorage); // arrives late: ignored
    assert_eq!(s.poll(3_001), None, "the backlight step is still running");
    s.done(Step::StopApps); // a step long past: ignored too
    assert_eq!(s.poll(3_001), None);
    s.done(Step::BacklightOff);
    assert_eq!(s.poll(3_001), Some(Step::HoldC6));
}

#[test]
fn a_pass_that_could_not_run_parks_and_never_requests_an_unprepared_sleep() {
    assert_eq!(end_of(None), Some(End::Park));
    assert_eq!(end_of(Some(true)), Some(End::Sleep));
    assert_eq!(end_of(Some(false)), None);
}

#[test]
fn a_booked_op_waits_for_a_card_that_programs_and_not_for_ever() {
    assert!(!card_holds(false, 0), "an idle card holds nothing");
    assert!(card_holds(true, 0) && card_holds(true, crate::blksvc::BUSY_MS as u32), "as long as the card may take");
    assert!(card_holds(true, CARD_GRACE_MS - 1) && !card_holds(true, CARD_GRACE_MS));
    assert!(!card_holds(true, u32::MAX));
}

#[test]
fn a_bus_that_never_frees_does_not_stop_the_die_readings() {
    assert_eq!(watch_due(4_999, 5_000, true), None, "not due");
    assert_eq!(watch_due(5_000, 5_000, true), Some((true, 10_000)));
    // a transfer on the wire at the due time: wait for it, so the board monitor's window is not restarted
    assert_eq!(watch_due(5_001, 5_000, false), None);
    assert_eq!(watch_due(5_999, 5_000, false), None);
    // stuck: the die is read without the board sensor, on the same 5 s grid
    assert_eq!(watch_due(6_000, 5_000, false), Some((false, 10_000)));
    // far behind, and across the clock's wrap
    assert_eq!(watch_due(20_000, 5_000, true), Some((true, 25_000)));
    assert_eq!(watch_due(500, u32::MAX - 499, false), Some((false, 4_500)));
}
