use super::*;
use lichen_link::airtime::MESH_PARAMS;
use lichen_link::lora::{
    AIRTIME_STATUS_LEN, ParamsRefusal, Prio, RadioParams, SWEEP_EVERY_MS, SweepEnd, SweepPlan, SweepRefusal,
};

fn tx_body(seq: u16, class: Class, frame: &[u8]) -> ([u8; BODY_MAX], usize) {
    let mut b = [0u8; BODY_MAX];
    let n = Request::Tx { seq, class, prio: Prio::Message, frame }.encode(&mut b).unwrap();
    (b, n)
}

fn ready() -> LoraPath {
    let mut p = LoraPath::new();
    // an hour of uptime: the meter after a reset has earned its share back
    p.tick(0);
    p.tick(3_600_000);
    p.set_state(RadioState::Ready);
    assert!(p.from_host(&[L_RADIO, RadioMode::Rx as u8]), "a mode is not answered by an ack: credit back at once");
    drain_params(&mut p);
    p
}

/// Takes the parameters' status and the word on sweeps (#954) off the queue when they are next.
fn drain_params(p: &mut LoraPath) {
    let mut out = [0u8; BODY_MAX];
    while let Some((pick @ (Pick::Params | Pick::Sweep), _)) = p.peek(&mut out) {
        p.sent(pick);
    }
}

/// The next body, decoded, and consumed. The parameters' status (#936) is skipped: the tests of the other bodies do not care
/// that one comes first in a session, and `params_*` tests below read it with `next_any`.
fn next(p: &mut LoraPath) -> Option<(Pick, std::vec::Vec<u8>)> {
    loop {
        let (pick, body) = next_any(p)?;
        if !matches!(pick, Pick::Params | Pick::Sweep) {
            return Some((pick, body));
        }
    }
}

fn next_any(p: &mut LoraPath) -> Option<(Pick, std::vec::Vec<u8>)> {
    let mut out = [0u8; BODY_MAX];
    let (pick, n) = p.peek(&mut out)?;
    p.sent(pick);
    Some((pick, out[..n].to_vec()))
}

fn ack_of(p: &mut LoraPath) -> (u16, Result<(), TxRefusal>) {
    let (pick, body) = next(p).expect("an ack is owed");
    assert_eq!(pick, Pick::Ack);
    match Event::decode(&body).unwrap() {
        Event::TxAck { seq, status } => (seq, status),
        e => panic!("{e:?}"),
    }
}

#[test]
fn a_radio_that_never_said_ready_takes_nothing() {
    let mut p = LoraPath::new();
    assert_eq!(p.state(), RadioState::Off, "the default is non-transmitting");
    let (b, n) = tx_body(1, Class::Mesh, &[1, 2, 3]);
    assert!(!p.from_host(&b[..n]), "the credit waits for the ack");
    assert_eq!(ack_of(&mut p), (1, Err(TxRefusal::Off)));
    assert!(p.next_job().is_none(), "nothing reaches the radio thread");
}

#[test]
fn an_accepted_frame_is_queued_charged_and_reported_when_sent() {
    let mut p = ready();
    let frame = [7u8; 100];
    let (b, n) = tx_body(9, Class::Mesh, &frame);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (9, Ok(())));
    let job = p.next_job().unwrap();
    assert_eq!((job.seq, job.frame()), (9, &frame[..]));
    let cost = frame_airtime_us(100, &MESH_PARAMS);
    assert_eq!(job.cost_us, cost);
    assert!(p.next_job().is_none(), "one frame on air at a time");
    p.job_done(true);
    let (pick, body) = next(&mut p).unwrap();
    assert_eq!(pick, Pick::Done);
    assert_eq!(Event::decode(&body).unwrap(), Event::TxDone { seq: 9, airtime_us: cost });
    // the meter's status follows, and it shows the charge
    let (pick, body) = next(&mut p).unwrap();
    assert_eq!(pick, Pick::Airtime);
    assert_eq!(body.len(), AIRTIME_STATUS_LEN);
    let Event::Airtime(a) = Event::decode(&body).unwrap() else { panic!() };
    assert_eq!(a.mesh.used_ms, cost / 1000);
    assert!(next(&mut p).is_none());
}

