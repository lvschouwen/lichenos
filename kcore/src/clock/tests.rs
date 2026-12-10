use super::*;

const T0: u64 = MIN_UTC_US + 1_000_000_000_000;
const S: u64 = 1_000_000;

fn known(src: TimeSource, unc: u64) -> Clock {
    let mut c = Clock::new();
    c.set(100, T0, src, unc).unwrap();
    c
}

#[test]
fn a_cold_boot_is_unknown_never_uptime() {
    let c = Clock::new();
    let t = c.read(5 * S);
    assert_eq!((t.state, t.source, t.utc_us, t.uncertainty_us), (ClockState::Unknown, TimeSource::None, 0, u64::MAX));
    for n in [Need::Display, Need::Tls, Need::Totp] {
        assert!(!c.suitable(5 * S, n));
    }
}

#[test]
fn wall_time_is_mono_plus_offset() {
    let c = known(TimeSource::Manual, 1000);
    assert_eq!(c.read(100).utc_us, T0);
    assert_eq!(c.read(100 + 7 * S).utc_us, T0 + 7 * S);
}

#[test]
fn a_manual_set_steps_both_ways_and_is_estimated() {
    let mut c = known(TimeSource::Manual, 1000);
    assert_eq!(c.read(100).state, ClockState::Estimated);
    assert_eq!(
        c.set(S, T0 + 3600 * S, TimeSource::Manual, 1000),
        Ok(Correction::Stepped(3600 * S as i64 - (S - 100) as i64))
    );
    assert_eq!(c.read(S).utc_us, T0 + 3600 * S);
    let back = c.set(2 * S, T0, TimeSource::Manual, 1000).unwrap();
    assert!(matches!(back, Correction::Stepped(d) if d < 0));
    assert_eq!(c.read(2 * S).utc_us, T0);
}

#[test]
fn a_small_network_error_slews_and_utc_never_runs_backwards() {
    let mut c = known(TimeSource::Network, 10_000);
    // the clock is 200 ms ahead of the source: slew it back
    let now = 100 + 10 * S;
    let ahead = c.read(now).utc_us;
    assert_eq!(c.set(now, ahead - 200_000, TimeSource::Network, 10_000), Ok(Correction::Slewing(-200_000)));
    let mut last = c.read(now).utc_us;
    assert_eq!(last, ahead, "no jump at the correction");
    let mut t = now;
    for _ in 0..500 {
        t += S;
        let u = c.read(t).utc_us;
        assert!(u >= last, "UTC went backwards while slewing");
        last = u;
    }
    // 200 ms at 1/2048 = 410 s; after 500 s the whole correction is absorbed
    assert_eq!(c.read(t).utc_us, ahead - 200_000 + (t - now));
}

#[test]
fn slewing_runs_at_the_rate_and_uncertainty_shrinks_with_it() {
    let mut c = known(TimeSource::Network, 0);
    let now = 100;
    c.set(now, T0 + 100_000, TimeSource::Network, 0).unwrap();
    let u0 = c.read(now).uncertainty_us;
    assert!(u0 >= 100_000);
    let t1 = now + 100 * S; // 100 s at 1/2048 = 50 ms absorbed
    assert_eq!(c.read(t1).utc_us, T0 + 100 * S + 48_828);
    assert!(c.read(t1).uncertainty_us < u0 - 48_000 + 6_200, "1/16384 of 100 s of drift is 6 ms");
}

#[test]
fn a_new_correction_while_slewing_starts_from_what_utc_reads() {
    let mut c = known(TimeSource::Network, 0);
    c.set(100, T0 + 100_000, TimeSource::Network, 0).unwrap();
    let t = 100 + 100 * S;
    let reading = c.read(t).utc_us;
    // the source now agrees with the clock exactly: nothing left to slew beyond the new delta (0)
    assert_eq!(c.set(t, reading, TimeSource::Network, 0), Ok(Correction::Slewing(0)));
    assert_eq!(c.read(t + 50 * S).utc_us, reading + 50 * S);
}

#[test]
fn a_large_network_error_steps() {
    let mut c = known(TimeSource::Network, 0);
    let r = c.set(100, T0 + SLEW_MAX_US + 1000, TimeSource::Network, 0);
    assert!(matches!(r, Ok(Correction::Stepped(d)) if d > SLEW_MAX_US as i64));
}

