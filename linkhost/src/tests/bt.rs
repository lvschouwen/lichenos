//! Bluetooth (#873) across the real link: `lichen_bt`'s start-up on the P4's slots, the host session, the C6's engine with its
//! policy, and a controller played by the test (the radio thread's calls).
use super::*;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use lichen_bt::{Error, Info, Pipe, PipeError};
use lichen_c6_sdio::ble::{Do, START_PAUSE_MS};
use lichen_link::hci::{event, opcode};
use lichen_link::msg::bt_refusal;
use lichen_link::BtState;
use std::vec;

struct Air(&'static BtSlots);

impl Pipe for Air {
    fn poll_recv(&self, _: &mut Context<'_>, out: &mut [u8]) -> Poll<Result<usize, PipeError>> {
        if !self.0.is_live() {
            return Poll::Ready(Err(PipeError::Down));
        }
        self.0.recv(out).map_or(Poll::Pending, |r| Poll::Ready(r.map_err(|_| PipeError::Oversize)))
    }
    fn poll_send(&self, _: &mut Context<'_>, p: &[u8]) -> Poll<Result<(), PipeError>> {
        if !self.0.is_live() {
            return Poll::Ready(Err(PipeError::Down));
        }
        match self.0.send(p) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(ReqError::Busy) => Poll::Pending,
            Err(ReqError::TooLong) => Poll::Ready(Err(PipeError::Oversize)),
        }
    }
}

fn slots() -> &'static BtSlots {
    Box::leak(Box::new(BtSlots::new()))
}

fn up() -> (Rig, &'static BtSlots) {
    let mut r = Rig::up();
    let b = slots();
    r.h.bt_attach(b);
    assert!(r.h.bt_known() && b.is_live());
    (r, b)
}

fn states(r: &Rig) -> Vec<BtState> {
    r.events.iter().filter_map(|e| if let HostEvent::Bt(s) = e { Some(*s) } else { None }).collect()
}

fn complete(op: u16, ret: &[u8]) -> Vec<u8> {
    let o = op.to_le_bytes();
    let mut p = vec![4, event::COMMAND_COMPLETE, 3 + ret.len() as u8, 1, o[0], o[1]];
    p.extend_from_slice(ret);
    p
}

/// The C6's radio thread for one pass: it starts and stops the controller, which answers the start-up's three commands.
fn controller(r: &mut Rig) {
    let now = r.s.now;
    let ble = &mut r.s.eng.ble;
    match ble.take(true, now) {
        Some(Do::Start) => ble.started(),
        Some(Do::Stop) => ble.stopped(),
        None => {}
    }
    if let Some(c) = ble.take_cmd() {
        let op = u16::from_le_bytes([c.packet()[1], c.packet()[2]]);
        let ret: &[u8] = match op {
            opcode::RESET => &[0],
            opcode::READ_LOCAL_VERSION => &[0, 12, 1, 0, 12, 0xE5, 2, 7, 0],
            0x2002 => &[0, 251, 0, 12],
            _ => panic!("command {op:#06x} is not part of the start-up"),
        };
        ble.from_controller(&complete(op, ret));
    }
}

fn pass(r: &mut Rig, ms: u32) {
    for _ in 0..ms {
        controller(r);
        r.step();
    }
}

fn start(r: &mut Rig, b: &'static BtSlots, limit_ms: u32) -> Result<Info, Error> {
    let end = r.s.now + limit_ms;
    let now = std::rc::Rc::new(core::cell::Cell::new(r.s.now));
    let clock = now.clone();
    let limit = core::future::poll_fn(move |_| if clock.get() >= end { Poll::Ready(()) } else { Poll::Pending });
    let mut f = pin!(lichen_bt::Session::start(Air(b), limit));
    for _ in 0..limit_ms + 10 {
        if let Poll::Ready(s) = f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            return s.map(|s| *s.info());
        }
        pass(r, 1);
        now.set(r.s.now);
    }
    panic!("the start-up outlived its limit");
}