#[test]
fn bulk_is_refused_and_class_zero_stops_at_its_share() {
    let mut p = ready();
    let frame = [1u8; 255];
    let (b, n) = tx_body(1, Class::Bulk, &frame);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (1, Err(TxRefusal::Policy)), "bulk is off by default");
    let mut sent_us = 0u64;
    let mut refused = None;
    for seq in 2..200u16 {
        let (b, n) = tx_body(seq, Class::Mesh, &frame);
        p.from_host(&b[..n]);
        match ack_of(&mut p) {
            (_, Ok(())) => {
                let j = p.next_job().unwrap();
                sent_us += u64::from(j.cost_us);
                p.job_done(true);
                while next(&mut p).is_some() {}
            }
            (_, Err(r)) => {
                refused = Some(r);
                break;
            }
        }
    }
    assert_eq!(refused, Some(TxRefusal::Airtime));
    // 1 % of an hour is 36 s; one more frame would have crossed it
    assert!(sent_us <= 36_000_000 && sent_us + u64::from(frame_airtime_us(255, &MESH_PARAMS)) > 36_000_000);
}

#[test]
fn a_full_queue_is_busy_and_costs_no_airtime() {
    let mut p = ready();
    for seq in 0..JOBS as u16 {
        let (b, n) = tx_body(seq, Class::Mesh, &[1; 10]);
        p.from_host(&b[..n]);
        assert_eq!(ack_of(&mut p).1, Ok(()));
    }
    let (b, n) = tx_body(77, Class::Mesh, &[1; 10]);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (77, Err(TxRefusal::Busy)));
    // drain the queue unsent: every charge goes back, the meter reads zero
    while let Some(_j) = p.next_job() {
        p.job_done(false);
    }
    p.set_state(RadioState::Off);
    p.set_state(RadioState::Ready);
    let mut out = [0u8; BODY_MAX];
    while let Some((pick, _)) = p.peek(&mut out) {
        p.sent(pick);
    }
    p.airtime_owed = true;
    let (_, n) = p.peek(&mut out).unwrap();
    let Event::Airtime(a) = Event::decode(&out[..n]).unwrap() else { panic!() };
    assert_eq!(a.mesh.used_ms, 0);
}

#[test]
fn the_radio_going_off_drops_what_was_queued_and_gives_the_airtime_back() {
    let mut p = ready();
    let (b, n) = tx_body(1, Class::Mesh, &[1; 200]);
    p.from_host(&b[..n]);
    let _ = ack_of(&mut p);
    p.set_state(RadioState::Off);
    assert!(p.next_job().is_none(), "a frame accepted while the radio was on is not sent after it went off");
    p.set_state(RadioState::Ready);
    assert_eq!(ack_of_failed(&mut p), (1, TxRefusal::Off), "the host is told the frame was dropped");
    drain_params(&mut p);
    let mut out = [0u8; BODY_MAX];
    let (pick, n) = p.peek(&mut out).unwrap();
    assert_eq!(pick, Pick::Airtime);
    let Event::Airtime(a) = Event::decode(&out[..n]).unwrap() else { panic!() };
    assert_eq!((a.state, a.mesh.used_ms), (RadioState::Ready, 0));
}

#[test]
fn an_unknown_class_is_refused_by_name_and_garbage_returns_the_credit() {
    let mut p = ready();
    while next(&mut p).is_some() {}
    let (mut b, n) = tx_body(5, Class::Mesh, &[1, 2, 3]);
    b[3] = 9; // the class byte
    assert!(!p.from_host(&b[..n]));
    assert_eq!(ack_of(&mut p), (5, Err(TxRefusal::Policy)));
    assert!(p.from_host(&[0x55, 1, 2]), "an unknown kind: dropped, credit back at once");
    assert!(p.from_host(&[]), "empty: dropped");
    assert!(p.from_host(&[L_TX, 1]), "a TX too short to name a seq: dropped");
    assert_eq!(p.bad, 4, "the unknown class and the three dropped");
    assert!(!p.has_output());
    assert!(p.next_job().is_none());
}

#[test]
fn a_meter_request_is_answered_and_returns_the_credit_at_once() {
    let mut p = ready();
    assert!(p.from_host(&[lichen_link::lora::L_AIRTIME_REQ]));
    let (pick, _) = next(&mut p).unwrap();
    assert_eq!(pick, Pick::Airtime);
}

