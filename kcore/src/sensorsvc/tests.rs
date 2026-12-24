use super::*;
use lichen_abi::manifest::cap;
extern crate std;

const S: u64 = 1_000_000;

fn ready() -> SensorSvc {
    let mut s = SensorSvc::new();
    s.set_state(false, State::Ready, 0);
    s.set_state(true, State::Ready, 0);
    s
}

fn env(t: i32, gas: Option<u32>) -> RawEnv {
    RawEnv { temp_mc: Some(t), pressure_pa: Some(101_000), humidity_pm: Some(400), gas_ohm: gas }
}

fn read(s: &mut SensorSvc) -> Result<EnvReading, isize> {
    match s.handle(1, 0, &Request::ReadEnv)? {
        Reply::Env(e) => Ok(e),
        r => panic!("{r:?}"),
    }
}

#[test]
fn every_state_but_ready_is_an_errno_and_no_sample_yet_is_again() {
    let mut s = SensorSvc::new();
    assert_eq!(read(&mut s), Err(err::ENODEV));
    s.set_state(false, State::Disabled, 0);
    assert_eq!(read(&mut s), Err(err::EACCES));
    s.set_state(false, State::Starting, 0);
    assert_eq!(read(&mut s), Err(err::EAGAIN));
    s.set_state(false, State::Fault, 5);
    assert_eq!(read(&mut s), Err(err::EIO));
    s.set_state(false, State::Ready, 0);
    assert_eq!(read(&mut s), Err(err::EAGAIN), "ready but nothing sampled");
    let Ok(Reply::Info { env, .. }) = s.handle(1, 0, &Request::Info) else { panic!() };
    assert_eq!(env.state, State::Ready);
}

#[test]
fn a_fault_reports_its_error_and_drops_what_was_read_before() {
    let mut s = ready();
    assert!(s.push_env(S, env(21_000, None)));
    assert!(read(&mut s).is_ok());
    s.set_state(false, State::Fault, 110);
    let Ok(Reply::Info { env, .. }) = s.handle(1, 0, &Request::Info) else { panic!() };
    assert_eq!((env.state, env.error), (State::Fault, 110));
    s.set_state(false, State::Ready, 0);
    assert_eq!(read(&mut s), Err(err::EAGAIN), "the pre-fault value is gone, not served");
}

#[test]
fn samples_closer_than_the_interval_are_refused_and_a_fast_reader_sees_the_same_seq() {
    let mut s = ready();
    assert!(s.push_env(S, env(20_000, None)));
    assert!(!s.push_env(S + 500_000, env(99_000, None)), "0.5 s after the last");
    assert!(s.push_env(2 * S, env(21_000, None)));
    let a = read(&mut s).unwrap();
    let b = read(&mut s).unwrap();
    assert_eq!((a.seq, a.temp_mc), (2, 21_000));
    assert_eq!(a, b);
    let mut m = ready();
    assert!(m.push_motion(100_000, [1, 2, 3], [4, 5, 6]));
    assert!(!m.push_motion(110_000, [9, 9, 9], [9, 9, 9]), "10 ms after: under 20 ms");
    assert!(m.push_motion(125_000, [7, 8, 9], [0; 3]));
}

#[test]
fn an_unready_sensor_takes_no_samples() {
    let mut s = SensorSvc::new();
    assert!(!s.push_env(S, env(1, None)));
    assert!(!s.push_motion(S, [0; 3], [0; 3]));
}

#[test]
fn missing_fields_are_not_valid_and_are_zero() {
    let mut s = ready();
    s.push_env(S, RawEnv { temp_mc: Some(19_500), pressure_pa: None, humidity_pm: Some(5000), gas_ohm: None });
    let r = read(&mut s).unwrap();
    assert_eq!(r.valid, valid::TEMP, "humidity above 100 % is not valid");
    assert_eq!((r.pressure_pa, r.humidity_pm, r.gas_ohm, r.gas_trend), (0, 0, 0, GasTrend::Unknown));
}

#[test]
fn the_offset_corrects_what_is_served_including_the_history_and_needs_its_capability() {
    let mut s = ready();
    s.push_env(S, env(25_000, None));
    assert_eq!(s.handle(1, 0, &Request::Calibrate { offset_mc: -2000 }), Err(err::EPERM));
    assert_eq!(s.offset_mc(), 0);
    assert_eq!(s.handle(1, cap::SETTINGS_WRITE, &Request::Calibrate { offset_mc: -2000 }), Ok(Reply::Calibrated));
    assert_eq!(read(&mut s).unwrap().temp_mc, 23_000);
    let Ok(Reply::History { n, samples }) = s.handle(1, 0, &Request::History { after: 0 }) else { panic!() };
    assert_eq!((n, samples[0].unwrap().temp_mc), (1, 23_000));
    // an invalid temperature is not shifted into a value
    s.push_env(2 * S, RawEnv { temp_mc: None, ..env(0, None) });
    assert_eq!(read(&mut s).unwrap().temp_mc, 0);
    s.restore_offset(1_000_000);
    assert_eq!(s.offset_mc(), OFFSET_MAX_MC);
}