#[test]
fn the_start_up_crosses_the_link_ten_times_over() {
    let (mut r, b) = up();
    for round in 1..=10 {
        r.h.bt_switch(true).unwrap();
        pass(&mut r, START_PAUSE_MS);
        let info = start(&mut r, b, 500).unwrap();
        assert_eq!((info.version.hci_version, info.acl_len, info.acl_count), (12, 251, 12));
        r.h.bt_switch(false).unwrap();
        pass(&mut r, 100);
        assert_eq!(states(&r).len(), 2 * round, "one word for on, one for off");
        assert_eq!(states(&r).last(), Some(&BtState::Off));
        assert!(r.s.eng.ble.is_quiet());
    }
    assert_eq!(b.counts(), BtCounts { tx: 30, rx: 30, bad: 0 });
}

#[test]
fn a_refusal_comes_with_its_reason_and_the_channel_stays_silent() {
    let (mut r, b) = up();
    r.h.bt_switch(true).unwrap();
    for _ in 0..100 {
        if r.s.eng.ble.take(true, r.s.now) == Some(Do::Start) {
            r.s.eng.ble.failed(bt_refusal::NO_MEMORY);
        }
        r.step();
    }
    assert_eq!(states(&r), [BtState::Refused(bt_refusal::NO_MEMORY)]);
    assert_eq!(start(&mut r, b, 100).err(), Some(Error::Timeout));
}

#[test]
fn a_lost_link_ends_the_wish_and_the_channel() {
    let (mut r, b) = up();
    r.h.bt_switch(true).unwrap();
    pass(&mut r, 100);
    start(&mut r, b, 500).unwrap();
    b.send(&[1, 3, 0x0C, 0]).unwrap();
    r.s.reset_c6(100);
    r.until("the link down", 6000, |r| !r.h.is_up());
    assert!(!b.is_live() && !r.h.bt_known());
    assert_eq!(r.h.bt_switch(true), Err(ReqError::Busy));
    assert_eq!(start(&mut r, b, 100).err(), Some(Error::Pipe(PipeError::Down)));
    r.until("the link up again", 6000, |r| r.h.is_up());
    pass(&mut r, 200);
    assert!(b.is_live() && r.s.eng.ble.is_quiet(), "a new session asks again");
    assert_eq!(r.s.eng.ble.count.off + r.s.eng.ble.count.cmds, 0, "the packet of the old session is gone");
    assert_eq!(states(&r), [BtState::On]);
}

#[test]
fn packets_wait_for_their_reader_and_the_credit_with_them() {
    let (mut r, b) = up();
    r.h.bt_switch(true).unwrap();
    pass(&mut r, 100);
    let ev = |n: u8| vec![4, 0xFF, 1, n];
    r.s.eng.ble.from_controller(&ev(1));
    r.s.eng.ble.from_controller(&ev(2));
    r.run(100);
    assert_eq!(b.counts().rx, 1, "one credit");
    let mut buf = [0u8; HCI_MAX];
    assert_eq!(b.recv(&mut buf), Some(Ok(4)));
    assert_eq!(buf[..4], ev(1));
    assert_eq!(b.recv(&mut buf), None);
    r.run(100);
    assert_eq!(b.recv(&mut [0; 2]), Some(Err(ReqError::TooLong)), "dropped, and its credit goes back too");
    r.s.eng.ble.from_controller(&ev(3));
    r.run(100);
    assert_eq!(b.recv(&mut buf), Some(Ok(4)));
    assert_eq!(buf[..4], ev(3));
    assert_eq!(b.send(&[0; HCI_MAX + 1]), Err(ReqError::TooLong));
    assert_eq!(b.send(&[]), Err(ReqError::TooLong));
}

#[test]
fn without_slots_the_switch_says_no_and_the_link_goes_on() {
    let mut r = Rig::up();
    assert_eq!(r.h.bt_switch(true), Err(ReqError::Busy));
    r.run(3000);
    assert!(r.h.is_up());
    assert!(states(&r).is_empty());
}
