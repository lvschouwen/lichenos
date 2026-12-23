extern crate std;
use super::*;
use lichen_abi::manifest::cap;

const TX: u32 = cap::LORA;
/// The preset's capability (#936): sending does not retune.
const CONFIG: u32 = cap::LORA_CONFIG;

fn ready() -> LoraSvc {
    let mut s = LoraSvc::new();
    s.set_link(true);
    s.on_status(Info { state: RadioState::Ready, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 36_000 });
    s
}

fn send(s: &mut LoraSvc, pid: u32, prio: Prio, frame: &[u8]) -> Result<u16, isize> {
    let mut off = 0;
    loop {
        let end = frame.len().min(off + CHUNK);
        let r =
            s.handle(pid, TX, &Request::Tx { prio, total: frame.len() as u8, off: off as u8, part: &frame[off..end] })?;
        match r {
            Reply::TxMore => off = end,
            Reply::TxQueued { id } => return Ok(id),
            other => panic!("{other:?}"),
        }
    }
}

fn heard(s: &mut LoraSvc, pid: u32, after: u32) -> Option<(u32, u32, std::vec::Vec<u8>)> {
    let mut out = std::vec::Vec::new();
    let mut off = 0u8;
    loop {
        match s.handle(pid, 0, &Request::Rx { after, off }) {
            Err(e) if e == err::EAGAIN => return None,
            Err(e) => panic!("{e}"),
            Ok(Reply::Frame { seq: sq, lost: l, total, off: o, part, .. }) => {
                assert_eq!(usize::from(o), out.len());
                out.extend_from_slice(part);
                if out.len() == usize::from(total) {
                    return Some((sq, l, out));
                }
                off = out.len() as u8;
            }
            Ok(r) => panic!("{r:?}"),
        }
    }
}

#[test]
fn a_radio_that_goes_off_fails_what_was_queued_or_pending() {
    let mut s = ready();
    let queued = send(&mut s, 1, Prio::Message, &[1]).unwrap();
    let sent = send(&mut s, 1, Prio::Message, &[2]).unwrap();
    s.took_tx(sent);
    s.on_status(Info { state: RadioState::Off, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 0 });
    for id in [queued, sent] {
        assert_eq!(s.handle(1, 0, &Request::TxStatus { id }), Ok(Reply::TxStatus(TxState::Refused(Refusal::Off))));
    }
    assert!(s.peek_tx().is_none(), "nothing queued is sent once the radio is off");
}

#[test]
fn a_frame_in_one_part_is_queued_for_the_c6_with_its_priority_and_an_id() {
    let mut s = ready();
    let id = send(&mut s, 1, Prio::Message, &[1, 2, 3]).unwrap();
    let t = s.peek_tx().unwrap();
    assert_eq!((t.id, t.prio(), t.frame()), (id, Prio::Message, &[1, 2, 3][..]));
    assert_eq!(s.handle(1, 0, &Request::TxStatus { id }), Ok(Reply::TxStatus(TxState::Pending)));
    s.took_tx(id);
    assert!(s.peek_tx().is_none());
}

#[test]
fn a_255_byte_frame_crosses_in_two_parts_and_comes_out_whole() {
    let mut s = ready();
    let frame: std::vec::Vec<u8> = (0..255).map(|i| i as u8).collect();
    let id = send(&mut s, 1, Prio::Path, &frame).unwrap();
    assert_eq!(s.peek_tx().unwrap().frame(), &frame[..]);
    assert_ne!(id, 0);
    // and receiving one is the same in the other direction
    s.on_rx(-90, 8, &frame);
    assert_eq!(heard(&mut s, 2, 0), Some((1, 0, frame)));
}

#[test]
fn a_part_out_of_order_or_for_another_frame_drops_the_assembly() {
    let mut s = ready();
    let p = [0u8; 100];
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 255, off: 0, part: &p }), Ok(Reply::TxMore));
    // skipping ahead
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 255, off: 150, part: &p }), Err(err::EINVAL));
    // the assembly is gone: a continuation has nothing to continue
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 255, off: 100, part: &p }), Err(err::EINVAL));
    // a different total or priority mid-frame
    s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 255, off: 0, part: &p }).unwrap();
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Advert, total: 255, off: 100, part: &p }), Err(err::EINVAL));
    s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 255, off: 0, part: &p }).unwrap();
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 200, off: 100, part: &p }), Err(err::EINVAL));
    assert!(s.peek_tx().is_none(), "nothing half-built was queued");
    // a fresh part 0 restarts, even over a half frame
    s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 255, off: 0, part: &p }).unwrap();
    s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 5, off: 0, part: &p[..5] }).unwrap();
    assert!(s.peek_tx().is_some());
}

#[test]
fn two_connections_assemble_independently_and_a_dead_one_leaves_nothing() {
    let mut s = ready();
    let a = [1u8; 100];
    let b = [2u8; 100];
    s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 150, off: 0, part: &a }).unwrap();
    s.handle(2, TX, &Request::Tx { prio: Prio::Message, total: 150, off: 0, part: &b }).unwrap();
    s.handle(2, TX, &Request::Tx { prio: Prio::Message, total: 150, off: 100, part: &b[..50] }).unwrap();
    assert_eq!(s.peek_tx().unwrap().frame()[0], 2);
    s.release(1);
    assert_eq!(
        s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 150, off: 100, part: &a[..50] }),
        Err(err::EINVAL)
    );
}

#[test]
fn nobody_without_the_transmit_capability_sends_and_everybody_may_listen_and_ask() {
    let mut s = ready();
    for caps in [0, cap::NET | cap::SPAWN, cap::RADIO_TX] {
        assert_eq!(
            s.handle(1, caps, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[1] }),
            Err(err::EPERM)
        );
    }
    assert!(s.peek_tx().is_none());
    assert!(s.handle(1, 0, &Request::Info).is_ok());
    assert_eq!(s.handle(1, 0, &Request::Rx { after: 0, off: 0 }), Err(err::EAGAIN));
    assert_eq!(s.handle(1, 0, &Request::TxStatus { id: 1 }), Err(err::ENOENT));
}

#[test]
fn a_radio_that_is_not_ready_says_so_and_sends_nothing() {
    let mut s = LoraSvc::new();
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[1] }), Err(err::ENODEV));
    s.on_status(Info { state: RadioState::Fault, region_cap_pm: 0, window_s: 0, used_ms: 0, left_ms: 0 });
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[1] }), Err(err::EIO));
    s.on_status(Info { state: RadioState::Off, region_cap_pm: 0, window_s: 0, used_ms: 0, left_ms: 0 });
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[1] }), Err(err::ENODEV));
}

