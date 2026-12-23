//! The LoRa channel (#637) across the real link: the host session against the C6 engine's `LoraPath`. Nothing here touches a
//! radio: the "radio thread" is the test, which takes the frames the policy accepted and reports them sent or not.
use super::*;
use lichen_link::lora::{Prio, RadioMode, RadioState, TxRefusal};
use std::vec;

fn acks(r: &Rig) -> Vec<(u16, Result<(), TxRefusal>)> {
    r.events
        .iter()
        .filter_map(|e| match e {
            HostEvent::LoraAck { seq, status } => Some((*seq, *status)),
            _ => None,
        })
        .collect()
}

/// The link up, the hardware ready and the host's mode asserted and answered.
fn listening() -> Rig {
    let mut r = Rig::up();
    // an hour of uptime: the meter after a reset has earned its share back
    r.s.eng.lora.tick(3_600_000);
    r.s.eng.lora.set_state(RadioState::Ready);
    r.h.lora_radio(RadioMode::Rx).unwrap();
    r.until("the radio listening", 300, |r| {
        r.events.iter().any(|e| matches!(e, HostEvent::LoraAirtime(a) if a.state == RadioState::Ready))
    });
    r
}

#[test]
fn a_new_session_starts_with_the_radio_off_and_the_host_must_say_again() {
    let mut r = listening();
    assert_eq!(r.s.eng.lora.mode(), RadioMode::Rx);
    // the C6 reboots: new engine, nothing remembered
    r.s.reset_c6(50);
    r.until("the link down", 6000, |r| !r.h.is_up());
    r.until("the link up again", 6000, |r| r.h.is_up());
    assert_eq!(r.s.eng.lora.mode(), RadioMode::Off);
}

#[test]
fn the_radio_is_off_until_its_thread_says_ready_and_a_refused_frame_never_reaches_it() {
    let mut r = Rig::up();
    assert!(r.h.lora_on(), "the C6 engine with the radio thread offers channel 3");
    r.h.lora_send(1, Prio::Message, b"hello").unwrap();
    r.until("the refusal", 300, |r| !acks(r).is_empty());
    assert_eq!(acks(&r), [(1, Err(TxRefusal::Off))]);
    assert!(r.s.eng.lora.next_job().is_none());
}

#[test]
fn a_radio_that_was_ready_before_the_link_came_up_is_reported_at_link_up() {
    let mut r = Rig::new();
    r.s.eng.lora.set_state(RadioState::Ready);
    r.until("the link up", 500, |r| r.h.is_up());
    r.h.lora_radio(RadioMode::Rx).unwrap();
    r.until("the state", 300, |r| {
        r.events.iter().any(|e| matches!(e, HostEvent::LoraAirtime(a) if a.state == RadioState::Ready))
    });
}

#[test]
fn a_frame_goes_to_the_radio_thread_and_the_host_hears_that_it_was_sent() {
    let mut r = listening();
    let frame: Vec<u8> = (0..255u16).map(|i| i as u8).collect();
    r.h.lora_send(7, Prio::Message, &frame).unwrap();
    assert_eq!(r.h.lora_send(8, Prio::Path, b"x"), Err(ReqError::Busy), "one request slot");
    r.until("the ack", 300, |r| !acks(r).is_empty());
    assert_eq!(acks(&r), [(7, Ok(()))]);
    let job = r.s.eng.lora.next_job().expect("accepted: the radio thread has it");
    assert_eq!((job.seq, job.frame()), (7, &frame[..]));
    r.s.eng.lora.job_done(true);
    r.until("the done", 300, |r| r.events.iter().any(|e| matches!(e, HostEvent::LoraDone { seq: 7, .. })));
    r.until("the meter", 300, |r| {
        r.events.iter().any(|e| matches!(e, HostEvent::LoraAirtime(a) if a.mesh.used_ms > 0))
    });
    assert_eq!(r.h.stats().lora_bad, 0);
}

#[test]
fn heard_frames_cross_one_at_a_time_and_the_second_waits_for_the_slot() {
    let mut r = listening();
    assert!(r.s.eng.lora.put_rx(-97, -12, &[1, 2, 3]) && r.s.eng.lora.put_rx(-60, 20, &[9; 255]));
    r.until("the first", 300, |r| r.h.lora_take().is_some());
    let h = r.h.lora_take().unwrap();
    assert_eq!((h.rssi_dbm, h.snr_q4, h.frame), (-97, -12, &[1u8, 2, 3][..]));
    r.run(50);
    assert_eq!(r.h.lora_take().unwrap().frame, &[1, 2, 3], "the slot holds it until released");
    r.h.lora_release();
    r.until("the second", 300, |r| r.h.lora_take().is_some());
    assert_eq!(r.h.lora_take().unwrap().frame.len(), 255);
}