#[test]
fn heard_frames_wait_in_a_bounded_queue_and_only_while_ready() {
    let mut p = LoraPath::new();
    assert!(!p.put_rx(-90, 8, &[1]), "off: nothing is heard");
    p.set_state(RadioState::Ready);
    p.from_host(&[L_RADIO, 1]);
    while next(&mut p).is_some() {}
    assert!(!p.put_rx(-90, 8, &[]) && !p.put_rx(-90, 8, &[0; 256]));
    assert!(p.put_rx(-90, 8, &[1, 2]) && p.put_rx(-91, 9, &[3]));
    assert!(!p.put_rx(-92, 7, &[4]), "full: the newest is dropped and counted");
    assert_eq!(p.dropped, 1);
    let (pick, body) = next(&mut p).unwrap();
    assert_eq!(pick, Pick::Heard);
    assert_eq!(Event::decode(&body).unwrap(), Event::Rx { rssi_dbm: -90, snr_q4: 8, frame: &[1, 2] });
}

#[test]
fn a_new_session_forgets_what_the_old_one_asked() {
    let mut p = ready();
    let (b, n) = tx_body(1, Class::Mesh, &[1; 50]);
    p.from_host(&b[..n]);
    p.put_rx(-90, 8, &[1]);
    p.session_reset();
    assert!(p.next_job().is_none());
    let mut out = [0u8; BODY_MAX];
    let (pick, _) = p.peek(&mut out).expect("the new session is told where the radio stands");
    assert_eq!(pick, Pick::Params, "first that this device knows PARAMS");
    p.sent(pick);
    let (pick, _) = p.peek(&mut out).expect("then that it knows sweeps");
    assert_eq!(pick, Pick::Sweep);
    p.sent(pick);
    let (pick, _) = p.peek(&mut out).expect("then where the radio stands");
    assert_eq!(pick, Pick::Airtime);
    p.sent(pick);
    assert!(p.peek(&mut out).is_none());
}

#[test]
fn the_radio_boots_off_and_a_transmit_while_off_is_refused_and_counted() {
    let mut p = LoraPath::new();
    p.set_state(RadioState::Ready);
    assert_eq!(p.mode(), RadioMode::Off, "boots off, ready hardware or not");
    let (b, n) = tx_body(1, Class::Mesh, &[1]);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (1, Err(TxRefusal::Off)));
    assert_eq!(p.refused_off, 1);
    assert!(p.next_job().is_none() && !p.put_rx(-90, 0, &[1]));
}

#[test]
fn a_mode_of_off_drops_what_was_queued_and_a_new_session_starts_off() {
    let mut p = ready();
    let (b, n) = tx_body(1, Class::Mesh, &[1; 100]);
    p.from_host(&b[..n]);
    let _ = ack_of(&mut p);
    p.from_host(&[L_RADIO, 0]);
    assert!(p.next_job().is_none());
    p.from_host(&[L_RADIO, 1]);
    assert!(p.next_job().is_none(), "what was dropped does not come back");
    p.session_reset();
    assert_eq!(p.mode(), RadioMode::Off);
    drain_params(&mut p);
    let mut out = [0u8; BODY_MAX];
    let (_, n) = p.peek(&mut out).unwrap();
    let Event::Airtime(a) = Event::decode(&out[..n]).unwrap() else { panic!() };
    assert_eq!((a.state, a.mesh.used_ms), (RadioState::Off, 0), "nothing charged for what never went on air");
}

/// The next body, which must be a dropped frame's report.
fn ack_of_failed(p: &mut LoraPath) -> (u16, TxRefusal) {
    let (pick, body) = next(p).expect("a report is owed");
    assert_eq!(pick, Pick::Failed);
    match Event::decode(&body).unwrap() {
        Event::TxAck { seq, status: Err(why) } => (seq, why),
        e => panic!("{e:?}"),
    }
}

#[test]
fn a_frame_that_never_left_is_refunded_and_one_cut_off_is_not_and_both_are_reported() {
    let mut p = ready();
    while next(&mut p).is_some() {}
    let charge = frame_airtime_us(50, &MESH_PARAMS) / 1000;
    for (seq, lost, used) in [(1u16, false, 0), (2, true, charge)] {
        let (b, n) = tx_body(seq, Class::Mesh, &[1; 50]);
        p.from_host(&b[..n]);
        assert_eq!(ack_of(&mut p), (seq, Ok(())));
        p.next_job().unwrap();
        if lost {
            p.job_lost();
        } else {
            p.job_done(false);
        }
        assert_eq!(ack_of_failed(&mut p), (seq, TxRefusal::Failed));
        p.airtime_owed = true;
        let (_, body) = next(&mut p).unwrap();
        let Event::Airtime(a) = Event::decode(&body).unwrap() else { panic!() };
        assert_eq!(a.mesh.used_ms, used);
        while next(&mut p).is_some() {}
    }
}