#[test]
fn the_transmit_queue_is_bounded_and_one_process_goes_out_by_priority_then_age() {
    let mut s = ready();
    let advert = send(&mut s, 1, Prio::Advert, &[1]).unwrap();
    let path = send(&mut s, 1, Prio::Path, &[2]).unwrap();
    send(&mut s, 2, Prio::Message, &[3]).unwrap();
    send(&mut s, 2, Prio::Message, &[4]).unwrap();
    assert_eq!(s.handle(3, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[9] }), Err(err::EBUSY));
    let mut order = std::vec::Vec::new();
    while let Some(t) = s.peek_tx() {
        let id = t.id;
        order.push(id);
        s.took_tx(id);
        s.on_done(id, 1_000);
    }
    assert!(order.iter().position(|&i| i == path) < order.iter().position(|&i| i == advert));
    assert!(send(&mut s, 1, Prio::Message, &[1]).is_ok(), "room again");
}

#[test]
fn one_process_holds_at_most_two_places_for_sending() {
    let mut s = ready();
    send(&mut s, 1, Prio::Message, &[1]).unwrap();
    let second = send(&mut s, 1, Prio::Message, &[2]).unwrap();
    assert_eq!(send(&mut s, 1, Prio::Message, &[3]), Err(err::EBUSY));
    assert!(send(&mut s, 2, Prio::Message, &[4]).is_ok(), "another app still gets a place");
    assert!(send(&mut s, 2, Prio::Message, &[5]).is_ok());
    // one of its own left the queue: it may send again
    s.took_tx(second);
    assert!(send(&mut s, 1, Prio::Message, &[3]).is_ok());
}

#[test]
fn processes_that_wait_take_turns_whatever_priority_they_ask_for() {
    let mut s = ready();
    send(&mut s, 1, Prio::Message, &[1]).unwrap();
    send(&mut s, 1, Prio::Message, &[1]).unwrap();
    send(&mut s, 2, Prio::Advert, &[2]).unwrap();
    send(&mut s, 2, Prio::Advert, &[2]).unwrap();
    let mut order = std::vec::Vec::new();
    for _ in 0..8 {
        let Some(t) = s.peek_tx() else { break };
        let (id, who) = (t.id, t.frame()[0]);
        s.took_tx(id);
        s.on_done(id, 1_000);
        order.push(who);
        // the greedy one fills its place again at once
        if who == 1 && order.len() < 4 {
            send(&mut s, 1, Prio::Message, &[1]).unwrap();
        }
    }
    assert_eq!(&order[..4], [1, 2, 1, 2]);
}

#[test]
fn the_c6s_answers_become_the_frames_status() {
    let mut s = ready();
    let (a, b, c) = (
        send(&mut s, 1, Prio::Message, &[1]).unwrap(),
        send(&mut s, 1, Prio::Message, &[2]).unwrap(),
        send(&mut s, 2, Prio::Message, &[3]).unwrap(),
    );
    s.on_ack(a, Ok(()));
    s.on_done(a, 211_456);
    s.on_ack(b, Err(Refusal::Airtime));
    let st = |s: &mut LoraSvc, pid, id| match s.handle(pid, 0, &Request::TxStatus { id }) {
        Ok(Reply::TxStatus(t)) => t,
        r => panic!("{r:?}"),
    };
    assert_eq!(st(&mut s, 1, a), TxState::Sent { airtime_us: 211_456 });
    assert_eq!(st(&mut s, 1, b), TxState::Refused(Refusal::Airtime));
    assert_eq!(st(&mut s, 2, c), TxState::Pending);
}

#[test]
fn losing_the_link_fails_what_was_waiting_and_what_was_in_flight() {
    let mut s = ready();
    let a = send(&mut s, 1, Prio::Message, &[1]).unwrap();
    let b = send(&mut s, 1, Prio::Message, &[2]).unwrap();
    s.took_tx(a); // a is with the C6, b still queued
    s.set_link(false);
    assert!(s.peek_tx().is_none());
    for id in [a, b] {
        assert_eq!(
            s.handle(1, 0, &Request::TxStatus { id }),
            Ok(Reply::TxStatus(TxState::Refused(Refusal::Off))),
            "{id}"
        );
    }
    assert_eq!(s.handle(1, 0, &Request::Info), Ok(Reply::Info(OFF)));
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[1] }), Err(err::ENODEV));
}

#[test]
fn an_app_hears_only_about_its_own_frames() {
    let mut s = ready();
    let id = send(&mut s, 1, Prio::Message, &[1]).unwrap();
    s.took_tx(id);
    s.on_done(id, 1000);
    assert_eq!(s.handle(2, TX, &Request::TxStatus { id }), Err(err::ENOENT));
    assert_eq!(s.handle(1, 0, &Request::TxStatus { id }), Ok(Reply::TxStatus(TxState::Sent { airtime_us: 1000 })));
}

#[test]
fn a_chatty_app_does_not_push_out_what_became_of_anothers_frame() {
    let mut s = ready();
    let mine = send(&mut s, 2, Prio::Message, &[1]).unwrap();
    s.took_tx(mine);
    for _ in 0..3 * STATUSES {
        let id = send(&mut s, 1, Prio::Message, &[1]).unwrap();
        s.took_tx(id);
    }
    assert_eq!(s.handle(2, 0, &Request::TxStatus { id: mine }), Ok(Reply::TxStatus(TxState::Pending)));
}

#[test]
fn old_frame_statuses_are_forgotten_oldest_first() {
    let mut s = ready();
    let first = send(&mut s, 1, Prio::Message, &[1]).unwrap();
    s.took_tx(first);
    for _ in 0..STATUSES {
        let id = send(&mut s, 1, Prio::Message, &[1]).unwrap();
        s.took_tx(id);
    }
    assert_eq!(s.handle(1, 0, &Request::TxStatus { id: first }), Err(err::ENOENT));
}

#[test]
fn readers_each_follow_their_own_sequence_number_and_see_the_loss() {
    let mut s = ready();
    for i in 0..(RXQ as u8 + 4) {
        assert!(s.on_rx(-80, 4, &[i, i]));
    }
    // seqs 1..=20 were heard, the ring keeps 5..=20: a reader at 0 lost 4
    let (seq, lost, data) = heard(&mut s, 1, 0).unwrap();
    assert_eq!((seq, lost, data), (5, 4, std::vec![4, 4]));
    // a reader that kept up sees the next, no loss
    let (seq, lost, _) = heard(&mut s, 2, 9).unwrap();
    assert_eq!((seq, lost), (10, 0));
    assert_eq!(heard(&mut s, 2, 20), None);
    assert!(!s.on_rx(0, 0, &[]));
    assert!(!s.on_rx(0, 0, &[0; 256]));
}

