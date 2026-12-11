extern crate std;
use super::*;
use lichen_abi::manifest::cap;

const TX: u32 = cap::LORA;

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
fn a_frame_in_one_part_is_queued_for_the_c6_with_its_priority_and_an_id() {
    let mut s = ready();
    let id = send(&mut s, 1, Prio::Message, &[1, 2, 3]).unwrap();
    let t = s.peek_tx().unwrap();
    assert_eq!((t.id, t.prio, t.frame()), (id, Prio::Message, &[1, 2, 3][..]));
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
fn the_transmit_queue_is_bounded_and_goes_out_by_priority_then_age() {
    let mut s = ready();
    let ids: std::vec::Vec<u16> = [Prio::Advert, Prio::Message, Prio::Path, Prio::Message]
        .iter()
        .map(|p| send(&mut s, 1, *p, &[*p as u8]).unwrap())
        .collect();
    assert_eq!(s.handle(1, TX, &Request::Tx { prio: Prio::Message, total: 1, off: 0, part: &[9] }), Err(err::EBUSY));
    let mut order = std::vec::Vec::new();
    while let Some(t) = s.peek_tx() {
        let id = t.id;
        order.push(id);
        s.took_tx(id);
    }
    assert_eq!(
        order,
        [ids[1], ids[3], ids[2], ids[0]],
        "messages first (oldest first), then the path, then the advert"
    );
    assert!(send(&mut s, 1, Prio::Message, &[1]).is_ok(), "room again");
}

#[test]
fn the_c6s_answers_become_the_frames_status() {
    let mut s = ready();
    let (a, b, c) = (
        send(&mut s, 1, Prio::Message, &[1]).unwrap(),
        send(&mut s, 1, Prio::Message, &[2]).unwrap(),
        send(&mut s, 1, Prio::Message, &[3]).unwrap(),
    );
    s.on_ack(a, Ok(()));
    s.on_done(a, 211_456);
    s.on_ack(b, Err(Refusal::Airtime));
    let st = |s: &mut LoraSvc, id| match s.handle(1, 0, &Request::TxStatus { id }) {
        Ok(Reply::TxStatus(t)) => t,
        r => panic!("{r:?}"),
    };
    assert_eq!(st(&mut s, a), TxState::Sent { airtime_us: 211_456 });
    assert_eq!(st(&mut s, b), TxState::Refused(Refusal::Airtime));
    assert_eq!(st(&mut s, c), TxState::Pending);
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