#[test]
fn mode_off_and_a_fault_report_what_they_drop_a_new_session_reports_nothing() {
    for (fault, why) in [(false, TxRefusal::Off), (true, TxRefusal::Failed)] {
        let mut p = ready();
        let (b, n) = tx_body(4, Class::Mesh, &[1; 10]);
        p.from_host(&b[..n]);
        let _ = ack_of(&mut p);
        if fault {
            p.set_state(RadioState::Fault);
        } else {
            p.from_host(&[L_RADIO, 0]);
        }
        assert_eq!(ack_of_failed(&mut p), (4, why));
    }
    let mut p = ready();
    while next(&mut p).is_some() {}
    let (b, n) = tx_body(5, Class::Mesh, &[1; 10]);
    p.from_host(&b[..n]);
    p.session_reset();
    let (pick, _) = next(&mut p).unwrap();
    assert_eq!(pick, Pick::Airtime);
}

#[test]
fn right_after_a_reset_nothing_is_sent_and_a_minute_of_uptime_earns_a_frame() {
    let mut p = LoraPath::new();
    // a timer that a reset left running: the meter counts from here, not from the timer's zero
    p.tick(7_200_000);
    p.set_state(RadioState::Ready);
    p.from_host(&[L_RADIO, 1]);
    while next(&mut p).is_some() {}
    let (b, n) = tx_body(1, Class::Mesh, &[1; 20]);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (1, Err(TxRefusal::Airtime)));
    p.tick(7_260_000);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (1, Ok(())));
}

#[test]
fn a_radio_body_that_does_not_decode_turns_the_radio_off() {
    // a mode a later host might append, a missing one, a longer body: never "stay as you were"
    for body in [&[L_RADIO, 2][..], &[L_RADIO], &[L_RADIO, 1, 0]] {
        let mut p = ready();
        assert_eq!(p.mode(), RadioMode::Rx);
        assert!(p.from_host(body), "the credit goes back at once");
        assert_eq!(p.mode(), RadioMode::Off, "{body:?}");
        assert_eq!(p.bad, 1);
    }
}

#[test]
fn the_outcome_of_a_frame_in_flight_when_the_session_ended_reaches_nobody() {
    for lost in [false, true] {
        let mut p = ready();
        while next(&mut p).is_some() {}
        let (b, n) = tx_body(9, Class::Mesh, &[1; 50]);
        p.from_host(&b[..n]);
        p.next_job().unwrap();
        p.session_reset();
        while next(&mut p).is_some() {}
        assert!(p.next_job().is_none(), "the radio is still busy with it");
        if lost {
            p.job_lost();
        } else {
            p.job_done(false);
        }
        let mut out = [0u8; BODY_MAX];
        let picks: std::vec::Vec<_> = std::iter::from_fn(|| next(&mut p)).map(|(k, _)| k).collect();
        assert!(!picks.contains(&Pick::Failed) && !picks.contains(&Pick::Ack), "{lost}: {picks:?}");
        let _ = &mut out;
    }
}

// ---- the radio parameters (#936) ----

fn params_body(p: RadioParams) -> ([u8; BODY_MAX], usize) {
    let mut b = [0u8; BODY_MAX];
    let n = Request::Params(p).encode(&mut b).unwrap();
    (b, n)
}

fn sf11() -> RadioParams {
    RadioParams { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: 14 }
}

/// The status the device owes, decoded.
fn params_status(p: &mut LoraPath) -> (Result<(), ParamsRefusal>, RadioParams) {
    // other bodies (a frame's report) may come first
    let body = loop {
        let (pick, body) = next_any(p).expect("a status is owed");
        if pick == Pick::Params {
            break body;
        }
    };
    match Event::decode(&body).unwrap() {
        Event::Params { status, params } => (status, params),
        e => panic!("{e:?}"),
    }
}

#[test]
fn a_session_starts_with_its_default_and_says_it_knows_parameters() {
    let mut p = LoraPath::new();
    assert_eq!(params_status(&mut p), (Ok(()), RadioParams::DEFAULT));
    assert!(p.params_change().is_none());
}