#[test]
fn a_part_offset_past_the_end_of_a_heard_frame_is_invalid() {
    let mut s = ready();
    s.on_rx(-80, 4, &[1, 2, 3]);
    assert_eq!(s.handle(1, 0, &Request::Rx { after: 0, off: 3 }), Err(err::EINVAL));
    assert!(matches!(s.handle(1, 0, &Request::Rx { after: 0, off: 2 }), Ok(Reply::Frame { part: [3], .. })));
}

// ---- the router's side (`Services::call`) ----

mod wire {
    extern crate std;
    use super::*;
    use lichen_abi::msg::{decode as dec, encode};
    use std::boxed::Box;

    fn conn(caps: u32) -> ConnInfo {
        ConnInfo { conn: 1, client: 1, pid: 5, badge: 0, caps }
    }

    /// One call; `Ok(Some(id))` for a queued frame, `Ok(None)` for any other reply.
    fn call(s: &mut LoraSvc, caps: u32, r: &Request<'_>) -> Result<Option<u16>, isize> {
        let mut b = [0u8; MSG_MAX];
        let n = encode(r, 1, &mut b).unwrap();
        match s.call(id::LORA, &conn(caps), &mut b, n, Moved::NONE, false) {
            SvcOut::Reply { len, .. } => match dec::<Reply>(&b[..len as usize]).unwrap().1.unwrap() {
                Reply::TxQueued { id } => Ok(Some(id)),
                _ => Ok(None),
            },
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => panic!("held"),
        }
    }

