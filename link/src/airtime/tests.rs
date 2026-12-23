extern crate std;
use super::*;

const MIN: u64 = 60_000;
const HOUR: u64 = 3_600_000;

fn sec(n: u32) -> u32 {
    n * 1_000_000
}

#[test]
fn time_on_air_follows_the_semtech_formula() {
    // computed independently with Python, SF7 62.5 kHz CR 4/5 16 preamble symbols; and two other settings for DE and CR
    assert_eq!(frame_airtime_us(1, &MESH_PARAMS), 68_096);
    assert_eq!(frame_airtime_us(50, &MESH_PARAMS), 211_456);
    assert_eq!(frame_airtime_us(255, &MESH_PARAMS), 815_616);
    assert_eq!(frame_airtime_us(50, &LoraParams { sf: 12, bw_hz: 125_000, cr: 1, preamble: 8 }), 2_301_952);
    assert_eq!(frame_airtime_us(100, &LoraParams { sf: 9, bw_hz: 125_000, cr: 3, preamble: 8 }), 742_400);
    assert!(frame_airtime_us(51, &MESH_PARAMS) >= frame_airtime_us(50, &MESH_PARAMS));
}

#[test]
fn policies_are_clamped_into_the_region_cap() {
    let p = Policy::new(100, 10, 0);
    assert_eq!((p.region_cap_pm(), p.duty_pm(), p.bulk_pm()), (100, 10, 0));
    let p = Policy::new(100, 500, 500);
    assert_eq!(
        (p.duty_pm(), p.bulk_pm()),
        (100, 0),
        "class 0 takes at most the cap, and then nothing is left for bulk"
    );
    let p = Policy::new(100, 10, 500);
    assert_eq!(p.bulk_pm(), 90, "bulk gets what the cap leaves after class 0");
    assert_eq!(Policy::new(5000, 5000, 5000).region_cap_pm(), 1000);
    assert_eq!(Policy::default(), Policy::new(100, 10, 0));
}

#[test]
fn mesh_traffic_gets_its_one_percent_of_the_hour_and_not_a_millisecond_more() {
    let mut m = Meter::new(Policy::default());
    // 1 % of an hour is 36 s; 200 ms frames, 180 of them
    let mut sent = 0;
    while m.try_spend(Class::Mesh, 200_000, 0).is_ok() {
        sent += 1;
    }
    assert_eq!(sent, 180);
    assert_eq!(m.try_spend(Class::Mesh, 1, 0), Err(Refuse::Airtime));
    let s = m.status(RadioState::Ready, 0);
    assert_eq!((s.mesh.used_ms, s.mesh.left_ms, s.region_cap_pm, s.window_s), (36_000, 0, 100, 3600));
}

#[test]
fn what_was_used_ages_out_a_minute_slot_at_a_time_and_never_early() {
    let mut m = Meter::new(Policy::default());
    m.try_spend(Class::Mesh, sec(36), 0).unwrap();
    assert_eq!(
        m.try_spend(Class::Mesh, sec(1), HOUR - 1),
        Err(Refuse::Airtime),
        "just under an hour later it still counts"
    );
    assert!(
        m.try_spend(Class::Mesh, sec(1), HOUR + MIN).is_ok(),
        "a slot goes when its last millisecond is an hour old"
    );
    // spending spread over the hour frees up as the slots leave: 0.6 s in each of sixty minutes
    let mut m = Meter::new(Policy::default());
    for k in 0..60 {
        m.try_spend(Class::Mesh, 600_000, k * MIN).unwrap();
    }
    assert!(m.try_spend(Class::Mesh, 1, 59 * MIN + 1).is_err(), "the hour is full");
    assert!(m.try_spend(Class::Mesh, 1, 61 * MIN - 1).is_err(), "part of the first minute is still inside");
    assert!(m.try_spend(Class::Mesh, 600_000, 61 * MIN).is_ok(), "the first minute's 0.6 s came back");
    assert!(m.try_spend(Class::Mesh, 1, 61 * MIN).is_err(), "and only that much");
}

#[test]
fn a_charge_counts_for_a_whole_hour_wherever_in_its_minute_it_was_made() {
    for at in [0, 1, 30_000, 59_999, 60_000, 119_999] {
        let mut m = Meter::new(Policy::default());
        m.try_spend(Class::Mesh, sec(36), at).unwrap();
        assert_eq!(m.try_spend(Class::Mesh, 1, at + HOUR - 1), Err(Refuse::Airtime), "charged at {at} ms");
        assert_eq!(m.try_spend(Class::Mesh, 1, at + HOUR + MIN), Ok(()), "and a minute later at the most it is gone");
    }
}