#[test]
fn a_preset_inside_the_plan_is_taken_charged_at_and_the_chip_follows_before_any_frame() {
    let mut p = ready();
    let (b, n) = params_body(sf11());
    assert!(p.from_host(&b[..n]), "a parameters body is answered by an event, the credit goes back at once");
    assert_eq!(params_status(&mut p), (Ok(()), sf11()));
    assert_eq!(p.params_change(), Some(sf11()), "the radio thread is to reconfigure");
    // a frame asked for now is charged at the new parameters, and waits for the chip
    let (b, n) = tx_body(1, Class::Mesh, &[7; 50]);
    p.from_host(&b[..n]);
    let _ = ack_of(&mut p);
    assert!(p.next_job().is_none(), "no frame leaves with parameters the chip does not run yet");
    p.params_applied(sf11());
    let job = p.next_job().expect("now it goes");
    assert_eq!(job.cost_us, frame_airtime_us(50, &sf11().airtime()));
    assert!(job.cost_us > 3 * frame_airtime_us(50, &MESH_PARAMS), "SF11 at 250 kHz is much longer than the default");
}

#[test]
fn a_refused_preset_changes_nothing_and_the_answer_names_why_and_what_is_in_force() {
    let mut p = ready();
    for (want, bad) in [
        (ParamsRefusal::Band, RadioParams { freq_khz: 910_525, ..RadioParams::DEFAULT }),
        (ParamsRefusal::Range, RadioParams { sf: 13, ..RadioParams::DEFAULT }),
        (ParamsRefusal::Range, RadioParams { bw_hz: 500_000, ..RadioParams::DEFAULT }),
        (ParamsRefusal::Range, RadioParams { tx_dbm: 30, ..RadioParams::DEFAULT }),
    ] {
        let (b, n) = params_body(bad);
        p.from_host(&b[..n]);
        assert_eq!(params_status(&mut p), (Err(want), RadioParams::DEFAULT), "{bad:?}");
        assert!(p.params_change().is_none());
    }
}

#[test]
fn a_change_while_a_frame_is_queued_or_on_air_is_busy() {
    let mut p = ready();
    let (b, n) = tx_body(1, Class::Mesh, &[1; 50]);
    p.from_host(&b[..n]);
    let _ = ack_of(&mut p);
    let (b, n) = params_body(sf11());
    p.from_host(&b[..n]);
    assert_eq!(params_status(&mut p), (Err(ParamsRefusal::Busy), RadioParams::DEFAULT), "queued");
    let job = p.next_job().unwrap();
    p.from_host(&b[..n]);
    assert_eq!(params_status(&mut p), (Err(ParamsRefusal::Busy), RadioParams::DEFAULT), "on air");
    assert_eq!(job.cost_us, frame_airtime_us(50, &MESH_PARAMS), "charged at what the chip ran");
    p.job_done(true);
    p.from_host(&b[..n]);
    assert_eq!(params_status(&mut p).0, Ok(()), "out: now it may change");
}

#[test]
fn a_change_buys_no_airtime_and_a_new_session_returns_to_the_default() {
    let mut p = ready();
    let (b, n) = tx_body(1, Class::Mesh, &[1; 100]);
    p.from_host(&b[..n]);
    let _ = ack_of(&mut p);
    let job = p.next_job().unwrap();
    p.job_done(true);
    let used_before = job.cost_us;
    let (b, n) = params_body(sf11());
    p.from_host(&b[..n]);
    p.params_applied(sf11());
    // the meter still holds what was sent
    p.from_host(&[lichen_link::lora::L_AIRTIME_REQ]);
    let mut seen = std::vec::Vec::new();
    while let Some((pick, body)) = next_any(&mut p) {
        if pick == Pick::Airtime {
            seen.push(body);
        }
    }
    let Event::Airtime(a) = Event::decode(seen.last().unwrap()).unwrap() else { panic!() };
    assert_eq!(u64::from(a.mesh.used_ms), u64::from(used_before) / 1000);
    // a new session: the default again, and the chip is to follow
    p.session_reset();
    assert_eq!(p.params(), RadioParams::DEFAULT);
    assert_eq!(p.params_change(), Some(RadioParams::DEFAULT));
}