fn history(s: &mut SensorSvc, after: u32) -> std::vec::Vec<EnvReading> {
    let Ok(Reply::History { n, samples }) = s.handle(1, 0, &Request::History { after }) else { panic!() };
    assert_eq!(n as usize, samples.iter().flatten().count());
    samples.into_iter().flatten().collect()
}

#[test]
fn history_is_a_sample_every_five_minutes_for_three_hours_oldest_first_and_bounded() {
    let mut s = ready();
    // four hours of the watch's polls, 60 to a history sample, each a few ms off its time
    let at = |i: u64| i * 5 * S + (i * 7919) % 9000;
    for i in 0..4 * 720 {
        assert!(s.push_env(at(i), env(i as i32, None)));
        assert_eq!(read(&mut s).unwrap().temp_mc, i as i32, "the latest sample is every poll's");
    }
    let mut all = std::vec::Vec::new();
    loop {
        let page = history(&mut s, all.last().map_or(0, |e: &EnvReading| e.seq));
        assert!(page.len() <= HISTORY_MAX);
        if page.is_empty() {
            break;
        }
        all.extend(page);
    }
    assert_eq!(all.len(), 36);
    // sequence numbers are those of the polls, so they have gaps
    assert!(all.windows(2).all(|w| w[1].seq - w[0].seq == 60 && w[1].mono_us - w[0].mono_us > 299 * S));
    assert_eq!(all[35].seq, 2821, "the newest is less than five minutes old");
    assert_eq!(history(&mut s, all[33].seq).len(), 2);
    assert_eq!(history(&mut s, all[33].seq + 1).len(), 2, "after a seq that is not in it");
}

fn trend_after(gas: &[u32]) -> GasTrend {
    let mut s = ready();
    for (i, g) in gas.iter().enumerate() {
        s.push_env(i as u64 * 300 * S, env(20_000, Some(*g)));
    }
    read(&mut s).unwrap().gas_trend
}

#[test]
fn the_gas_trend_needs_a_window_and_compares_old_half_to_new_half() {
    assert_eq!(trend_after(&[100_000; 7]), GasTrend::Unknown, "fewer than the window");
    assert_eq!(trend_after(&[100_000; 8]), GasTrend::Steady);
    assert_eq!(trend_after(&[100_000, 100_000, 100_000, 100_000, 90_000, 90_000, 90_000, 90_000]), GasTrend::Falling);
    assert_eq!(trend_after(&[90_000, 90_000, 90_000, 90_000, 100_000, 100_000, 100_000, 100_000]), GasTrend::Rising);
    // 3 % is noise
    assert_eq!(
        trend_after(&[100_000, 100_000, 100_000, 100_000, 103_000, 103_000, 103_000, 103_000]),
        GasTrend::Steady
    );
    // a sample without gas (heater off) does not break the window
    let mut s = ready();
    for i in 0..9u64 {
        let gas = (i != 4).then_some(100_000);
        s.push_env(i * 300 * S, env(20_000, gas));
    }
    s.push_env(2700 * S, env(20_000, Some(100_000)));
    assert_eq!(read(&mut s).unwrap().gas_trend, GasTrend::Steady);
}

#[test]
fn motion_events_are_queued_only_while_armed_and_the_arming_ends_with_the_connection() {
    let mut s = ready();
    assert!(!s.push_event(S, EventKind::Tap, 1), "nobody armed it");
    assert_eq!(s.handle(7, 0, &Request::MotionArm { on: true }), Ok(Reply::Armed));
    assert!(s.armed());
    assert!(s.push_event(S, EventKind::Tap, 1));
    assert!(s.push_event(2 * S, EventKind::Steps, 12));
    let Ok(Reply::Events { lost, n, events }) = s.handle(9, 0, &Request::MotionPoll { after: 0 }) else { panic!() };
    assert_eq!((lost, n), (0, 2));
    assert_eq!(events[1].unwrap().arg, 12);
    let Ok(Reply::Events { n, .. }) = s.handle(9, 0, &Request::MotionPoll { after: 2 }) else { panic!() };
    assert_eq!(n, 0);
    // a second armer keeps it on when the first leaves
    s.handle(8, 0, &Request::MotionArm { on: true }).unwrap();
    s.release(7);
    assert!(s.armed());
    s.handle(8, 0, &Request::MotionArm { on: false }).unwrap();
    assert!(!s.armed());
}