#[test]
fn what_leaves_a_ledger_is_told_for_every_minute_of_its_window() {
    let mut l = Ledger::new();
    l.advance(7 * MIN);
    l.add(5);
    assert_eq!((1..=SLOTS as u64).map(|k| l.leaving_us(k)).collect::<std::vec::Vec<_>>().iter().sum::<u64>(), 5);
    assert_eq!(l.leaving_us(61), 5, "the running minute's leaves last");
    l.advance(67 * MIN);
    assert_eq!(l.used_us(), 5);
    l.sub_in(7, 5);
    assert_eq!(l.used_us(), 0, "a refund reaches as far back as the window");
}

#[test]
fn a_long_silence_forgets_everything() {
    let mut m = Meter::new(Policy::default());
    m.try_spend(Class::Mesh, sec(36), 5 * MIN).unwrap();
    assert!(m.try_spend(Class::Mesh, sec(36), 5 * MIN + 10 * HOUR).is_ok());
}

#[test]
fn bulk_is_off_by_default_and_refused_as_policy_not_airtime() {
    let mut m = Meter::new(Policy::default());
    assert_eq!(m.try_spend(Class::Bulk, 1, 0), Err(Refuse::Policy));
    let s = m.status(RadioState::Ready, 0);
    assert_eq!(s.bulk, ClassAirtime::default());
    m.set_policy(Policy::new(100, 10, 50));
    assert!(m.try_spend(Class::Bulk, 100_000, 0).is_ok());
    assert_eq!(m.status(RadioState::Ready, 0).bulk.used_ms, 100);
}

#[test]
fn a_bulk_sender_that_never_stops_cannot_starve_ordinary_mesh_traffic() {
    // bulk asks for far more than the cap leaves; mesh sends its own share; both go for the whole of 5 hours
    let mut m = Meter::new(Policy::new(100, 10, 1000));
    let (mut mesh_us, mut bulk_us) = (0u64, 0u64);
    let mut mesh_refused_early = 0;
    for tick in 0..(5 * HOUR / 1000) {
        let now = tick * 1000;
        // a bulk frame of 300 ms every second, whenever it fits
        if m.try_spend(Class::Bulk, 300_000, now).is_ok() {
            bulk_us += 300_000;
        }
        // a mesh frame of 200 ms every 21 s: 1 % of the hour is 36 s = 180 frames, which the ledger spreads over 61 minutes
        if tick % 21 == 0 {
            match m.try_spend(Class::Mesh, 200_000, now) {
                Ok(()) => mesh_us += 200_000,
                Err(_) => mesh_refused_early += 1,
            }
        }
    }
    assert_eq!(mesh_refused_early, 0, "the mesh frames always went out");
    assert_eq!(mesh_us, (5 * 3600u64).div_ceil(21) * 200_000);
    // the whole of what went out in any hour stays under the 10 % cap
    assert!(mesh_us + bulk_us <= 5 * HOUR * 1000 / 10 + 36_000_000, "5 hours of cap plus the first window's edge");
    assert!(bulk_us > 0, "bulk used what the cap left");
}

#[test]
fn the_total_in_every_window_stays_under_the_region_cap_whatever_the_mix() {
    // a deterministic mix of both classes and frame sizes, hammering for 6 hours
    let mut m = Meter::new(Policy::new(100, 40, 60));
    let mut log: std::vec::Vec<(u64, u32)> = std::vec::Vec::new();
    let mut seed = 12345u32;
    for tick in 0..(6 * HOUR / 250) {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let now = tick * 250;
        let class = if seed >> 31 == 0 { Class::Mesh } else { Class::Bulk };
        let cost = 50_000 + (seed >> 8) % 400_000;
        if m.try_spend(class, cost, now).is_ok() {
            log.push((now, cost));
        }
    }
    // any sliding hour: the sum of what was spent in (t - 1 h, t] at every logged t
    for (i, &(t, _)) in log.iter().enumerate() {
        let used: u64 = log[..=i].iter().filter(|(u, _)| u + HOUR > t).map(|(_, c)| u64::from(*c)).sum();
        assert!(used <= HOUR * 1000 / 10, "at {t} ms the last hour holds {used} us");
    }
    assert!(log.len() > 100);
}