#[test]
fn a_second_preset_that_arrives_while_the_first_is_being_applied_is_not_forgotten() {
    let mut p = ready();
    let p1 = sf11();
    let p2 = RadioParams { freq_khz: 869_432, bw_hz: 62_500, sf: 8, cr: 8, tx_dbm: 22 };
    let (b, n) = params_body(p1);
    p.from_host(&b[..n]);
    // the radio thread takes P1 and starts on the chip...
    let taking = p.params_change().unwrap();
    assert_eq!(taking, p1);
    // ...and the host's P2 arrives before it is done (nothing is queued or on air: it is accepted)
    let (b, n) = params_body(p2);
    p.from_host(&b[..n]);
    assert_eq!(params_status(&mut p).1, p2, "the newest is in force");
    // the thread finishes P1: the chip is not in step, the flag stays
    p.params_applied(taking);
    assert_eq!(p.params_change(), Some(p2), "the next pass applies P2");
    let (b, n) = tx_body(1, Class::Mesh, &[1; 20]);
    p.from_host(&b[..n]);
    let _ = ack_of(&mut p);
    assert!(p.next_job().is_none(), "no frame is handed out while the chip runs P1 and the meter charged P2");
    p.params_applied(p2);
    assert!(p.params_change().is_none());
    assert_eq!(p.next_job().unwrap().cost_us, frame_airtime_us(20, &p2.airtime()));
}

// ---- the band sweep (#954) ----

fn ask_sweep(p: &mut LoraPath, plan: SweepPlan) {
    let mut b = [0u8; BODY_MAX];
    let n = Request::Sweep(plan).encode(&mut b).unwrap();
    assert!(p.from_host(&b[..n]), "the credit goes back at once");
}

/// The SWEEP_STATUS owed, consumed: how it ended, the wait and the levels.
fn sweep_status(p: &mut LoraPath) -> Option<(SweepEnd, u16, std::vec::Vec<u8>)> {
    while let Some((pick, body)) = next_any(p) {
        if pick == Pick::Sweep {
            let Ok(Event::Sweep { end, wait_ms, levels, .. }) = Event::decode(&body) else { panic!("{body:?}") };
            return Some((end, wait_ms, levels.to_vec()));
        }
    }
    None
}

#[test]
fn a_session_says_it_knows_sweeps_after_the_parameters_and_before_the_radio_state() {
    let mut p = LoraPath::new();
    for _ in 0..2 {
        p.session_reset();
        let picks: std::vec::Vec<_> = core::iter::from_fn(|| next_any(&mut p).map(|(k, _)| k)).collect();
        assert_eq!(picks, [Pick::Params, Pick::Sweep, Pick::Airtime]);
    }
}

#[test]
fn a_sweep_is_run_once_reported_and_the_next_one_has_to_wait() {
    let mut p = ready();
    ask_sweep(&mut p, SweepPlan::BAND);
    assert_eq!(sweep_status(&mut p), None, "nothing to say until it is over");
    assert_eq!(p.sweep_start(), Some(SweepPlan::BAND));
    assert_eq!(p.sweep_start(), None, "once");
    for i in 0..24 {
        p.sweep_level(i, 200 + i);
    }
    p.sweep_level(200, 1); // a step no plan has is ignored
    p.tick(3_600_100);
    p.sweep_end(Ok(()), 100);
    assert_eq!(sweep_status(&mut p), Some((SweepEnd::Done, SWEEP_EVERY_MS - 100, (200..224).collect())));
    // too soon, however often it is asked, across a new session too
    let refused = |w| Some((SweepEnd::Refused(SweepRefusal::TooSoon), w, std::vec![]));
    ask_sweep(&mut p, SweepPlan::BAND);
    assert_eq!(sweep_status(&mut p), refused(SWEEP_EVERY_MS - 100));
    p.session_reset();
    p.from_host(&[L_RADIO, RadioMode::Rx as u8]);
    assert_eq!(sweep_status(&mut p).unwrap().0, SweepEnd::Idle);
    p.tick(3_600_000 + u64::from(SWEEP_EVERY_MS) - 1);
    ask_sweep(&mut p, SweepPlan::BAND);
    assert_eq!(sweep_status(&mut p), refused(1));
    p.tick(3_600_000 + u64::from(SWEEP_EVERY_MS));
    ask_sweep(&mut p, SweepPlan::BAND);
    assert!(p.sweep_start().is_some());
}