#[test]
fn a_full_event_queue_drops_the_oldest_and_says_how_many_were_lost() {
    let mut s = ready();
    s.handle(1, 0, &Request::MotionArm { on: true }).unwrap();
    for i in 0..(EVENTQ as u64 + 5) {
        s.push_event(i, EventKind::AnyMotion, 0);
    }
    // seqs 1..=21 were queued, the newest 16 (6..=21) kept; a reader at 0 lost 5, and gets 8 of the 16
    let Ok(Reply::Events { lost, n, events }) = s.handle(1, 0, &Request::MotionPoll { after: 0 }) else { panic!() };
    assert_eq!((lost, n as usize), (5, EVENTS_MAX));
    assert_eq!(events[0].unwrap().seq, 6);
    // the rest follow from the last one it got
    let Ok(Reply::Events { lost, events, .. }) = s.handle(1, 0, &Request::MotionPoll { after: 13 }) else { panic!() };
    assert_eq!((lost, events[0].unwrap().seq), (0, 14));
}

#[test]
fn arming_needs_a_ready_sensor_and_a_free_slot() {
    let mut s = SensorSvc::new();
    assert_eq!(s.handle(1, 0, &Request::MotionArm { on: true }), Err(err::ENODEV));
    s.set_state(true, State::Ready, 0);
    for pid in 0..ARMERS as u32 {
        assert!(s.handle(pid, 0, &Request::MotionArm { on: true }).is_ok());
    }
    assert_eq!(s.handle(99, 0, &Request::MotionArm { on: true }), Err(err::ENOMEM));
    assert!(s.handle(0, 0, &Request::MotionArm { on: true }).is_ok(), "arming twice is one slot");
}

#[test]
fn the_motion_reading_is_the_latest_sample() {
    let mut s = ready();
    assert_eq!(s.handle(1, 0, &Request::ReadMotion), Err(err::EAGAIN));
    s.push_motion(S, [10, -20, 1000], [1, 2, 3]);
    let Ok(Reply::Motion(m)) = s.handle(1, 0, &Request::ReadMotion) else { panic!() };
    assert_eq!((m.seq, m.accel_mg, m.gyro_dps10), (1, [10, -20, 1000], [1, 2, 3]));
}

fn state(s: &mut SensorSvc) -> (State, u16) {
    let Ok(Reply::Info { env, .. }) = s.handle(1, 0, &Request::Info) else { panic!() };
    (env.state, env.error)
}

#[test]
fn one_missed_poll_keeps_the_last_sample_and_three_are_a_fault() {
    let mut s = SensorSvc::new();
    s.set_state(false, State::Starting, 0);
    s.env_polled(0, None); // the first poll only sets the chip up
    assert_eq!(read(&mut s), Err(err::EAGAIN));
    s.env_polled(5 * S, Some(env(21_000, None)));
    let first = read(&mut s).unwrap();
    assert_eq!((first.seq, first.mono_us, first.temp_mc), (1, 5 * S, 21_000));
    // a failed transaction: that poll and the one that sets the chip up again
    s.env_polled(10 * S, None);
    s.env_polled(15 * S, None);
    assert_eq!(read(&mut s), Ok(first), "the old sample, with its own time");
    s.env_polled(20 * S, Some(env(22_000, None)));
    assert_eq!(read(&mut s).unwrap().seq, 2);
    for i in 5..8 {
        s.env_polled(i * 5 * S, None);
    }
    assert_eq!((state(&mut s), read(&mut s)), ((State::Fault, 5), Err(err::EIO)));
    s.env_polled(60 * S, Some(env(23_000, None)));
    assert_eq!((state(&mut s), read(&mut s).unwrap().seq), ((State::Ready, 0), 3));
    assert_eq!(history(&mut s, 0).len(), 1, "the three hours go on over a fault, five minutes apart");
    s.env_polled(305 * S, Some(env(23_000, None)));
    assert_eq!(history(&mut s, 0).iter().map(|e| e.seq).collect::<std::vec::Vec<_>>(), [1, 4]);
}

#[test]
fn a_chip_that_never_answers_is_absent_and_a_late_one_is_ready() {
    let mut s = SensorSvc::new();
    s.set_state(false, State::Starting, 0);
    for i in 0..300 {
        s.env_polled(i * 5 * S, None);
    }
    assert_eq!(state(&mut s), (State::Absent, 0));
    s.env_polled(1501 * S, Some(env(20_000, None)));
    assert_eq!(state(&mut s), (State::Ready, 0));
}