#[test]
fn a_refused_frame_costs_nothing_and_a_refund_gives_back_what_was_taken() {
    let mut m = Meter::new(Policy::default());
    m.try_spend(Class::Mesh, sec(35), 0).unwrap();
    assert_eq!(m.try_spend(Class::Mesh, sec(2), 0), Err(Refuse::Airtime));
    assert_eq!(m.status(RadioState::Ready, 0).mesh.used_ms, 35_000, "the refused frame was not charged");
    m.refund(Class::Mesh, sec(35), 0);
    assert_eq!(m.status(RadioState::Ready, 0).mesh.used_ms, 0);
    m.refund(Class::Mesh, sec(99), 0);
    assert_eq!(m.status(RadioState::Ready, 0).mesh.used_ms, 0, "a refund never goes below zero");
    assert!(m.try_spend(Class::Mesh, sec(36), 0).is_ok());
}

#[test]
fn a_lower_cap_than_the_duty_leaves_the_cap_in_force() {
    // a region that allows only 0.5 %: the 1 % default is clamped down, and the meter says so
    let mut m = Meter::new(Policy::new(5, 10, 0));
    assert_eq!(m.policy().duty_pm(), 5);
    assert!(m.try_spend(Class::Mesh, 18_000_000, 0).is_ok());
    assert_eq!(m.try_spend(Class::Mesh, 1, 0), Err(Refuse::Airtime));
    assert_eq!(m.status(RadioState::Ready, 0).region_cap_pm, 5);
}

#[test]
fn the_status_left_is_what_the_class_may_still_send_not_more_than_the_cap_leaves() {
    let mut m = Meter::new(Policy::new(100, 10, 90));
    m.try_spend(Class::Bulk, 300_000_000, 0).unwrap(); // 300 s of the 324 s bulk may use
    let s = m.status(RadioState::Ready, 0);
    assert_eq!((s.bulk.used_ms, s.bulk.left_ms), (300_000, 24_000));
    assert_eq!(s.mesh.left_ms, 36_000);
}

#[test]
fn a_reset_device_earns_airtime_back_by_the_minute_and_reboots_gain_nothing() {
    let p = Policy::new(REGION_CAP_PM, DEFAULT_DUTY_PM, 0);
    let mut m = Meter::after_reset(p);
    assert_eq!(m.try_spend(Class::Mesh, 1, 0), Err(Refuse::Airtime), "nothing right after the reset");
    assert_eq!(m.try_spend(Class::Mesh, 1, 59_999), Err(Refuse::Airtime));
    assert_eq!(m.try_spend(Class::Mesh, 600_000, 60_000), Ok(()), "one minute of uptime: 0.6 s");
    assert_eq!(m.try_spend(Class::Mesh, 1, 60_000), Err(Refuse::Airtime));
    // after an hour the whole share is there, and no more
    let mut m = Meter::after_reset(p);
    assert_eq!(m.try_spend(Class::Mesh, 36_000_000, 3_600_000), Ok(()));
    assert_eq!(m.try_spend(Class::Mesh, 1, 3_600_000), Err(Refuse::Airtime));
    // a reset every two minutes for an hour, each boot spending all it earned: the share of an hour, not more
    let mut sent = 0u64;
    for _ in 0..30 {
        let mut boot = Meter::after_reset(p);
        while boot.try_spend(Class::Mesh, 100_000, 120_000).is_ok() {
            sent += 100_000;
        }
    }
    assert_eq!(sent, 36_000_000);
}

#[test]
fn the_low_data_rate_rule_is_the_symbol_time_over_16_ms() {
    // 2^SF / BW: 16.4 ms and 32.8 ms are in, 8.2 ms and 4.1 ms are out (the chip's modulation word uses the same rule)
    assert!(low_data_rate(10, 62_500) && low_data_rate(12, 125_000) && low_data_rate(11, 125_000));
    assert!(low_data_rate(12, 250_000), "4096 / 250 kHz is 16.4 ms");
    assert!(!low_data_rate(11, 250_000) && !low_data_rate(9, 62_500) && !low_data_rate(7, 62_500));
    // SF10 at 62.5 kHz is long: with the optimisation it costs more than the plain formula says
    let with = frame_airtime_us(50, &LoraParams { sf: 10, bw_hz: 62_500, cr: 1, preamble: 16 });
    let without = frame_airtime_us(50, &LoraParams { sf: 10, bw_hz: 125_000, cr: 1, preamble: 16 }) * 2;
    assert!(with > without, "{with} against {without}");
}