#[test]
fn a_reset_of_the_device_buys_no_sweep() {
    let mut p = LoraPath::new();
    p.tick(500_000); // the timer ran on through the reset
    p.set_state(RadioState::Ready);
    p.from_host(&[L_RADIO, RadioMode::Rx as u8]);
    drain_params(&mut p);
    ask_sweep(&mut p, SweepPlan::BAND);
    assert_eq!(sweep_status(&mut p).unwrap().0, SweepEnd::Refused(SweepRefusal::TooSoon));
}

#[test]
fn a_hostile_plan_or_a_radio_that_is_off_or_busy_is_refused_and_nothing_reaches_the_radio() {
    let refusal = |p: &mut LoraPath, plan| {
        ask_sweep(p, plan);
        assert_eq!(p.sweep_start(), None);
        match sweep_status(p) {
            Some((SweepEnd::Refused(r), _, l)) if l.is_empty() => r,
            other => panic!("{other:?}"),
        }
    };
    let mut p = ready();
    let band = SweepPlan::BAND;
    assert_eq!(refusal(&mut p, SweepPlan { start_khz: 868_100, ..band }), SweepRefusal::Band);
    assert_eq!(refusal(&mut p, SweepPlan { count: 255, step_khz: 1, ..band }), SweepRefusal::Range);
    let (b, n) = tx_body(1, Class::Mesh, &[1; 20]);
    p.from_host(&b[..n]);
    assert_eq!(refusal(&mut p, band), SweepRefusal::Busy, "queued");
    p.next_job().unwrap();
    assert_eq!(refusal(&mut p, band), SweepRefusal::Busy, "on air");
    p.job_done(true);
    p.set_state(RadioState::Fault);
    assert_eq!(refusal(&mut p, band), SweepRefusal::Fault);
    p.set_state(RadioState::Ready);
    p.from_host(&[L_RADIO, RadioMode::Off as u8]);
    assert_eq!(refusal(&mut p, band), SweepRefusal::Off);
    // none of these used up the interval
    p.from_host(&[L_RADIO, RadioMode::Rx as u8]);
    ask_sweep(&mut p, band);
    assert!(p.sweep_start().is_some());
}

#[test]
fn a_frame_asked_for_during_a_sweep_waits_for_its_end_and_a_second_sweep_does_not_disturb_it() {
    let mut p = ready();
    ask_sweep(&mut p, SweepPlan::BAND);
    let (b, n) = tx_body(4, Class::Mesh, &[1; 20]);
    p.from_host(&b[..n]);
    assert_eq!(ack_of(&mut p), (4, Ok(())), "accepted");
    assert!(p.next_job().is_none(), "not before the sweep it came after");
    p.sweep_start().unwrap();
    assert!(p.next_job().is_none(), "nor during it");
    ask_sweep(&mut p, SweepPlan { count: 2, ..SweepPlan::BAND });
    assert_eq!(sweep_status(&mut p).unwrap().0, SweepEnd::Refused(SweepRefusal::Busy));
    assert!(p.sweep_wanted());
    p.sweep_end(Ok(()), 90);
    let (end, _, levels) = sweep_status(&mut p).unwrap();
    assert_eq!((end, levels.len()), (SweepEnd::Done, 24), "the plan of the sweep that ran");
    assert_eq!(p.next_job().unwrap().seq, 4);
}

#[test]
fn a_sweep_ends_with_the_mode_the_radio_or_the_session() {
    for (stop, want) in [
        (
            (|p| {
                p.from_host(&[L_RADIO, RadioMode::Off as u8]);
            }) as fn(&mut LoraPath),
            SweepEnd::Refused(SweepRefusal::Off),
        ),
        (|p| p.set_state(RadioState::Fault), SweepEnd::Refused(SweepRefusal::Fault)),
        (|p| p.set_state(RadioState::Off), SweepEnd::Refused(SweepRefusal::Off)),
        (LoraPath::session_reset, SweepEnd::Idle),
    ] {
        for started in [false, true] {
            let mut p = ready();
            ask_sweep(&mut p, SweepPlan::BAND);
            assert_eq!(p.sweep_start().is_some() && started, started);
            stop(&mut p);
            assert!(!p.sweep_wanted());
            assert!(p.sweep_start().is_none());
            assert_eq!(sweep_status(&mut p).unwrap().0, want);
            // the radio thread's late report says nothing more
            p.sweep_end(Ok(()), 50);
            assert_eq!(sweep_status(&mut p), None);
        }
    }
}