    fn tx(frame: &'static [u8]) -> Request<'static> {
        Request::Tx { prio: Prio::Message, total: frame.len() as u8, off: 0, part: frame }
    }

    #[test]
    fn sending_needs_the_capability_and_a_refused_send_queues_nothing() {
        let mut s = ready();
        for caps in [0, cap::NET | cap::SPAWN, cap::RADIO_TX] {
            assert_eq!(call(&mut s, caps, &tx(b"hi")), Err(err::EPERM), "caps {caps:#x}");
            assert!(s.peek_tx().is_none(), "nothing is queued for the radio");
        }
        assert!(matches!(call(&mut s, cap::LORA, &tx(b"hi")), Ok(Some(_))));
        assert_eq!(s.peek_tx().map(|t| t.frame().to_vec()), Some(b"hi".to_vec()));
    }

    #[test]
    fn info_rx_and_status_need_no_capability() {
        let mut s = ready();
        assert_eq!(call(&mut s, 0, &Request::Info), Ok(None));
        assert_eq!(call(&mut s, 0, &Request::Rx { after: 0, off: 0 }), Err(err::EAGAIN));
        assert_eq!(call(&mut s, 0, &Request::TxStatus { id: 1 }), Err(err::ENOENT));
    }

    #[test]
    fn calls_that_are_not_requests_are_refused() {
        let mut s = ready();
        let mut b = [0u8; MSG_MAX];
        let n = encode(&Request::Info, 1, &mut b).unwrap();
        let c = conn(cap::LORA);
        assert_eq!(s.call(id::LORA, &c, &mut b, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
        assert_eq!(s.call(id::LORA, &c, &mut b, MSG_MAX + 1, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
        assert_eq!(s.call(id::LORA, &c, &mut b, 0, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
    }

    fn conn_n(n: u8) -> ConnInfo {
        ConnInfo { conn: n, client: n, pid: 100 + u32::from(n), badge: 0, caps: cap::LORA }
    }

    fn ask_info(s: &mut LoraSvc, n: u8) {
        let mut b = [0u8; MSG_MAX];
        let len = encode(&Request::Info, 1, &mut b).unwrap();
        assert!(matches!(s.call(id::LORA, &conn_n(n), &mut b, len, Moved::NONE, false), SvcOut::Reply { .. }));
    }

    #[test]
    fn the_radio_receives_while_somebody_holds_the_service_and_not_after_the_last_left() {
        let mut s = ready();
        assert!(!s.wants_rx(), "nobody yet: off");
        ask_info(&mut s, 1);
        ask_info(&mut s, 2);
        assert!(s.wants_rx());
        s.closed(id::LORA, &conn_n(1));
        assert!(s.wants_rx(), "one is still there");
        s.closed(id::LORA, &conn_n(2));
        assert!(!s.wants_rx());
    }

    #[test]
    fn switching_the_radio_off_fails_what_had_not_left() {
        let mut s = ready();
        let id = call(&mut s, cap::LORA, &tx(b"x")).unwrap().unwrap();
        s.set_off(true);
        assert!(!s.wants_rx() && s.peek_tx().is_none());
        assert_eq!(s.handle(5, 0, &Request::TxStatus { id }), Ok(Reply::TxStatus(TxState::Refused(Refusal::Off))));
        s.set_off(false);
        assert!(s.wants_rx());
    }

    #[test]
    fn a_send_with_the_radio_off_is_refused_while_the_c6_still_reports_ready() {
        let mut s = ready();
        call(&mut s, cap::LORA, &tx(b"x")).unwrap();
        s.set_off(true);
        assert_eq!(call(&mut s, cap::LORA, &tx(b"y")), Err(err::ENODEV), "not EAGAIN: asking again does not help");
        assert!(s.peek_tx().is_none() && !s.wants_rx());
        assert!(matches!(s.handle(5, 0, &Request::Info), Ok(Reply::Info(i)) if i.state == RadioState::Off));
        // the C6's report of the mode, and one from before it: neither opens the radio
        s.on_status(Info { state: RadioState::Ready, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 1 });
        assert_eq!(call(&mut s, cap::LORA, &tx(b"y")), Err(err::ENODEV));
    }

    #[test]
    fn a_radio_switched_off_before_the_link_never_asks_to_receive() {
        let mut s = LoraSvc::new();
        s.set_off(true);
        ask_info(&mut s, 1);
        s.set_link(true);
        assert!(!s.wants_rx() && s.peek_tx().is_none());
        assert_eq!(call(&mut s, cap::LORA, &tx(b"x")), Err(err::ENODEV));
    }

    #[test]
    fn the_radio_reports_off_only_when_it_cannot_listen() {
        use lichen_abi::svc::system::RadioState as Shown;
        let mut s = LoraSvc::new();
        assert_eq!(s.radio(), (Shown::Off, 0), "no link");
        s.set_link(true);
        assert_eq!(s.radio().0, Shown::Idle, "may listen, nobody does");
        ask_info(&mut s, 1);
        s.on_status(Info { state: RadioState::Ready, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 1 });
        assert_eq!(s.radio().0, Shown::Rx);
        s.set_off(true);
        assert_eq!(s.radio().0, Shown::Off);
    }

    #[test]
    fn a_send_before_the_c6_answered_the_mode_is_asked_again_not_refused_for_good() {
        let mut s = LoraSvc::new();
        s.set_link(true);
        s.on_status(Info { state: RadioState::Off, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 0 });
        assert_eq!(call(&mut s, cap::LORA, &tx(b"x")), Err(err::EAGAIN), "the first request turns the radio on");
        s.on_status(Info { state: RadioState::Ready, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 1 });
        assert!(matches!(call(&mut s, cap::LORA, &tx(b"x")), Ok(Some(_))));
        // the C6 says the radio is off although receive is wanted (still off in the hardware): off, not "try again" for ever
        s.on_status(Info { state: RadioState::Fault, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 0 });
        assert_eq!(call(&mut s, cap::LORA, &tx(b"x")), Err(err::EIO));
    }

    #[test]
    fn a_closed_connection_drops_its_half_assembled_frame() {
        let mut s = ready();
        let part = Request::Tx { prio: Prio::Message, total: 255, off: 0, part: &[1; CHUNK] };
        assert_eq!(call(&mut s, cap::LORA, &part), Ok(None));
        s.closed(id::LORA, &conn(cap::LORA));
        // the rest of that frame now has nothing to continue
        let rest = Request::Tx { prio: Prio::Message, total: 255, off: CHUNK as u8, part: &[2; 55] };
        assert_eq!(call(&mut s, cap::LORA, &rest), Err(err::EINVAL));
        assert!(s.peek_tx().is_none());
    }

    /// Arbitrary bytes and lengths, with every capability: no panic, and nothing queued unless a whole valid frame came in.
    #[test]
    fn arbitrary_requests_never_panic_and_never_overrun() {
        let mut s = ready();
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for i in 0..30_000u32 {
            let mut b = [0u8; MSG_MAX];
            // start from a valid header and body of a random request so the decoder is reached, then flip bytes
            let req = match next() % 4 {
                0 => Request::Info,
                1 => Request::Rx { after: next() as u32, off: next() as u8 },
                2 => Request::TxStatus { id: next() as u16 },
                _ => Request::Tx { prio: Prio::Path, total: 255, off: (next() % 56) as u8, part: &[3; 100] },
            };
            let n = encode(&req, i, &mut b).unwrap_or(0);
            for _ in 0..(next() % 4) {
                let at = (next() as usize) % MSG_MAX;
                b[at] = next() as u8;
            }
            let len = if next() % 3 == 0 { (next() as usize) % (MSG_MAX + 8) } else { n };
            let _ = s.call(id::LORA, &conn(u32::MAX), &mut b, len, Moved::NONE, false);
            if let Some(t) = s.peek_tx() {
                let id = t.id;
                assert!(!t.frame().is_empty());
                s.took_tx(id);
            }
        }
    }

    /// The kernel takes the service's memory as a zeroed PSRAM block and uses it as it is: an all-zero value must be a fresh one.
    #[test]
    fn an_all_zero_service_is_a_fresh_one() {
        let mut zeroed: Box<LoraSvc> = unsafe { Box::new(core::mem::MaybeUninit::<LoraSvc>::zeroed().assume_init()) };
        let mut fresh: Box<LoraSvc> = Box::default();
        for s in [&mut zeroed, &mut fresh] {
            s.set_link(true);
            s.on_status(Info {
                state: RadioState::Ready,
                region_cap_pm: 100,
                window_s: 3600,
                used_ms: 0,
                left_ms: 36_000,
            });
            assert!(s.on_rx(-90, 4, &[9, 9, 9]));
        }
        for s in [&mut zeroed, &mut fresh] {
            assert_eq!(call(s, cap::LORA, &tx(b"abc")), Ok(Some(1)), "ids start at 1 from either");
            assert_eq!(heard(s, 1, 0), Some((1, 0, std::vec![9, 9, 9])));
            assert_eq!(
                s.peek_tx().map(|t| (t.id, t.prio(), t.frame().to_vec())),
                Some((1, Prio::Message, b"abc".to_vec()))
            );
            assert_eq!(s.handle(conn(0).pid, 0, &Request::TxStatus { id: 1 }), Ok(Reply::TxStatus(TxState::Pending)));
        }
    }

    /// The size of the PSRAM block the kernel takes for it.
    #[test]
    fn the_service_fits_a_small_psram_block() {
        let n = core::mem::size_of::<LoraSvc>();
        std::println!("lorasvc: {n} bytes");
        assert!(n <= 16384, "{n}");
    }
}

// ---- the radio parameters (#936) ----

const DEFAULT: Params = Params { freq_khz: 869_618, bw_hz: 62_500, sf: 7, cr: 5, tx_dbm: 22 };
const SF11: Params = Params { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: 14 };

fn info(s: &mut LoraSvc) -> ParamsInfo {
    match s.handle(1, 0, &Request::GetParams) {
        Ok(Reply::Params(i)) => i,
        other => panic!("{other:?}"),
    }
}

#[test]
fn nothing_is_known_until_the_c6_says_it_knows_parameters_and_then_asking_is_allowed() {
    let mut s = ready();
    assert_eq!(
        info(&mut s),
        ParamsInfo { known: false, pending: false, last: ParamsLast::None, params: Params::default() }
    );
    assert_eq!(
        s.handle(1, CONFIG, &Request::SetParams(SF11)),
        Err(err::EAGAIN),
        "an older C6 never reports: not yet, not ever"
    );
    // the C6's report at the start of the session
    assert_eq!(s.on_params(Ok(()), DEFAULT), ParamsOutcome::Report);
    assert_eq!(info(&mut s), ParamsInfo { known: true, pending: false, last: ParamsLast::None, params: DEFAULT });
    assert_eq!(s.params_known(), Some(DEFAULT));
}

#[test]
fn choosing_a_preset_needs_the_capability_and_the_link_and_one_request_at_a_time() {
    let mut s = LoraSvc::new();
    assert_eq!(s.handle(1, CONFIG, &Request::SetParams(SF11)), Err(err::ENODEV), "no link");
    let mut s = ready();
    s.on_params(Ok(()), DEFAULT);
    assert_eq!(s.handle(1, 0, &Request::SetParams(SF11)), Err(err::EPERM), "the preset is what the badge transmits");
    assert_eq!(s.handle(1, TX, &Request::SetParams(SF11)), Err(err::EPERM), "sending is not retuning");
    assert_eq!(s.handle(1, CONFIG, &Request::SetParams(SF11)), Ok(Reply::ParamsQueued));
    assert_eq!(s.handle(2, CONFIG, &Request::SetParams(DEFAULT)), Err(err::EBUSY), "one is out");
    assert!(info(&mut s).pending);
}

#[test]
fn the_driver_sends_the_request_once_and_the_c6s_answer_ends_it() {
    let mut s = ready();
    s.on_params(Ok(()), DEFAULT);
    s.handle(1, CONFIG, &Request::SetParams(SF11)).unwrap();
    assert_eq!(s.peek_params(), Some(SF11));
    s.took_params();
    assert_eq!(s.peek_params(), None, "sent once");
    assert!(info(&mut s).pending, "pending until the C6 answers");
    assert_eq!(s.on_params(Ok(()), SF11), ParamsOutcome::App(Ok(())), "taken: the caller saves it");
    assert_eq!(info(&mut s), ParamsInfo { known: true, pending: false, last: ParamsLast::Taken, params: SF11 });
    // a refusal leaves the old ones in force and names why
    s.handle(1, CONFIG, &Request::SetParams(DEFAULT)).unwrap();
    s.took_params();
    assert_eq!(s.on_params(Err(ParamsRefusal::Busy), SF11), ParamsOutcome::App(Err(ParamsRefusal::Busy)));
    assert_eq!(
        info(&mut s),
        ParamsInfo { known: true, pending: false, last: ParamsLast::Refused(ParamsRefusal::Busy), params: SF11 }
    );
}

#[test]
fn a_request_the_driver_cannot_send_or_a_link_that_goes_down_ends_refused() {
    let mut s = ready();
    s.on_params(Ok(()), DEFAULT);
    s.handle(1, CONFIG, &Request::SetParams(Params { freq_khz: 910_525, ..DEFAULT })).unwrap();
    s.refuse_params(ParamsRefusal::Band);
    assert_eq!(info(&mut s).last, ParamsLast::Refused(ParamsRefusal::Band));
    s.handle(1, CONFIG, &Request::SetParams(SF11)).unwrap();
    s.took_params();
    s.set_link(false);
    let i = info(&mut s);
    assert_eq!((i.known, i.pending, i.last), (false, false, ParamsLast::Refused(ParamsRefusal::Lost)));
    assert_eq!(s.params_known(), None, "the next session starts at the C6's default again");
}

// ---- the saved preset at the start of a session (#936) ----

/// A service that someone holds, with the link up and a session started at `t` with `saved`.
fn started(saved: Option<Params>, t: u32) -> LoraSvc {
    let mut s = LoraSvc::new();
    s.set_link(true);
    s.on_status(Info { state: RadioState::Ready, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 36_000 });
    s.session_started(t, saved);
    // somebody holds the service: the radio is wanted
    s.handle(1, 0, &Request::Info).unwrap();
    s.hold(0);
    s
}

#[test]
fn the_saved_preset_is_sent_after_the_c6_reports_and_only_then_does_the_radio_listen() {
    let mut s = started(Some(SF11), 1_000);
    assert!(!s.wants_rx(), "kept from listening while the saved preset is not applied");
    assert_eq!(s.handle(1, 0, &Request::TxStatus { id: 1 }), Err(err::ENOENT));
    assert_eq!(s.peek_params(), None, "the C6 has not said it knows parameters yet");
    // the session's own report: default in force, not what was saved
    assert_eq!(s.on_params(Ok(()), DEFAULT), ParamsOutcome::Report);
    assert!(!s.wants_rx());
    assert_eq!(s.peek_params(), Some(SF11), "now the saved preset goes");
    s.took_params();
    assert_eq!(s.peek_params(), None, "once");
    assert!(!s.wants_rx(), "still waiting for the answer");
    assert_eq!(s.on_params(Ok(()), SF11), ParamsOutcome::Boot(Ok(())));
    assert!(s.wants_rx(), "applied: now the radio listens");
    assert_eq!(info(&mut s).last, ParamsLast::None, "the app's own last answer is untouched");
}

#[test]
fn a_c6_that_never_reports_keeps_the_default_and_the_radio_listens_after_the_deadline() {
    let mut s = started(Some(SF11), 1_000);
    assert!(!s.tick(1_000 + BOOT_WAIT_MS - 1) && !s.wants_rx());
    assert!(s.tick(1_000 + BOOT_WAIT_MS), "the glue is told it gave up");
    assert!(s.wants_rx());
    assert_eq!(s.peek_params(), None, "nothing is sent to a device that never said it knows parameters");
    assert!(!s.tick(1_000 + BOOT_WAIT_MS + 1), "said once");
}

#[test]
fn a_saved_preset_the_c6_refuses_leaves_the_default_and_the_radio_listens() {
    let mut s = started(Some(SF11), 0);
    s.on_params(Ok(()), DEFAULT);
    s.took_params();
    assert_eq!(s.on_params(Err(ParamsRefusal::Band), DEFAULT), ParamsOutcome::Boot(Err(ParamsRefusal::Band)));
    assert!(s.wants_rx());
    assert_eq!(s.params_known(), Some(DEFAULT));
}

#[test]
fn nothing_saved_or_the_saved_one_already_in_force_means_no_wait() {
    let s = started(None, 0);
    assert!(s.wants_rx(), "nothing saved: the radio listens at once");
    let mut s = started(Some(DEFAULT), 0);
    assert!(!s.wants_rx(), "until the C6 has reported what it runs");
    s.on_params(Ok(()), DEFAULT);
    assert!(s.wants_rx() && s.peek_params().is_none(), "it already runs the saved preset: nothing to send");
}

#[test]
fn an_app_cannot_ask_for_a_preset_while_the_saved_one_is_being_applied() {
    let mut s = started(Some(SF11), 0);
    s.on_params(Ok(()), DEFAULT);
    assert_eq!(s.handle(1, CONFIG, &Request::SetParams(DEFAULT)), Err(err::EBUSY));
    s.took_params();
    assert_eq!(s.handle(1, CONFIG, &Request::SetParams(DEFAULT)), Err(err::EBUSY));
    s.on_params(Ok(()), SF11);
    assert_eq!(s.handle(1, CONFIG, &Request::SetParams(DEFAULT)), Ok(Reply::ParamsQueued), "after: allowed");
    s.took_params();
    // the app's answer is handed out for saving exactly once
    assert_eq!(s.on_params(Ok(()), DEFAULT), ParamsOutcome::App(Ok(())));
    assert_eq!(s.on_params(Ok(()), DEFAULT), ParamsOutcome::Report, "a repeat is nobody's request");
}

#[test]
fn a_transmit_during_the_wait_is_again_not_gone_and_the_link_down_ends_the_wait() {
    let mut s = started(Some(SF11), 0);
    s.set_link(false);
    s.set_link(true);
    s.on_status(Info { state: RadioState::Off, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 0 });
    // no session started yet after the link came back: nothing is held
    assert!(s.wants_rx());
    let mut s = started(Some(SF11), 0);
    s.on_status(Info { state: RadioState::Off, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 0 });
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[1] }), Err(err::EAGAIN));
}

/// An app's request for `p`, sent and taken by the C6.
fn take(s: &mut LoraSvc, p: Params) {
    s.handle(1, CONFIG, &Request::SetParams(p)).unwrap();
    s.took_params();
    s.on_params(Ok(()), p);
}

#[test]
fn presets_asked_one_after_another_are_written_at_a_bounded_rate_and_the_last_one_is_kept() {
    let mut s = ready();
    s.on_params(Ok(()), DEFAULT);
    assert_eq!(s.save_due(0), None, "a report is nothing to save");
    take(&mut s, SF11);
    assert_eq!(s.save_due(500), Some(SF11), "the first goes at once");
    take(&mut s, DEFAULT);
    take(&mut s, SF11);
    let other = Params { sf: 9, ..SF11 };
    take(&mut s, other);
    assert_eq!(s.save_due(600), None);
    assert_eq!(s.save_due(10_499), None);
    assert_eq!(s.save_due(10_500), Some(other), "one write, the last asked for");
    assert_eq!(s.save_due(60_000), None, "once");
}

#[test]
fn a_taken_preset_not_yet_written_outlives_the_link_and_beats_the_stored_one() {
    let mut s = ready();
    s.on_params(Ok(()), DEFAULT);
    take(&mut s, DEFAULT);
    assert_eq!(s.save_due(0), Some(DEFAULT));
    take(&mut s, SF11);
    s.set_link(false);
    s.set_link(true);
    // the store still holds the default: the newer one is what this session applies
    s.session_started(1000, None);
    s.on_params(Ok(()), DEFAULT);
    assert_eq!(s.peek_params(), Some(SF11));
    assert_eq!(s.save_due(10_000), Some(SF11));
}

/// A later session's report can be dispatched before the kernel has seen the link return (#936).
#[test]
fn a_report_that_comes_before_the_session_is_started_still_gets_the_saved_preset_applied() {
    let mut s = ready();
    s.set_link(false);
    assert_eq!(s.on_params(Ok(()), DEFAULT), ParamsOutcome::Report);
    s.set_link(true);
    s.session_started(1_000, Some(SF11));
    assert_eq!(s.peek_params(), Some(SF11));
    s.took_params();
    assert_eq!(s.on_params(Ok(()), SF11), ParamsOutcome::Boot(Ok(())));
}

// ---- the band sweep (#954) ----

const SWEEP: u32 = cap::LORA_SWEEP;

fn sweep_info(s: &mut LoraSvc) -> (bool, bool, SweepLast, u32, u16, std::vec::Vec<u8>) {
    match s.handle(9, 0, &Request::GetSweep) {
        Ok(Reply::Sweep(i)) => (i.known, i.pending, i.last, i.seq, i.wait_ms, i.levels.to_vec()),
        other => panic!("{other:?}"),
    }
}

fn measured(levels: &[u8]) -> Option<Result<Measured<'_>, SweepRefusal>> {
    Some(Ok(Measured { took_ms: 96, start_khz: 869_410, step_khz: 10, levels }))
}

/// A listening radio whose C6 knows sweeps, at `t`.
fn sweeper(t: u32) -> LoraSvc {
    let mut s = ready();
    s.tick(t);
    s.on_sweep(None, 0);
    s
}

#[test]
fn a_c6_that_never_said_it_knows_sweeps_is_never_sent_one() {
    let mut s = ready();
    for t in 0..100 {
        s.tick(t * 100);
        assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::EAGAIN));
        assert!(!s.wants_sweep());
    }
    // the app tells it apart from a radio still starting: ready, and still not known
    assert_eq!(s.info.state, RadioState::Ready);
    assert_eq!(sweep_info(&mut s), (false, false, SweepLast::None, 0, 0, std::vec![]));
}

#[test]
fn a_sweep_is_sent_once_and_its_measurement_is_for_every_app() {
    let mut s = sweeper(1_000);
    assert_eq!(s.handle(1, cap::ALL & !SWEEP, &Request::Sweep), Err(err::EPERM), "its own capability");
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Ok(Reply::SweepQueued));
    assert_eq!(s.handle(2, SWEEP, &Request::Sweep), Ok(Reply::SweepQueued), "a second app shares it");
    assert!(s.wants_sweep());
    s.took_sweep();
    assert!(!s.wants_sweep());
    assert_eq!(s.handle(2, SWEEP, &Request::Sweep), Ok(Reply::SweepQueued));
    assert!(!s.wants_sweep(), "still one");
    assert!(sweep_info(&mut s).1);
    s.on_sweep(measured(&[230, 231, 200]), 9_900);
    assert_eq!(sweep_info(&mut s), (true, false, SweepLast::Done, 1, 9_900, std::vec![230, 231, 200]));
}

