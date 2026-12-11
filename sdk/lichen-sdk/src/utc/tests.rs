use super::civil::*;
use super::zone::*;
use super::*;
use crate::abi::msg;
use crate::abi::svc::id;
use crate::abi::svc::system::{Reply as SReply, Request as SRequest, TimeInfo, TimeSource};
use crate::client::testutil::{error, reply};
use crate::mock::MockOs;
use core::cell::Cell;
use std::rc::Rc;

fn wt(state: ClockState, uncertainty_us: u64) -> WallTime {
    let os = MockOs::new();
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, _) = msg::decode::<SRequest>(bytes).unwrap();
        let utc_us = if state == ClockState::Unknown { 0 } else { 1_796_947_200_000_000 };
        reply(&h, &SReply::Time(TimeInfo { state, source: TimeSource::NetworkAuth, utc_us, uncertainty_us }), None)
    });
    #[allow(clippy::let_and_return)]
    let t = System::connect(&os).unwrap().time().unwrap();
    t
}

#[test]
fn the_epoch_and_known_instants_convert_both_ways() {
    let d = DateTime::from_unix_secs(0, 0);
    assert_eq!((d.year, d.month, d.day, d.weekday().short()), (1970, 1, 1, "THU"));
    let d = DateTime::from_unix_secs(1_796_947_200, 0);
    assert_eq!((d.year, d.month, d.day, d.hour, d.weekday().short()), (2026, 12, 11, 0, "FRI"));
    let leap = DateTime::from_unix_secs(951_825_600, 0);
    assert_eq!((leap.year, leap.month, leap.day, leap.hour), (2000, 2, 29, 12));
    assert_eq!(leap.to_unix_secs(), Some(951_825_600));
}

#[test]
fn every_day_for_two_centuries_round_trips() {
    // 1970 .. 2170 in day steps, plus the days before the epoch
    for z in (-800..73_000i64).step_by(1) {
        let (y, m, d) = civil_from_days(z);
        assert_eq!(days_from_civil(y, m, d), z, "{y}-{m}-{d}");
        assert!(d >= 1 && d <= days_in_month(y, m));
    }
}

#[test]
fn leap_years_follow_the_gregorian_rule() {
    assert!(is_leap(2000) && is_leap(2024) && !is_leap(1900) && !is_leap(2100) && !is_leap(2026));
    assert_eq!(days_in_month(2024, 2), 29);
    assert_eq!(days_in_month(2100, 2), 28);
}

#[test]
fn impossible_dates_are_refused() {
    let mut d = DateTime::from_unix_secs(1_796_947_200, 0);
    d.month = 2;
    d.day = 30;
    assert_eq!(d.to_unix_secs(), None);
    d.day = 1;
    d.hour = 24;
    assert_eq!(d.to_unix_secs(), None);
}

#[test]
fn iso_text_has_a_z_or_an_offset() {
    let d = DateTime::from_unix_secs(1_796_947_200 + 3600 * 14 + 61, 0);
    let mut b = [0u8; 25];
    assert_eq!(d.iso8601(0, &mut b), "2026-12-11T14:01:01Z");
    assert_eq!(d.iso8601(3600, &mut b), "2026-12-11T14:01:01+01:00");
    assert_eq!(d.iso8601(-(5 * 3600 + 1800), &mut b), "2026-12-11T14:01:01-05:30");
}

const AMS: &str = "CET-1CEST,M3.5.0,M10.5.0/3";

#[test]
fn a_posix_zone_string_parses() {
    let z = Zone::parse(AMS).unwrap();
    assert_eq!((z.name.as_str(), z.offset), ("CET", 3600));
    let d = z.dst.unwrap();
    assert_eq!((d.name.as_str(), d.offset), ("CEST", 7200));
    assert_eq!(d.start, Rule { month: 3, week: 5, day: 0, time: 7200 });
    assert_eq!(d.end, Rule { month: 10, week: 5, day: 0, time: 10_800 });
    let z = Zone::parse("IST-5:30").unwrap();
    assert_eq!((z.offset, z.dst), (19_800, None));
    assert_eq!(Zone::parse("EST5EDT,M3.2.0,M11.1.0").unwrap().offset, -18_000);
    assert_eq!(Zone::parse("UTC0").unwrap().offset, 0);
}

#[test]
fn malformed_zone_strings_are_errors_not_guesses() {
    for bad in [
        "",
        "CET",
        "CET-1CEST",
        "CET-1CEST,M3.5.0",
        "CET-1CEST,M13.1.0,M10.5.0",
        "CET-1CEST,M3.0.0,M10.5.0",
        "CET-99",
        "C-1",
        "CET-1CEST,M3.5.0,M10.5.0,X",
        "<CET>-1",
    ] {
        assert_eq!(Zone::parse(bad), Err(ZoneError::Syntax), "{bad:?}");
    }
}

