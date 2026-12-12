use super::*;
use lichen_link::lora::{Prio, AIRTIME_STATUS_LEN, L_RADIO};

fn tx_body(seq: u16, class: Class, frame: &[u8]) -> ([u8; BODY_MAX], usize) {
    let mut b = [0u8; BODY_MAX];
    let n = Request::Tx { seq, class, prio: Prio::Message, frame }.encode(&mut b).unwrap();
    (b, n)
}

fn ready() -> LoraPath {
    let mut p = LoraPath::new();
    p.set_state(RadioState::Ready);
    assert!(p.from_host(&[L_RADIO, RadioMode::Rx as u8]), "a mode is not answered by an ack: credit back at once");
    p
}

/// The next body, decoded, and consumed.
fn next(p: &mut LoraPath) -> Option<(Pick, std::vec::Vec<u8>)> {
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
    let mut out = [0u8; BODY_MAX];
    let (_, n) = p.peek(&mut out).unwrap();
    let Event::Airtime(a) = Event::decode(&out[..n]).unwrap() else { panic!() };
    assert_eq!((a.state, a.mesh.used_ms), (RadioState::Off, 0), "nothing charged for what never went on air");
}