#[test]
fn asking_too_often_reaches_the_c6_once_per_interval_whoever_asks() {
    let mut s = sweeper(0);
    let mut sent = 0;
    for t in (0..60_000).step_by(10) {
        s.tick(t);
        for pid in 1..=3 {
            let _ = s.handle(pid, SWEEP, &Request::Sweep);
        }
        if s.wants_sweep() {
            s.took_sweep();
            s.on_sweep(measured(&[1]), 10_000);
            sent += 1;
        }
    }
    assert_eq!(sent, 6);
    // the C6's refusal sets the pace as well, and leaves the measurement
    s.tick(60_000);
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Ok(Reply::SweepQueued));
    s.took_sweep();
    s.on_sweep(Some(Err(SweepRefusal::TooSoon)), 4_000);
    s.tick(61_000);
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::EBUSY));
    let refused = SweepLast::Refused(SweepRefusal::TooSoon);
    assert_eq!(sweep_info(&mut s), (true, false, refused, 6, 3_000, std::vec![1]));
}

#[test]
fn a_radio_that_is_off_starting_or_faulty_says_which() {
    let mut s = LoraSvc::new();
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::ENODEV), "no link");
    let mut s = sweeper(0);
    s.info.state = RadioState::Off;
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::ENODEV));
    s.awaiting = true;
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::EAGAIN));
    s.info.state = RadioState::Fault;
    assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::EIO));
}