#[test]
fn amsterdam_switches_at_01_utc_on_the_last_sunday_of_march_and_october() {
    let z = Zone::parse(AMS).unwrap();
    let at = |s: i64| {
        let (o, n, dst) = z.offset_at(s);
        (o, n.as_str().len(), dst)
    };
    // 2026-03-29 01:00:00 UTC
    assert_eq!(at(1_774_746_000 - 1), (3600, 3, false));
    assert_eq!(at(1_774_746_000), (7200, 4, true));
    // 2026-10-25 01:00:00 UTC
    assert_eq!(at(1_792_890_000 - 1), (7200, 4, true));
    assert_eq!(at(1_792_890_000), (3600, 3, false));
    // the day itself: December is winter
    assert!(!z.offset_at(1_796_947_200).2);
}

#[test]
fn new_york_and_a_southern_zone() {
    let ny = Zone::parse("EST5EDT,M3.2.0,M11.1.0").unwrap();
    // 2026-03-08 07:00 UTC is 02:00 EST, the switch
    assert!(!ny.offset_at(1_772_953_200 - 1).2);
    assert!(ny.offset_at(1_772_953_200).2);
    // 2026-11-01 06:00 UTC is 02:00 EDT, the switch back
    assert!(ny.offset_at(1_793_512_800 - 1).2);
    assert!(!ny.offset_at(1_793_512_800).2);
    // Sydney: DST from October to April, so December is daylight time and July is not
    let syd = Zone::parse("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
    assert!(syd.offset_at(1_796_947_200).2);
    assert!(!syd.offset_at(1_784_000_000).2);
    assert_eq!(syd.offset_at(1_796_947_200).0, 39_600);
}

#[test]
fn local_time_text() {
    let z = Zone::parse(AMS).unwrap();
    let l = z.local(1_796_947_200_000_000 + 13 * 3_600_000_000 + 5_000_000);
    let mut b = [0u8; 27];
    assert_eq!(l.display(&mut b), "2026-12-11 14:00:05 CET");
    let l = Zone::UTC.local(0);
    assert_eq!(l.display(&mut b), "1970-01-01 00:00:00 UTC");
}

#[test]
fn suitability_follows_the_documented_policy() {
    let un = wt(ClockState::Unknown, u64::MAX);
    let est_h = wt(ClockState::Estimated, 1_800_000_000);
    let est_day = wt(ClockState::Estimated, 90_000_000_000);
    let trusted = wt(ClockState::Trusted, 1_000_000);
    for n in [Need::Display, Need::Tls, Need::Totp] {
        assert!(!un.suitable(n), "unknown is never suitable: {n:?}");
    }
    assert!(est_h.suitable(Need::Display) && est_h.suitable(Need::Tls) && !est_h.suitable(Need::Totp));
    assert!(est_day.suitable(Need::Display) && !est_day.suitable(Need::Tls));
    assert!(trusted.suitable(Need::Totp));
    assert!(!wt(ClockState::Trusted, 11_000_000).suitable(Need::Totp));
    assert_eq!((TLS_MAX_US, TOTP_MAX_US), (3_600_000_000, 10_000_000), "kcore::clock's limits");
}

#[test]
fn an_advanced_reading_moves_on_and_loses_trust_as_it_ages() {
    let t = wt(ClockState::Trusted, 1_000_000);
    let a = t.advanced(1_000_000);
    assert_eq!(a.utc_us().unwrap(), t.utc_us().unwrap() + 1_000_000);
    assert!(a.uncertainty_us > t.uncertainty_us);
    // an hour on: 1.76 ms of slew bound per second adds up past 2 s and trust is gone
    let old = t.advanced(3_600_000_000);
    assert_eq!(old.state, ClockState::Estimated);
    assert!(wt(ClockState::Unknown, u64::MAX).advanced(5).utc_us().is_none());
}

#[test]
fn the_cache_asks_the_kernel_rarely_and_asks_an_unknown_clock_again_soon() {
    let os = MockOs::new();
    let gets = Rc::new(Cell::new(0u32));
    let state = Rc::new(Cell::new(ClockState::Unknown));
    let (g2, s2) = (gets.clone(), state.clone());
    os.serve(id::SYSTEM, move |_, bytes| {
        let (h, req) = msg::decode::<SRequest>(bytes).unwrap();
        match req.unwrap() {
            SRequest::TimeGet => {
                g2.set(g2.get() + 1);
                let known = s2.get() != ClockState::Unknown;
                let utc_us = if known { 1_796_947_200_000_000 } else { 0 };
                let uncertainty_us = if known { 1_000 } else { u64::MAX };
                reply(
                    &h,
                    &SReply::Time(TimeInfo { state: s2.get(), source: TimeSource::Network, utc_us, uncertainty_us }),
                    None,
                )
            }
            _ => error(&h, crate::abi::err::ENOSYS),
        }
    });
    let mut sys = System::connect(&os).unwrap();
    let mut c = Cached::new(&os);
    assert!(!c.now(&mut sys).unwrap().suitable(Need::Display));
    assert!(!c.suitable(&mut sys, Need::Display));
    assert_eq!(gets.get(), 1, "an unknown clock is not asked again within a second");
    os.advance(UNKNOWN_RETRY_US + 1);
    state.set(ClockState::Estimated);
    assert!(c.suitable(&mut sys, Need::Tls));
    assert_eq!(gets.get(), 2);
    os.advance(10_000_000);
    let w = c.now(&mut sys).unwrap();
    assert_eq!(gets.get(), 2, "a known clock is cached");
    assert_eq!(w.utc_us().unwrap(), 1_796_947_200_000_000 + 10_000_000);
    os.advance(REFRESH_US);
    c.now(&mut sys).unwrap();
    assert_eq!(gets.get(), 3);
    c.invalidate();
    c.now(&mut sys).unwrap();
    assert_eq!(gets.get(), 4);
}

#[test]
fn a_kernel_without_the_clock_is_not_suitable() {
    let os = MockOs::new();
    os.serve(id::SYSTEM, |_, bytes| {
        let (h, _) = msg::decode::<SRequest>(bytes).unwrap();
        error(&h, crate::abi::err::ENOSYS)
    });
    let mut sys = System::connect(&os).unwrap();
    let mut c = Cached::new(&os);
    assert!(!c.suitable(&mut sys, Need::Display));
}

mod alarms {
    use super::*;
    use crate::utc::alarm::*;

    const US: u64 = 1_000_000;

    fn ams() -> Zone {
        Zone::parse(AMS).unwrap()
    }

    #[test]
    fn the_next_fire_is_today_if_ahead_else_tomorrow() {
        let z = ams();
        // 2026-12-11 06:00 UTC = 07:00 CET (Friday)
        let t = (1_796_947_200 + 6 * 3600) as u64 * US;
        let a = Alarm { hour: 7, minute: 30, days: 0 };
        assert_eq!(a.next_after(&z, t), Some(t + 30 * 60 * US));
        let b = Alarm { hour: 6, minute: 30, days: 0 };
        assert_eq!(b.next_after(&z, t), Some(t + (23 * 3600 + 30 * 60) * US));
    }

    #[test]
    fn strictly_after_and_weekday_masks() {
        let z = ams();
        let t = (1_796_947_200 + 6 * 3600) as u64 * US; // Friday 07:00 CET
        let now = Alarm { hour: 7, minute: 0, days: 0 };
        assert_eq!(now.next_after(&z, t), Some(t + 86_400 * US), "not at this very instant");
        // Monday only: 3 days on
        let mon = Alarm { hour: 7, minute: 0, days: 1 << 1 };
        assert_eq!(mon.next_after(&z, t), Some(t + 3 * 86_400 * US));
        // weekends only from a Friday: Saturday
        let wk = Alarm { hour: 7, minute: 0, days: 1 | 1 << 6 };
        assert_eq!(wk.next_after(&z, t), Some(t + 86_400 * US));
    }

    #[test]
    fn invalid_alarms_never_fire() {
        let z = ams();
        for a in [
            Alarm { hour: 24, minute: 0, days: 0 },
            Alarm { hour: 0, minute: 60, days: 0 },
            Alarm { hour: 1, minute: 0, days: 0x80 },
        ] {
            assert_eq!(a.next_after(&z, 0), None);
        }
    }

    #[test]
    fn a_skipped_hour_fires_shifted_forward_and_a_repeated_one_the_first_time() {
        let z = ams();
        // 2026-03-29: 02:00 CET jumps to 03:00 CEST at 01:00 UTC. 02:30 does not exist: fire at 03:30 CEST = 01:30 UTC.
        let before = 1_774_746_000u64 * US - 3 * 3600 * US; // 2026-03-28 22:00 UTC
        let a = Alarm { hour: 2, minute: 30, days: 0 };
        assert_eq!(a.next_after(&z, before), Some((1_774_746_000 + 1800) as u64 * US));
        // 2026-10-25: 03:00 CEST falls back to 02:00 CET at 01:00 UTC; 02:30 happens twice, 00:30 UTC first
        let before = 1_792_890_000u64 * US - 6 * 3600 * US;
        assert_eq!(a.next_after(&z, before), Some((1_792_890_000 - 1800) as u64 * US));
        // and just after that first one, the next 02:30 is the following day's
        let after_first = (1_792_890_000 - 1800) as u64 * US;
        assert!(a.next_after(&z, after_first).unwrap() > 1_792_890_000 as u64 * US + 3600 * US);
    }

    #[test]
    fn utc_zone_is_plain_arithmetic() {
        let a = Alarm { hour: 12, minute: 0, days: 0 };
        assert_eq!(a.next_after(&Zone::UTC, 0), Some(12 * 3600 * US));
        assert_eq!(local_date(&ams(), 1_796_947_200 + 23 * 3600 + 30 * 60), (2026, 12, 12));
    }
}