#[test]
fn only_an_authenticated_fresh_source_is_trusted_and_it_ages_out() {
    let c = known(TimeSource::NetworkAuth, 50_000);
    assert_eq!(c.read(100).state, ClockState::Trusted);
    assert!(c.suitable(100, Need::Totp) && c.suitable(100, Need::Tls));
    // 1/16384 of 100 s is 6 ms: still trusted; after a day the drift alone is 4.3 s
    assert_eq!(c.read(100 + 100 * S).state, ClockState::Trusted);
    let day = 100 + 86_400 * S;
    assert_eq!(c.read(day).state, ClockState::Estimated);
    assert!(!c.suitable(day, Need::Totp));
    assert!(c.suitable(day, Need::Tls), "an estimate within an hour is fine for certificates");
    // an unauthenticated or manual source is never Trusted
    for src in [TimeSource::Network, TimeSource::Manual] {
        let c = known(src, 1000);
        assert_eq!(c.read(100).state, ClockState::Estimated);
        assert!(!c.suitable(100, Need::Totp));
    }
}

#[test]
fn an_unauthenticated_source_cannot_override_a_trusted_reading() {
    let mut c = known(TimeSource::NetworkAuth, 50_000);
    assert_eq!(c.set(S, T0 + 3600 * S, TimeSource::Network, 0), Err(ClockError::Outranked));
    assert_eq!(c.read(S).utc_us, T0 + S - 100, "unchanged");
    // the owner may, and the result is merely Estimated
    assert!(c.set(S, T0 + 3600 * S, TimeSource::Manual, 1000).is_ok());
    assert_eq!(c.read(S).state, ClockState::Estimated);
    // once the trusted reading has aged out, the network source may correct it again
    let mut c = known(TimeSource::NetworkAuth, 50_000);
    assert!(c.set(100 + 86_400 * S, T0, TimeSource::Network, 0).is_ok());
}

#[test]
fn invalid_sources_and_times_are_refused_and_change_nothing() {
    let mut c = known(TimeSource::Manual, 1000);
    let before = c.read(S);
    for src in [TimeSource::None, TimeSource::Rtc] {
        assert_eq!(c.set(S, T0, src, 0), Err(ClockError::BadSource));
    }
    for t in [0, MIN_UTC_US - 1, MAX_UTC_US + 1, u64::MAX] {
        assert_eq!(c.set(S, t, TimeSource::Manual, 0), Err(ClockError::BadTime));
        assert_eq!(Clock::new().set(S, t, TimeSource::Network, 0), Err(ClockError::BadTime));
    }
    assert_eq!(c.read(S), before);
    assert_eq!(Clock::new().read(S).state, ClockState::Unknown, "a refused first set leaves it unknown");
}

#[test]
fn retained_evidence_gives_an_estimate_only_while_unknown() {
    let mut c = Clock::new();
    c.restore(50, T0, 5 * S).unwrap();
    let t = c.read(50);
    assert_eq!((t.state, t.source, t.utc_us), (ClockState::Estimated, TimeSource::Rtc, T0));
    assert_eq!(c.restore(60, T0 + 1000 * S, 0), Ok(()), "accepted but ignored: the clock already knows");
    assert_eq!(c.read(60).utc_us, T0 + 10);
    assert_eq!(Clock::new().restore(0, 7, 0), Err(ClockError::BadTime));
}

#[test]
fn a_reboot_is_a_new_clock_and_monotonic_input_never_moves_utc_backwards() {
    let c = known(TimeSource::NetworkAuth, 1000);
    // a reboot: the monotonic epoch restarts and so does the clock
    assert_eq!(Clock::new().read(0).state, ClockState::Unknown);
    // an earlier `now` than the anchor (cores that read the clock a tick apart) saturates, it does not wrap
    assert_eq!(c.read(0).utc_us, T0);
    // reading never changes state: the monotonic clock is the caller's, untouched by a step
    let mut c = known(TimeSource::Manual, 0);
    let mono = 5 * S;
    c.set(mono, T0 - 1000 * S, TimeSource::Manual, 0).unwrap();
    assert_eq!(c.read(mono + 1).utc_us, T0 - 1000 * S + 1);
}

#[test]
fn a_monotonic_input_that_went_backwards_reads_unknown() {
    let mut c = Clock::new();
    c.set(100 * S, T0, TimeSource::Manual, 0).unwrap();
    assert_eq!(c.read(100 * S - 4_000).state, ClockState::Estimated, "within the tolerance: same tick on another hart");
    let t = c.read(100 * S - 6_000);
    assert_eq!((t.state, t.utc_us), (ClockState::Unknown, 0), "a wrapped counter never yields a past UTC");
    assert!(!c.suitable(10 * S, Need::Display));
}