#[test]
fn every_request_ends_when_the_radio_goes_the_link_drops_or_the_c6_is_silent() {
    let off = Info { state: RadioState::Off, region_cap_pm: 100, window_s: 3600, used_ms: 0, left_ms: 0 };
    let asked = |sent: bool| {
        let mut s = sweeper(5_000);
        s.handle(1, SWEEP, &Request::Sweep).unwrap();
        if sent {
            s.took_sweep();
        }
        s
    };
    let ended = |s: &mut LoraSvc, why| {
        let i = sweep_info(s);
        assert_eq!((i.1, i.2, i.3), (false, SweepLast::Refused(why), 0));
        assert!(!s.wants_sweep());
    };
    // not sent yet: ended here; sent: the C6 says how it ended
    let mut s = asked(false);
    s.on_status(off);
    ended(&mut s, SweepRefusal::Off);
    let mut s = asked(true);
    s.on_status(off);
    assert!(sweep_info(&mut s).1);
    s.on_sweep(Some(Err(SweepRefusal::Off)), 10_000);
    ended(&mut s, SweepRefusal::Off);
    for sent in [false, true] {
        let mut s = asked(sent);
        s.set_link(false);
        ended(&mut s, SweepRefusal::Lost);
        assert!(!sweep_info(&mut s).0, "the next C6 has to say so itself");
        let mut s = asked(sent);
        s.tick(5_000 + SWEEP_WAIT_MS - 1);
        assert!(sweep_info(&mut s).1);
        s.tick(5_000 + SWEEP_WAIT_MS);
        ended(&mut s, SweepRefusal::Lost);
    }
}