#[test]
fn the_interval_told_is_the_thermal_watchs() {
    let Ok(Reply::Info { env, .. }) = ready().handle(1, 0, &Request::Info) else { panic!() };
    assert_eq!(u32::from(env.min_interval_ms), crate::power::THERMAL_POLL_MS);
}

fn conn(caps: u32) -> ConnInfo {
    ConnInfo { conn: 0, client: 0, pid: 7, badge: 0, caps }
}

/// One message through `call`, with what was saved.
fn call(s: &mut SensorSvc, caps: u32, now_us: u64, req: &Request, saves: bool) -> (Result<Reply, isize>, Option<i32>) {
    let mut buf = [0u8; MSG_MAX];
    let len = lichen_abi::msg::encode(req, 3, &mut buf).unwrap();
    let mut saved = None;
    let out = s.call(&conn(caps), &mut buf, len, now_us, |o| {
        saved = Some(o);
        saves
    });
    let r = match out {
        SvcOut::Reply { len, .. } => Ok(decode::<Reply>(&buf[..len as usize]).unwrap().1.unwrap()),
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    };
    (r, saved)
}

#[test]
fn a_message_is_answered_and_a_bad_one_refused() {
    let mut s = ready();
    s.push_env(S, env(21_000, None));
    let (r, saved) = call(&mut s, 0, S, &Request::ReadEnv, true);
    assert!(matches!(r, Ok(Reply::Env(e)) if e.temp_mc == 21_000 && e.pressure_pa == 101_000));
    assert_eq!(saved, None);
    let mut buf = [0u8; MSG_MAX];
    assert_eq!(s.call(&conn(0), &mut buf, 0, S, |_| true), SvcOut::Fail(err::EINVAL));
    assert_eq!(s.call(&conn(0), &mut buf, MSG_MAX + 1, S, |_| true), SvcOut::Fail(err::EINVAL));
}

#[test]
fn an_offset_is_in_force_once_it_is_saved_and_flash_is_written_only_for_a_new_one() {
    let mut s = ready();
    let cal = |o| Request::Calibrate { offset_mc: o };
    assert_eq!(call(&mut s, 0, S, &cal(500), true), (Err(err::EPERM), None));
    assert_eq!(call(&mut s, cap::SETTINGS_WRITE, S, &cal(500), false), (Err(err::EIO), Some(500)));
    assert_eq!(s.offset_mc(), 0, "not saved, not in force");
    assert_eq!(call(&mut s, cap::SETTINGS_WRITE, S + 1, &cal(500), true), (Err(err::EAGAIN), None));
    assert_eq!(call(&mut s, cap::SETTINGS_WRITE, 2 * S, &cal(500), true), (Ok(Reply::Calibrated), Some(500)));
    assert_eq!(s.offset_mc(), 500);
    assert_eq!(call(&mut s, cap::SETTINGS_WRITE, 2 * S + 1, &cal(500), true), (Ok(Reply::Calibrated), None));
}

/// The kernel takes the service as a zeroed PSRAM block.
#[test]
#[allow(unsafe_code)]
fn an_all_zero_service_is_a_fresh_one() {
    // SAFETY: what this test is for: every field is an integer, a bool, a `repr(u8)` enum with a value 0, or an array or a
    // struct of those, for all of which zeros are a value.
    let mut zeroed: SensorSvc = unsafe { core::mem::MaybeUninit::zeroed().assume_init() };
    let mut fresh = SensorSvc::new();
    for s in [&mut zeroed, &mut fresh] {
        assert_eq!((state(s), read(s), s.armed(), s.offset_mc()), ((State::Absent, 0), Err(err::ENODEV), false, 0));
        s.set_state(false, State::Ready, 0);
        s.set_state(true, State::Ready, 0);
        assert_eq!(read(s), Err(err::EAGAIN));
        assert!(history(s, 0).is_empty());
        assert!(s.push_env(0, env(20_000, None)) && s.push_motion(0, [1, 2, 3], [4, 5, 6]));
        s.handle(1, 0, &Request::MotionArm { on: true }).unwrap();
        assert!(s.push_event(0, EventKind::Tap, 1));
        assert_eq!((read(s).unwrap().seq, history(s, 0).len()), (1, 1));
        let Ok(Reply::Events { lost: 0, n: 1, .. }) = s.handle(1, 0, &Request::MotionPoll { after: 0 }) else {
            panic!()
        };
        assert_eq!(call(s, cap::SETTINGS_WRITE, 0, &Request::Calibrate { offset_mc: 5 }, true).1, Some(5));
    }
    assert!(core::mem::size_of::<SensorSvc>() <= 4096, "one PSRAM page");
}