#[test]
fn an_empty_or_oversize_frame_is_refused_on_the_host_and_nothing_is_sent() {
    let mut r = Rig::up();
    assert_eq!(r.h.lora_send(1, Prio::Message, &[]), Err(ReqError::TooLong));
    assert_eq!(r.h.lora_send(1, Prio::Message, &[0; 256]), Err(ReqError::TooLong));
    r.run(100);
    assert_eq!(r.h.stats().lora_tx, 0);
}

#[test]
fn a_request_kept_when_the_link_drops_does_not_go_out_after_it_returns() {
    let mut r = listening();
    let sent = r.h.stats().lora_tx;
    r.h.lora_send(3, Prio::Message, b"stale").unwrap();
    // the link fails before the pass that would send it
    r.h.lora_reset_for_test();
    r.run(200);
    assert!(r.s.eng.lora.next_job().is_none());
    assert_eq!(r.h.stats().lora_tx, sent);
}

#[test]
fn a_frame_the_radio_could_not_send_ends_as_a_refusal_not_as_pending() {
    let mut r = listening();
    r.h.lora_send(11, Prio::Message, b"x").unwrap();
    r.until("the ack", 300, |r| !acks(r).is_empty());
    r.s.eng.lora.next_job().unwrap();
    r.s.eng.lora.job_done(false);
    r.until("the final answer", 300, |r| acks(r).len() == 2);
    assert_eq!(acks(&r), [(11, Ok(())), (11, Err(TxRefusal::Failed))]);
}