#[test]
fn switching_the_radio_off_ends_a_sweep_at_once_whether_it_was_sent_or_not() {
    for sent in [false, true] {
        let mut s = sweeper(5_000);
        s.handle(1, SWEEP, &Request::Sweep).unwrap();
        if sent {
            s.took_sweep();
        }
        s.set_off(true);
        let (_, pending, last, ..) = sweep_info(&mut s);
        assert_eq!((pending, last), (false, SweepLast::Refused(SweepRefusal::Off)), "sent: {sent}");
        assert!(!s.wants_sweep());
        assert_eq!(s.handle(1, SWEEP, &Request::Sweep), Err(err::ENODEV));
    }
}

// ---- airtime per app (#974) ----

const LONG: [u8; 255] = [7; 255];

/// A badge whose C6 keeps its own hour, as the real one does: it is what the service is judged by.
struct Air {
    s: LoraSvc,
    meter: lichen_link::airtime::Meter,
    now_ms: u64,
}

impl Air {
    /// A C6 that has been up for long: nothing used.
    fn new() -> Air {
        let meter = lichen_link::airtime::Meter::new(Default::default());
        let mut a = Air { s: ready(), meter, now_ms: 0 };
        a.report();
        a
    }

    fn report(&mut self) {
        let m = self.meter.status(lichen_link::lora::RadioState::Ready, self.now_ms).mesh;
        self.s.set_clock(self.now_ms as u32);
        self.s.on_status(Info {
            state: RadioState::Ready,
            region_cap_pm: 100,
            window_s: 3600,
            used_ms: m.used_ms,
            left_ms: m.left_ms,
        });
    }

    fn minutes(&mut self, n: u64) {
        self.now_ms += n * 60_000;
        self.report();
    }

    fn app(&mut self, conn: u8, pid: u32, name: &str) {
        self.s.sender(conn, pid, Some(name));
    }

    /// One frame of `pid`: whether it went on air. The C6 must never have to refuse one the kernel let through.
    fn send(&mut self, pid: u32, frame: &[u8]) -> bool {
        let id = send(&mut self.s, pid, Prio::Message, frame).unwrap();
        let Some(t) = self.s.peek_tx().map(|t| (t.id, t.frame().len())) else {
            let refused = TxState::Refused(Refusal::Airtime);
            assert_eq!(self.s.handle(pid, 0, &Request::TxStatus { id }), Ok(Reply::TxStatus(refused)));
            return false;
        };
        assert_eq!(t.0, id);
        self.s.took_tx(id);
        let p =
            self.s.params_known().map_or(lichen_link::lora::RadioParams::DEFAULT, |p| lichen_link::lora::RadioParams {
                freq_khz: p.freq_khz,
                bw_hz: p.bw_hz,
                sf: p.sf,
                cr: p.cr,
                tx_dbm: p.tx_dbm,
            });
        let cost = lichen_link::airtime::frame_airtime_us(t.1, &p.airtime());
        self.meter
            .try_spend(lichen_link::lora::Class::Mesh, cost, self.now_ms)
            .expect("the C6 is never asked too much");
        self.s.on_done(id, cost);
        self.report();
        true
    }

    /// Sends as fast as it may; the frames that went.
    fn flood(&mut self, pid: u32) -> u32 {
        let mut n = 0;
        while self.send(pid, &LONG) {
            n += 1;
            assert!(n < 100);
        }
        n
    }

    fn budget(&mut self, pid: u32, len: u8) -> Budget {
        match self.s.handle(pid, TX, &Request::Budget { len }) {
            Ok(Reply::Budget(b)) => b,
            r => panic!("{r:?}"),
        }
    }
}

/// A 255 byte frame at the default preset, ms.
const LONG_MS: u32 = 816;

#[test]
fn an_app_alone_has_three_quarters_and_the_rest_is_there_for_one_that_starts_later() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    let sent = a.flood(10);
    assert!((26_000..=27_000).contains(&(sent * LONG_MS)), "{sent}");
    a.app(2, 20, "meshcore");
    // the C6 counts whole milliseconds
    assert!((8_999..=9_000).contains(&a.budget(20, 255).share_ms));
    assert!(a.flood(20) * LONG_MS >= 8_000);
}

#[test]
fn meshcores_busy_hour_goes_through_while_another_app_sends_all_it_may() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    a.app(2, 20, "meshcore");
    let mut through = 0;
    for _ in 0..30 {
        a.flood(10);
        // a message of up to 27 characters, and the acknowledgement of one
        through += u32::from(a.send(20, &[1; 38])) + u32::from(a.send(20, &[1; 6]));
        a.minutes(2);
    }
    assert_eq!(through, 60);
}

#[test]
fn three_apps_one_of_them_sending_all_the_time_leave_each_running_one_its_share() {
    let mut a = Air::new();
    for (conn, name) in [(1, "greedy"), (2, "one"), (3, "two")] {
        a.app(conn, u32::from(conn), name);
    }
    a.flood(1);
    assert!(a.flood(2) * LONG_MS >= 8_000);
    assert!(a.flood(3) * LONG_MS >= 8_000);
}

#[test]
fn a_restart_and_a_second_start_find_the_account_as_it_was() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    a.flood(10);
    a.s.release(10);
    a.s.drop_hold(1);
    a.app(1, 0x110, "greedy");
    assert!(!a.send(0x110, &LONG), "no fresh account");
    // an hour after it sent, it has its part again
    a.minutes(61);
    assert!(a.send(0x110, &LONG));
}

#[test]
fn more_names_than_accounts_forget_the_smallest_user_and_not_the_greedy_one() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    a.flood(10);
    for n in 0..budget::ACCOUNTS as u32 + 2 {
        let name = std::format!("small{n}");
        a.app(2, 100 + n, &name);
        assert!(a.send(100 + n, &[1; 10]), "{n}");
    }
    a.s.drop_hold(2);
    assert!(a.budget(10, 255).used_ms >= 26_000);
}

#[test]
fn a_frame_that_never_left_or_that_the_c6_refused_costs_nothing() {
    let mut a = Air::new();
    a.app(1, 10, "app");
    let queued = send(&mut a.s, 10, Prio::Message, &LONG).unwrap();
    send(&mut a.s, 10, Prio::Message, &LONG).unwrap();
    assert!((1_600..1_700).contains(&a.budget(10, 1).used_ms));
    a.s.took_tx(queued);
    a.s.on_ack(queued, Err(Refusal::Busy));
    assert!((800..850).contains(&a.budget(10, 1).used_ms));
    // the other one is still in the queue when the radio goes off
    a.s.set_off(true);
    a.s.set_off(false);
    a.report();
    assert_eq!(a.budget(10, 1).used_ms, 0);
}

#[test]
fn the_c6_has_at_most_two_frames_and_the_second_app_is_next() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    a.app(2, 20, "meshcore");
    let first = send(&mut a.s, 10, Prio::Message, &[1]).unwrap();
    let second = send(&mut a.s, 10, Prio::Message, &[1]).unwrap();
    a.s.took_tx(first);
    a.s.took_tx(second);
    send(&mut a.s, 10, Prio::Message, &[1]).unwrap();
    let mine = send(&mut a.s, 20, Prio::Advert, &[2]).unwrap();
    assert!(a.s.peek_tx().is_none(), "the C6's queue is full: nothing more goes to be refused");
    a.s.on_done(first, 30_000);
    assert_eq!(a.s.peek_tx().map(|t| t.id), Some(mine));
}

#[test]
fn a_new_preset_in_the_middle_of_the_hour_keeps_what_was_used() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    a.app(2, 20, "meshcore");
    for _ in 0..10 {
        assert!(a.send(10, &LONG));
    }
    let before = a.budget(10, 255);
    let slow = Params { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: 22 };
    a.s.on_params(Ok(()), slow);
    let after = a.budget(10, 255);
    // time, whatever the preset: the same share and the same use, and a frame costs more of it
    assert_eq!((after.share_ms, after.used_ms), (before.share_ms, before.used_ms));
    let sent = a.flood(10);
    assert!((7..=9).contains(&sent), "{sent} frames of about 2.2 s");
    assert!(a.flood(20) >= 3);
}

#[test]
fn right_after_a_reset_of_the_c6_the_share_is_of_what_it_has_earned() {
    let mut a = Air::new();
    a.meter = lichen_link::airtime::Meter::after_reset(Default::default());
    a.app(1, 10, "greedy");
    a.app(2, 20, "meshcore");
    a.report();
    assert!(!a.send(10, &[1; 20]), "nothing earned, nothing sent");
    a.minutes(5);
    let sent = a.flood(10);
    assert!(sent >= 1, "three of the 3 s earned");
    assert!(a.send(20, &[1; 20]), "and a quarter is the other's");
}

#[test]
fn an_app_is_told_how_long_to_wait() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    assert_eq!(a.budget(10, 255).wait_s, 0);
    a.flood(10);
    let b = a.budget(10, 255);
    // the charge leaves when the last millisecond of its minute is an hour old
    assert!((3_600..=3_660).contains(&b.wait_s), "{b:?}");
    a.minutes(u64::from(b.wait_s) / 60 + 1);
    assert!(a.send(10, &LONG));
}

#[test]
fn info_says_what_an_app_that_may_send_has_left_and_others_the_badges() {
    let mut a = Air::new();
    a.app(1, 10, "greedy");
    let left = |a: &mut Air, pid, caps| match a.s.handle(pid, caps, &Request::Info) {
        Ok(Reply::Info(i)) => i.left_ms,
        r => panic!("{r:?}"),
    };
    assert_eq!(left(&mut a, 10, TX), 27_000);
    assert_eq!(left(&mut a, 10, 0), 36_000);
}

#[test]
fn an_id_that_comes_round_again_means_the_new_frame() {
    let mut s = ready();
    let old = send(&mut s, 10, Prio::Message, &[1]).unwrap();
    s.took_tx(old);
    s.on_done(old, 30_000);
    s.next_id = old;
    let new = send(&mut s, 10, Prio::Message, &[2]).unwrap();
    assert_eq!(new, old);
    let pending = Ok(Reply::TxStatus(TxState::Pending));
    assert_eq!(s.handle(10, 0, &Request::TxStatus { id: new }), pending);
    s.took_tx(new);
    s.on_done(new, 40_000);
    let sent = Ok(Reply::TxStatus(TxState::Sent { airtime_us: 40_000 }));
    assert_eq!(s.handle(10, 0, &Request::TxStatus { id: new }), sent);
}

#[test]
fn an_app_that_came_and_went_does_not_cost_the_one_that_was_there_its_share() {
    let mut a = Air::new();
    a.app(1, 10, "meshcore");
    a.app(2, 20, "first");
    a.flood(20);
    a.s.release(20);
    a.s.drop_hold(2);
    a.app(2, 30, "second");
    a.flood(30);
    assert!(a.flood(10) * LONG_MS >= 8_000);
}

#[test]
fn each_app_has_its_own_account_whatever_its_name_hashes_to() {
    let mut a = Air::new();
    // the same 32-bit FNV-1a
    a.app(1, 10, "a1039599");
    a.app(2, 20, "a1222382");
    a.flood(10);
    assert_eq!(a.budget(20, 255).used_ms, 0);
    assert!(a.send(20, &LONG));
}

#[test]
fn frames_the_c6_never_answers_for_do_not_stop_the_sending() {
    let mut s = ready();
    s.tick(1_000);
    let first = send(&mut s, 10, Prio::Message, &[1]).unwrap();
    let second = send(&mut s, 10, Prio::Message, &[2]).unwrap();
    s.took_tx(first);
    s.took_tx(second);
    let third = send(&mut s, 10, Prio::Message, &[3]).unwrap();
    // two of the longest frames at the default preset, and a sweep, are well inside the wait
    s.tick(5_000);
    assert!(s.peek_tx().is_none());
    s.tick(20_000);
    assert_eq!(s.peek_tx().map(|t| t.id), Some(third));
    let failed = Ok(Reply::TxStatus(TxState::Refused(Refusal::Failed)));
    assert_eq!(s.handle(10, 0, &Request::TxStatus { id: first }), failed);
    // it may have gone on air: the charge stays
    let Ok(Reply::Budget(b)) = s.handle(10, TX, &Request::Budget { len: 1 }) else { panic!() };
    assert!(b.used_ms > 100, "{b:?}");
}

#[test]
fn a_refusal_gives_the_charge_back_in_the_minute_it_was_booked() {
    let mut a = Air::new();
    a.app(1, 10, "app");
    a.now_ms = 59_000;
    a.report();
    let id = send(&mut a.s, 10, Prio::Message, &LONG).unwrap();
    a.s.took_tx(id);
    a.now_ms = 61_000;
    a.report();
    a.s.on_ack(id, Err(Refusal::Busy));
    assert_eq!(a.budget(10, 1).used_ms, 0);
}