fn params_events(r: &Rig) -> Vec<(Result<(), lichen_link::lora::ParamsRefusal>, lichen_link::lora::RadioParams)> {
    r.events
        .iter()
        .filter_map(|e| match e {
            HostEvent::LoraParams { status, params } => Some((*status, *params)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_device_says_at_the_start_of_a_session_that_it_knows_parameters_and_takes_a_preset_across_the_link() {
    use lichen_link::lora::{ParamsRefusal, RadioParams};
    let mut r = Rig::up();
    r.until("the session's own status", 300, |r| !params_events(r).is_empty());
    assert_eq!(params_events(&r), [(Ok(()), RadioParams::DEFAULT)]);
    let sf11 = RadioParams { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: 14 };
    r.h.lora_params(sf11).unwrap();
    r.until("the answer", 300, |r| params_events(r).len() == 2);
    assert_eq!(params_events(&r)[1], (Ok(()), sf11));
    assert_eq!(r.s.eng.lora.params_change(), Some(sf11), "the radio thread is to follow");
    // a channel outside the plan: the C6 refuses and says what is still in force
    r.h.lora_params(RadioParams { freq_khz: 910_525, ..sf11 }).unwrap();
    r.until("the refusal", 300, |r| params_events(r).len() == 3);
    assert_eq!(params_events(&r)[2], (Err(ParamsRefusal::Band), sf11));
    // a new session: the default again
    r.s.reset_c6(50);
    r.until("the link down", 6000, |r| !r.h.is_up());
    r.until("the link up again", 6000, |r| r.h.is_up());
    r.until("the new session's status", 600, |r| params_events(r).len() >= 4);
    assert_eq!(params_events(&r).last().unwrap(), &(Ok(()), RadioParams::DEFAULT));
}

/// The C6 says once per session, as its first body, that it knows parameters; the kernel attaches the slots only after the
/// link is up (#936).
#[test]
fn the_report_that_arrives_before_the_slots_are_attached_is_delivered_once_they_are() {
    use lichen_link::lora::RadioParams;
    let mut r = Rig::without_slots();
    r.until("the link up", 500, |r| r.h.is_up());
    r.run(300);
    r.attach();
    r.run(20);
    assert_eq!(params_events(&r), [(Ok(()), RadioParams::DEFAULT)]);
    assert!(
        r.events.iter().filter(|e| matches!(e, HostEvent::LoraParams { .. })).all(HostEvent::is_lora),
        "the kernel routes it to the radio service"
    );
    // the second session, slots in place: its report comes once, as before
    r.s.reset_c6(50);
    r.until("the link down", 6000, |r| !r.h.is_up());
    r.until("the link up again", 6000, |r| r.h.is_up());
    r.run(300);
    assert_eq!(params_events(&r).len(), 2);
}

#[test]
fn a_report_of_a_session_that_ended_before_the_slots_is_not_delivered() {
    let mut r = Rig::without_slots();
    r.until("the link up", 500, |r| r.h.is_up());
    r.run(300);
    r.s.reset_c6(8000);
    r.until("the link down", 6000, |r| !r.h.is_up());
    r.attach();
    r.run(20);
    assert_eq!(params_events(&r), [], "nothing of the session that ended");
    r.until("the link up again", 12_000, |r| r.h.is_up());
    r.run(300);
    assert_eq!(params_events(&r).len(), 1, "the new session's own");
}

#[test]
fn a_frame_dropped_because_the_radio_was_switched_off_never_leaves_and_the_off_still_does() {
    let mut r = listening();
    let sent = r.h.stats().lora_tx;
    r.h.lora_send(4, Prio::Message, b"queued").unwrap();
    r.h.lora_drop_tx();
    r.h.lora_radio(RadioMode::Off).unwrap();
    // a mode body waiting is not a frame: it stays
    r.h.lora_drop_tx();
    r.run(200);
    assert!(r.s.eng.lora.next_job().is_none());
    assert_eq!(r.s.eng.lora.mode(), RadioMode::Off);
    assert_eq!(r.h.stats().lora_tx, sent + 1, "the Off alone");
}

#[test]
fn a_receive_mode_still_waiting_when_the_radio_is_switched_off_never_leaves() {
    let mut r = Rig::up();
    r.run(50);
    let sent = r.h.stats().lora_tx;
    r.h.lora_radio(RadioMode::Rx).unwrap();
    r.h.lora_drop_tx();
    assert_eq!(r.h.lora_radio(RadioMode::Off), Ok(()), "the slot is free for the off");
    r.run(100);
    assert_eq!(r.s.eng.lora.mode(), RadioMode::Off);
    assert_eq!(r.h.stats().lora_tx, sent + 1, "the Off alone");
}

// ---- the band sweep (#954) ----

fn sweep(r: &mut Rig) -> Option<(lichen_link::lora::SweepEnd, Vec<u8>)> {
    r.h.lora_sweep_take().map(|s| (s.end, s.levels.to_vec()))
}

#[test]
fn the_device_says_once_per_session_that_it_knows_sweeps_and_a_measurement_crosses_the_link() {
    use lichen_link::lora::{SweepEnd, SweepPlan, SweepRefusal};
    let mut r = listening();
    assert_eq!(sweep(&mut r), Some((SweepEnd::Idle, vec![])));
    assert_eq!(sweep(&mut r), None, "once");
    r.h.lora_sweep(SweepPlan::BAND).unwrap();
    assert_eq!(r.h.lora_sweep(SweepPlan::BAND), Err(ReqError::Busy), "one request slot");
    r.run(50);
    let plan = r.s.eng.lora.sweep_start().expect("accepted: the radio thread has it");
    for i in 0..plan.count {
        r.s.eng.lora.sweep_level(i, 200 + i);
    }
    r.s.eng.lora.sweep_end(Ok(()), 90);
    r.run(50);
    assert_eq!(sweep(&mut r), Some((SweepEnd::Done, (200..224).collect())));
    // the C6 keeps the pace whatever the host does
    r.h.lora_sweep(SweepPlan::BAND).unwrap();
    r.run(50);
    assert_eq!(sweep(&mut r), Some((SweepEnd::Refused(SweepRefusal::TooSoon), vec![])));
    assert_eq!(r.h.stats().lora_bad, 0);
    // a report nobody took does not outlive its session
    r.h.lora_sweep(SweepPlan::BAND).unwrap();
    r.run(50);
    r.s.reset_c6(50);
    r.until("the link down", 6000, |r| !r.h.is_up());
    assert_eq!(sweep(&mut r), None);
    r.until("the link up again", 6000, |r| r.h.is_up());
    r.run(300);
    assert_eq!(sweep(&mut r), Some((SweepEnd::Idle, vec![])));
}

#[test]
fn the_word_on_sweeps_that_arrives_before_the_slots_is_kept_for_them() {
    let mut r = Rig::without_slots();
    r.until("the link up", 500, |r| r.h.is_up());
    r.run(300);
    assert_eq!(sweep(&mut r), None);
    r.attach();
    assert_eq!(sweep(&mut r), Some((lichen_link::lora::SweepEnd::Idle, vec![])));
    assert_eq!(params_events(&r).len(), 0, "the parameters' report is an event of the next pass");
    r.run(20);
    assert_eq!(params_events(&r).len(), 1);
}

#[test]
fn a_sweep_dropped_because_the_radio_was_switched_off_never_leaves_and_the_off_still_does() {
    use lichen_link::lora::SweepPlan;
    let mut r = listening();
    let sent = r.h.stats().lora_tx;
    r.h.lora_sweep(SweepPlan::BAND).unwrap();
    r.h.lora_drop_tx();
    assert_eq!(r.h.lora_radio(RadioMode::Off), Ok(()), "the slot is free for the off");
    r.run(200);
    assert!(r.s.eng.lora.sweep_start().is_none(), "the C6 never got it");
    assert_eq!(r.s.eng.lora.mode(), RadioMode::Off);
    assert_eq!(r.h.stats().lora_tx, sent + 1, "the Off alone");
}
