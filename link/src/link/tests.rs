use super::*;
use crate::frame::{encode, Header};
use crate::msg::QuiesceReason;
use crate::sched::{Scheduler, STARVE_LIMIT};
use proptest::prelude::*;
use std::vec;
use std::vec::Vec;

const ALL: u32 = 0x7F;
const BT: u32 = Channel::Hci.cap();
const IMG: u32 = Channel::Image.cap();

fn cfg(caps: u32) -> Config {
    Config {
        caps,
        required: 0,
        max_frame: 1536,
        window: 4,
        credits: [2, 2, 2, 4, 4, 2, 2, 2],
        build_id: 0xB1D,
        heartbeat_ms: 0,
        loss_ms: 0,
    }
}

fn pair_with(host: Config, dev: Config) -> (Link, Link) {
    (Link::new(Role::Host, host), Link::new(Role::Device, dev))
}

/// Runs the handshake; panics unless both ends are up.
fn up(host: &mut Link, dev: &mut Link, hn: u32, dn: u32) {
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    dev.set_nonce(dn);
    let n = host.start(hn, &mut b).unwrap();
    let rx = dev.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(_)), "{:?}", rx.event);
    let rx = host.on_frame(&r[..rx.reply], &mut b).unwrap();
    assert!(matches!(rx.event, Event::Up(_)), "{:?}", rx.event);
    assert_eq!((host.state(), dev.state()), (State::Up, State::Up));
}

fn up_pair(caps: u32) -> (Link, Link) {
    let (mut h, mut d) = pair_with(cfg(caps), cfg(caps));
    up(&mut h, &mut d, 11, 22);
    (h, d)
}

/// Sends `payload` from `a` and delivers it to `b`; returns what `b` made of it.
fn xfer(a: &mut Link, b: &mut Link, ch: Channel, payload: &[u8]) -> Result<Vec<u8>, Refusal> {
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    let n = a.send(ch, payload, &mut buf).unwrap();
    match b.on_frame(&buf[..n], &mut r)?.event {
        Event::Data { channel, payload } => {
            assert_eq!(channel, ch);
            Ok(payload.to_vec())
        }
        e => panic!("not data: {e:?}"),
    }
}

/// Carries `from`'s ack and grants on `ch` to `to`.
fn carry(from: &mut Link, to: &mut Link, ch: Channel) {
    let mut buf = [0u8; 64];
    let mut r = [0u8; 8];
    let n = from.carrier(ch, &mut buf).unwrap();
    assert_eq!(to.on_frame(&buf[..n], &mut r).unwrap().event, Event::Ack);
}

fn hello_frame(h: Hello, header_major: u8, out: &mut [u8]) -> usize {
    let mut body = [0u8; 48];
    let n = Control::Hello(h).encode(&mut body).unwrap();
    let hdr =
        Header { major: header_major, minor: 0, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    encode(&hdr, &body[..n], out).unwrap()
}

fn base_hello(nonce: u32) -> Hello {
    Hello { major: 1, minor: 0, caps: ALL, max_frame: 1536, window: 4, credits: [2; 8], nonce, build_id: 1 }
}

// --- handshake matrix ---------------------------------------------------------------------------------------

#[test]
fn handshake_same_version() {
    let (h, d) = up_pair(ALL);
    assert_eq!(h.caps(), ALL & !IMG, "channel 6 is never granted");
    assert_eq!(d.caps(), ALL & !IMG);
    assert_eq!(h.tx_credit(Channel::Lora), 4);
}

#[test]
fn minor_skew_is_accepted_both_ways() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    d.set_nonce(2);
    let mut hello = base_hello(1);
    hello.minor = 7; // a newer host
    let n = hello_frame(hello, 1, &mut b);
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    match rx.event {
        Event::Up(e) => assert_eq!(e.peer_minor, 7),
        e => panic!("{e:?}"),
    }
    // a newer device: its ACK carries minor 9 in the header and body
    let n = h.start(5, &mut b).unwrap();
    let _ = n;
    let ack = Control::HelloAck {
        hello: Hello { minor: 9, nonce: 6, caps: ALL & !IMG, ..base_hello(6) },
        echo: 5,
        session: 0x77,
    };
    let mut body = [0u8; 48];
    let m = ack.encode(&mut body).unwrap();
    let hdr = Header { major: 1, minor: 9, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, &body[..m], &mut r).unwrap();
    assert!(matches!(h.on_frame(&r[..n], &mut b).unwrap().event, Event::Up(e) if e.peer_minor == 9));
}

#[test]
fn caps_are_the_intersection_and_bt_image_stay_off() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL & !BT & !IMG));
    up(&mut h, &mut d, 1, 2);
    assert_eq!(h.caps(), ALL & !BT & !IMG);
    assert_eq!(d.caps(), ALL & !BT & !IMG);
    let mut buf = [0u8; 2048];
    assert_eq!(h.send(Channel::Hci, b"x", &mut buf), Err(SendError::ChannelOff));
    assert_eq!(h.grant(Channel::Image, 1), Err(GrantError::ChannelOff));
    // a peer that sends on a channel the handshake left off is refused and counted
    let (mut h2, mut d2) = up_pair(ALL);
    let n = h2.send(Channel::Hci, b"x", &mut buf).unwrap();
    d2.caps_for_test(ALL & !BT);
    let mut r = [0u8; 8];
    assert_eq!(d2.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::ChannelOff);
    assert_eq!(d2.counters().refused(Refusal::ChannelOff), 1);
}

#[test]
fn required_caps_refused_on_both_ends() {
    let mut dev_cfg = cfg(ALL & !BT);
    dev_cfg.required = Channel::Lora.cap();
    let mut host_cfg = cfg(ALL);
    host_cfg.required = BT;
    // the device requires lora: a host without lora is refused
    let (mut h, mut d) = pair_with(cfg(Channel::Control.cap()), dev_cfg);
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    d.set_nonce(2);
    let n = h.start(1, &mut b).unwrap();
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, local: true, .. }));
    let rx = h.on_frame(&r[..rx.reply], &mut b).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, local: false, .. }));
    assert_eq!(h.state(), State::Down);
    assert_eq!(d.state(), State::Down);
    // the host requires BT but the device has none: the host rejects the ACK
    let (mut h, mut d) = pair_with(host_cfg, cfg(ALL & !BT));
    d.set_nonce(2);
    let n = h.start(1, &mut b).unwrap();
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(_)));
    let rx = h.on_frame(&r[..rx.reply], &mut b).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, local: true, .. }), "{:?}", rx.event);
    assert_eq!((rx.reply, h.state()), (0, State::Down));
}

#[test]
fn major_mismatch_is_refused_both_ways_by_header_and_body() {
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    // newer host to us: the header major differs, so decode says Version and the link answers REFUSE
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let n = hello_frame(Hello { major: 2, ..base_hello(1) }, 2, &mut b);
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::MajorMismatch, local: true, peer_major: 2, .. }));
    assert_eq!(d.state(), State::Down);
    // the host that sent a HELLO and gets a REFUSE with a foreign header major ends the handshake
    let _ = h.start(1, &mut b).unwrap();
    let refuse = Control::Refuse { reason: RefuseReason::MajorMismatch, major: 2, minor: 0, echo: 0 };
    let mut body = [0u8; 8];
    let m = refuse.encode(&mut body).unwrap();
    let hdr = Header { major: 2, minor: 0, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, &body[..m], &mut r).unwrap();
    let rx = h.on_frame(&r[..n], &mut b).unwrap();
    assert!(matches!(
        rx.event,
        Event::Refused { reason: RefuseReason::MajorMismatch, local: false, peer_major: 2, .. }
    ));
    assert_eq!(h.state(), State::Down);
    // header fine, body major foreign: refused by the body check
    let n = hello_frame(Hello { major: 3, ..base_hello(1) }, 1, &mut b);
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::MajorMismatch, .. }));
    // a foreign-major frame that is not a HELLO is just refused
    let mut body = [0u8; 8];
    let m = Control::IdentReq.encode(&mut body).unwrap();
    let hdr = Header { major: 2, minor: 0, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, &body[..m], &mut b).unwrap();
    assert_eq!(d.on_frame(&b[..n], &mut r).unwrap_err(), Refusal::Version);
}

#[test]
fn replayed_nonce_is_refused_and_a_fresh_one_restarts() {
    let (mut h, mut d) = up_pair(ALL);
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    let n = hello_frame(base_hello(11), 1, &mut b); // the nonce `up_pair` used
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Nonce, .. }));
    assert_eq!(d.counters().nonce_replay, 1);
    assert_eq!(d.state(), State::Up, "a refused HELLO leaves the session alone");
    assert!(xfer(&mut h, &mut d, Channel::Lora, b"still works").is_ok());
    // a new nonce restarts and voids every in-flight sequence
    let n = hello_frame(base_hello(12), 1, &mut b);
    d.set_nonce(33);
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(Established { restarted: true, .. })));
}

#[test]
fn frame_parameters_are_checked() {
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    for bad in [
        Hello { max_frame: 64, ..base_hello(1) },
        Hello { window: 0, ..base_hello(1) },
        Hello { credits: [0, 2, 2, 2, 2, 2, 2, 2], ..base_hello(1) },
    ] {
        let (_, mut d) = pair_with(cfg(ALL), cfg(ALL));
        let n = hello_frame(bad, 1, &mut b);
        let rx = d.on_frame(&b[..n], &mut r).unwrap();
        assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Frame, .. }), "{bad:?}");
    }
    // a larger max_frame than ours is clamped, not refused
    let (_, mut d) = pair_with(cfg(ALL), Config { max_frame: 512, ..cfg(ALL) });
    let n = hello_frame(base_hello(1), 1, &mut b);
    assert!(matches!(d.on_frame(&b[..n], &mut r).unwrap().event, Event::Up(Established { max_frame: 512, .. })));
}

#[test]
fn stale_ack_nonce_and_wrong_role_are_refused() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    d.set_nonce(2);
    let n = h.start(1, &mut b).unwrap();
    // the device is not allowed to take a HELLO_ACK, the host not a HELLO
    assert_eq!(h.on_frame(&b[..n], &mut r).unwrap_err(), Refusal::NotAllowed);
    let ack = Control::HelloAck { hello: base_hello(2), echo: 99, session: 5 };
    let mut body = [0u8; 48];
    let m = ack.encode(&mut body).unwrap();
    let hdr = Header { major: 1, minor: 0, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, &body[..m], &mut r).unwrap();
    assert_eq!(h.on_frame(&r[..n], &mut b).unwrap_err(), Refusal::StaleSession);
    assert_eq!(h.state(), State::HelloSent);
}

#[test]
fn link_lost_voids_the_session() {
    let (mut h, mut d) = up_pair(ALL);
    d.link_lost();
    assert_eq!(d.state(), State::Down);
    assert_eq!(d.counters().down, 1);
    let mut buf = [0u8; 2048];
    assert_eq!(d.send(Channel::Lora, b"x", &mut buf), Err(SendError::NotUp));
    let n = h.send(Channel::Lora, b"x", &mut buf).unwrap();
    let mut r = [0u8; 8];
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::NotUp);
}

// --- sequence -------------------------------------------------------------------------------------------------

#[test]
fn duplicate_gap_and_old_session_have_their_own_counters() {
    let (mut h, mut d) = up_pair(ALL);
    let mut f0 = [0u8; 2048];
    let mut f1 = [0u8; 2048];
    let mut f2 = [0u8; 2048];
    let mut r = [0u8; 8];
    let n0 = h.send(Channel::Lora, b"a", &mut f0).unwrap();
    let n1 = h.send(Channel::Lora, b"b", &mut f1).unwrap();
    let n2 = h.send(Channel::Lora, b"c", &mut f2).unwrap();
    assert!(d.on_frame(&f0[..n0], &mut r).is_ok());
    assert_eq!(d.on_frame(&f0[..n0], &mut r).unwrap_err(), Refusal::Duplicate);
    assert_eq!(d.on_frame(&f2[..n2], &mut r).unwrap_err(), Refusal::Gap);
    assert!(d.on_frame(&f1[..n1], &mut r).is_ok());
    assert_eq!(d.counters().refused(Refusal::Duplicate), 1);
    assert_eq!(d.counters().refused(Refusal::Gap), 1);
    // after a new handshake the old session's frames are stale, not duplicates
    let mut b = [0u8; 2048];
    let mut rr = [0u8; 2048];
    d.set_nonce(77);
    let n = hello_frame(base_hello(500), 1, &mut b);
    d.on_frame(&b[..n], &mut rr).unwrap();
    assert_eq!(d.on_frame(&f2[..n2], &mut r).unwrap_err(), Refusal::StaleSession);
    assert_eq!(d.counters().refused(Refusal::StaleSession), 1);
}

#[test]
fn sequence_numbers_wrap() {
    let (mut h, mut d) = up_pair(ALL);
    h.set_seqs(u32::MAX - 2, u32::MAX - 5);
    d.set_seqs(u32::MAX - 5, u32::MAX - 2);
    for i in 0..8u8 {
        assert_eq!(xfer(&mut h, &mut d, Channel::Lora, &[i]).unwrap(), [i]);
        d.grant(Channel::Lora, 1).unwrap();
        carry(&mut d, &mut h, Channel::Lora);
    }
    assert!(h.s.tx_next < 8, "the sequence crossed zero");
    // a duplicate across the wrap is still a duplicate
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    let n = h.send(Channel::Lora, b"z", &mut buf).unwrap();
    assert!(d.on_frame(&buf[..n], &mut r).is_ok());
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::Duplicate);
}

#[test]
fn bad_ack_is_refused() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    let n = h.send(Channel::Lora, b"a", &mut buf).unwrap();
    d.on_frame(&buf[..n], &mut r).unwrap();
    // the device acks a frame it never sent
    let hdr = Header { major: 1, minor: 0, channel: Channel::Lora, session: d.s.session, seq: 0, ack: 5, credit: 0 };
    let n = encode(&hdr, b"x", &mut buf).unwrap();
    assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::BadAck);
}

// --- credits and window ---------------------------------------------------------------------------------------

#[test]
fn credits_block_never_drop_and_grants_restore() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    // Diag has 2 credits
    xfer(&mut h, &mut d, Channel::Diag, b"1").unwrap();
    xfer(&mut h, &mut d, Channel::Diag, b"2").unwrap();
    assert_eq!(h.send(Channel::Diag, b"3", &mut buf), Err(SendError::WouldBlock(Block::Credit)));
    assert_eq!(h.counters().blocked_credit, 1);
    // the device frees one buffer and grants it; the grant rides a carrier
    d.grant(Channel::Diag, 1).unwrap();
    carry(&mut d, &mut h, Channel::Diag);
    assert_eq!(h.tx_credit(Channel::Diag), 1);
    xfer(&mut h, &mut d, Channel::Diag, b"3").unwrap();
    // a peer that ignores its credit is refused
    let hdr = Header {
        major: 1,
        minor: 0,
        channel: Channel::Diag,
        session: d.s.session,
        seq: d.s.rx_next,
        ack: 0,
        credit: 0,
    };
    let n = encode(&hdr, b"x", &mut buf).unwrap();
    let mut r = [0u8; 8];
    d.s.ack_out = d.s.rx_next; // keep the window out of the way
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::CreditOverflow);
}

#[test]
fn grants_never_exceed_the_announced_maximum() {
    let (mut h, mut d) = up_pair(ALL);
    assert_eq!(d.grant(Channel::Diag, 1), Err(GrantError::Overflow)); // all 2 already announced
    xfer(&mut h, &mut d, Channel::Diag, b"1").unwrap();
    d.grant(Channel::Diag, 1).unwrap();
    assert_eq!(d.grant(Channel::Diag, 1), Err(GrantError::Overflow));
    assert_eq!(d.grant(Channel::Diag, u16::MAX), Err(GrantError::Overflow));
    // a forged oversized grant on the wire is refused too
    let mut buf = [0u8; 64];
    let hdr =
        Header { major: 1, minor: 0, channel: Channel::Diag, session: h.s.session, seq: 0, ack: 0, credit: u16::MAX };
    let n = encode(&hdr, &[], &mut buf).unwrap();
    let mut r = [0u8; 8];
    let before = *h.chan(Channel::Diag);
    assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::CreditOverflow);
    assert_eq!(*h.chan(Channel::Diag), before);
}

#[test]
fn window_blocks_until_acked() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    for i in 0..3u8 {
        let n = h.send(Channel::Lora, &[i], &mut buf).unwrap();
        d.on_frame(&buf[..n], &mut r).unwrap();
        d.grant(Channel::Lora, 1).unwrap();
    }
    // the credits (4) are the limit here; widen it with grants carried back, window 4 still holds
    carry(&mut d, &mut h, Channel::Lora);
    assert_eq!(h.in_flight(), 0, "the carrier acked everything");
    for i in 0..3u8 {
        let n = h.send(Channel::Lora, &[i], &mut buf).unwrap();
        d.on_frame(&buf[..n], &mut r).unwrap();
        d.grant(Channel::Lora, 1).unwrap();
    }
    assert_eq!(h.in_flight(), 3, "the fourth slot of the window is the control reserve");
    assert_eq!(h.send(Channel::Wifi, b"w", &mut buf), Err(SendError::WouldBlock(Block::Window)));
    carry(&mut d, &mut h, Channel::Lora);
    assert!(h.send(Channel::Wifi, b"w", &mut buf).is_ok());
}

#[test]
fn receiver_refuses_frames_beyond_its_window() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    for _ in 0..3 {
        let n = h.send(Channel::Lora, b"x", &mut buf).unwrap();
        d.on_frame(&buf[..n], &mut r).unwrap();
    }
    // a fourth bulk frame without the device having acked: the sender is forged past its window
    h.s.tx_window = 99;
    h.chan_mut(Channel::Lora).tx_credit = 9;
    d.chan_mut(Channel::Lora).rx_sent = 9; // the device did grant them: only the window is left to refuse
    let n = h.send(Channel::Lora, b"x", &mut buf).unwrap();
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::WindowOverflow);
}

#[test]
fn oversize_and_empty_sends() {
    let (mut h, _d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    assert_eq!(h.send(Channel::Wifi, &[], &mut buf), Err(SendError::Empty));
    assert_eq!(h.send(Channel::Wifi, &[0; 1515], &mut buf), Err(SendError::TooLarge));
    assert_eq!(h.send(Channel::Wifi, &[0; 10], &mut buf[..12]), Err(SendError::BufferTooSmall));
    assert_eq!(h.tx_credit(Channel::Wifi), 4, "a failed send keeps its credit");
    assert!(h.send(Channel::Wifi, &[0; 1514], &mut buf).is_ok());
    assert_eq!(h.carrier(Channel::Wifi, &mut buf), Err(SendError::Nothing));
}

#[test]
fn ident_round_trip_on_control() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    let n = h.send_control(&Control::IdentReq, &mut buf).unwrap();
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap().event, Event::Control(Control::IdentReq));
    let ident =
        crate::msg::Ident { chip: 3, major: 1, minor: 0, build_id: 5, md5: [7; 16], free_heap: 100, min_heap: 50 };
    let n = d.send_control(&Control::Ident(ident), &mut buf).unwrap();
    assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap().event, Event::Control(Control::Ident(ident)));
    assert_eq!(h.send_control(&Control::IdentReq, &mut buf).map(|_| ()), Ok(()));
    assert_eq!(h.send_control(&Control::Hello(base_hello(1)), &mut buf), Err(SendError::NotAllowed));
}

// --- review-721 fixes ---------------------------------------------------------------------------------------

#[test]
fn a_duplicated_carrier_grants_nothing_twice() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    for _ in 0..2 {
        xfer(&mut h, &mut d, Channel::Diag, b"x").unwrap(); // Diag has 2 credits: all used
    }
    assert_eq!(h.tx_credit(Channel::Diag), 0);
    d.grant(Channel::Diag, 2).unwrap();
    let n = d.carrier(Channel::Diag, &mut buf).unwrap();
    assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap().event, Event::Ack);
    assert_eq!(h.tx_credit(Channel::Diag), 2);
    // the transport re-delivers the same carrier: nothing changes, and the sender never holds more than the receiver has
    assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap().event, Event::Ack);
    assert_eq!(h.tx_credit(Channel::Diag), 2);
    assert!(h.tx_credit(Channel::Diag) <= d.chan(Channel::Diag).rx_sent);
    // and the credits really work: two frames go through, the device never refuses
    xfer(&mut h, &mut d, Channel::Diag, b"y").unwrap();
    xfer(&mut h, &mut d, Channel::Diag, b"z").unwrap();
}

#[test]
fn cumulative_grants_survive_the_u16_wrap() {
    let (mut h, mut d) = up_pair(ALL);
    h.chan_mut(Channel::Diag).tx_seen = u16::MAX;
    d.chan_mut(Channel::Diag).rx_total = u16::MAX;
    for _ in 0..2 {
        xfer(&mut h, &mut d, Channel::Diag, b"x").unwrap();
    }
    d.grant(Channel::Diag, 2).unwrap();
    carry(&mut d, &mut h, Channel::Diag); // the total wraps from 65535 to 1
    assert_eq!(h.tx_credit(Channel::Diag), 2);
}

#[test]
fn a_stale_refuse_does_not_end_the_current_attempt() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    // attempt 1 is answered late with a REFUSE; attempt 2 is already out
    d.set_nonce(2);
    let n1 = h.start(1, &mut b).unwrap();
    let hello1 = b[..n1].to_vec();
    let _ = h.start(5, &mut b).unwrap(); // the retry, with a fresh nonce
    let mut other =
        Link::new(Role::Device, Config { caps: Channel::Control.cap(), required: Channel::Lora.cap(), ..cfg(ALL) });
    let rx = other.on_frame(&hello1, &mut r).unwrap(); // refused for caps, echoing nonce 1
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, .. }));
    let stale = r[..rx.reply].to_vec();
    assert_eq!(h.on_frame(&stale, &mut b).unwrap_err(), Refusal::StaleSession);
    assert_eq!(h.state(), State::HelloSent);
    // a REFUSE that does echo the current attempt ends it
    let mut cur = Link::new(Role::Host, cfg(Channel::Control.cap()));
    let n = cur.start(5, &mut b).unwrap();
    let rx = other.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, .. }));
    assert!(matches!(h.on_frame(&r[..rx.reply], &mut b).unwrap().event, Event::Refused { local: false, .. }));
    assert_eq!(h.state(), State::Down);
}

#[test]
fn the_last_four_nonces_are_refused_older_ones_are_not() {
    let (_, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    for n in 1..=5u32 {
        d.set_nonce(100 + n);
        let f = hello_frame(base_hello(n), 1, &mut b);
        assert!(matches!(d.on_frame(&b[..f], &mut r).unwrap().event, Event::Up(_)));
    }
    for n in 2..=5u32 {
        let f = hello_frame(base_hello(n), 1, &mut b);
        assert!(
            matches!(d.on_frame(&b[..f], &mut r).unwrap().event, Event::Refused { reason: RefuseReason::Nonce, .. }),
            "{n}"
        );
    }
    let f = hello_frame(base_hello(1), 1, &mut b); // fell out of the ring
    assert!(matches!(d.on_frame(&b[..f], &mut r).unwrap().event, Event::Up(_)));
}

#[test]
fn a_new_session_tag_differs_from_the_previous_one() {
    assert_ne!(session_tag(1, 2, session_tag(1, 2, 0)), session_tag(1, 2, 0));
    let t = session_tag(7, 9, 0);
    assert_ne!(t, 0);
    assert_eq!(session_tag(7, 9, t), t.wrapping_add(1).max(1));
    // 0 is never a tag, also when the fold is 0 or the bump wraps
    assert_ne!(session_tag(0, 0, 0), 0);
    assert_ne!(session_tag(0, 0, 1), 0);
    assert_ne!(session_tag(0, 0, 1), 1);
    assert_ne!(session_tag(0xFFFF, 0, 0xFFFF), 0);
}

#[test]
fn a_small_reply_buffer_is_its_own_refusal() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    d.set_nonce(2);
    let n = h.start(1, &mut b).unwrap();
    let before = core_of(&d);
    assert_eq!(d.on_frame(&b[..n], &mut [0u8; 8]).unwrap_err(), Refusal::ReplyBuffer);
    assert_eq!(d.counters().refused(Refusal::ReplyBuffer), 1);
    assert_eq!(d.counters().refused(Refusal::Oversize), 0);
    assert_eq!(core_of(&d), before);
    assert_eq!(d.on_frame(&b[..n], &mut [0u8; REPLY_MIN]).map(|r| matches!(r.event, Event::Up(_))), Ok(true));
}

#[test]
fn announced_credits_above_0x7fff_are_refused_as_frame() {
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    let mut c = [2u16; 8];
    c[3] = MAX_CREDIT + 1;
    let (_, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let n = hello_frame(Hello { credits: c, ..base_hello(1) }, 1, &mut b);
    assert!(matches!(d.on_frame(&b[..n], &mut r).unwrap().event, Event::Refused { reason: RefuseReason::Frame, .. }));
    c[3] = MAX_CREDIT;
    let n = hello_frame(Hello { credits: c, ..base_hello(2) }, 1, &mut b);
    assert!(matches!(d.on_frame(&b[..n], &mut r).unwrap().event, Event::Up(_)));
    // the host rejects an ACK that announces too many, and its own config is unusable
    let mut h = Link::new(Role::Host, cfg(ALL));
    h.start(5, &mut b).unwrap();
    let mut big = [2u16; 8];
    big[1] = 0x8000;
    let ack = Control::HelloAck {
        hello: Hello { credits: big, nonce: 6, caps: ALL & !IMG, ..base_hello(6) },
        echo: 5,
        session: 9,
    };
    let mut body = [0u8; 48];
    let m = ack.encode(&mut body).unwrap();
    let hdr = Header { major: 1, minor: 0, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, &body[..m], &mut r).unwrap();
    assert!(matches!(
        h.on_frame(&r[..n], &mut b).unwrap().event,
        Event::Refused { reason: RefuseReason::Frame, local: true, .. }
    ));
    let mut bad = cfg(ALL);
    bad.credits[2] = 0x8000;
    assert!(!bad.usable());
    assert_eq!(Link::new(Role::Host, bad).start(1, &mut b), Err(SendError::NotAllowed));
}

// --- no panic, no mutation ------------------------------------------------------------------------------------

fn core_of(l: &Link) -> (Session, [Chan; CHANNELS]) {
    (l.s, l.chans)
}

proptest! {
    #[test]
    fn arbitrary_bytes_never_panic_and_a_refusal_changes_nothing(
        bytes in proptest::collection::vec(any::<u8>(), 0..300), state in 0u8..4,
    ) {
        let (h, d) = up_pair(ALL);
        let mut link = match state {
            0 => Link::new(Role::Device, cfg(ALL)),
            1 => d,
            2 => h,
            _ => { let mut x = Link::new(Role::Host, cfg(ALL)); let mut b = [0u8; 64]; x.start(1, &mut b).unwrap(); x }
        };
        let mut reply = [0u8; 2048];
        let before = core_of(&link);
        let c0 = *link.counters();
        if let Err(e) = link.on_frame(&bytes, &mut reply) {
            prop_assert_eq!(core_of(&link), before);
            let c1 = *link.counters();
            let total0: u32 = c0.refused.iter().sum();
            let total1: u32 = c1.refused.iter().sum();
            prop_assert_eq!(total1, total0 + 1);
            prop_assert_eq!(c1.refused(e), c0.refused(e) + 1);
        }
    }

    #[test]
    fn mutated_valid_frames_are_refused_without_effect(
        flip in 0usize..(8 * 40), pay in proptest::collection::vec(any::<u8>(), 1..16),
    ) {
        let (mut h, mut d) = up_pair(ALL);
        let mut buf = [0u8; 2048];
        let n = h.send(Channel::Lora, &pay, &mut buf).unwrap();
        let bit = flip % (8 * n);
        buf[bit / 8] ^= 1 << (bit % 8);
        let before = core_of(&d);
        let mut r = [0u8; 8];
        prop_assert!(d.on_frame(&buf[..n], &mut r).is_err());
        prop_assert_eq!(core_of(&d), before);
    }

    /// Two ends exchange random operations in both directions across the u32 wrap. Credits are never exceeded
    /// and nothing is lost, reordered or duplicated. Conservation, per direction: the sender's credit equals what
    /// the receiver announced, and announced + pending + held (delivered, not yet released) is the maximum.
    #[test]
    fn credit_conservation_across_the_wrap(ops in proptest::collection::vec((0u8..10, 1u8..4), 1..160), start in any::<u32>()) {
        let (mut h, mut d) = up_pair(ALL);
        let start = start | 0xFFFF_FF00; // within 256 frames of the wrap
        h.set_seqs(start, 7);
        d.set_seqs(7, start);
        let (lora, wifi) = (Channel::Lora, Channel::Wifi);
        let (mut held_l, mut held_w) = (0u32, 0u32);
        let (mut sent_l, mut sent_w) = (0u8, 0u8);
        let (mut got_l, mut got_w): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
        let mut buf = [0u8; 2048];
        let mut r = [0u8; 8];
        let (mut last_to_d, mut last_to_h): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
        for (op, k) in ops {
            match op {
                0 => if let Ok(n) = h.send(lora, &[sent_l], &mut buf) {
                    d.on_frame(&buf[..n], &mut r).unwrap();
                    got_l.push(sent_l); sent_l = sent_l.wrapping_add(1); held_l += 1;
                },
                1 => if let Ok(n) = d.send(wifi, &[sent_w], &mut buf) {
                    h.on_frame(&buf[..n], &mut r).unwrap();
                    got_w.push(sent_w); sent_w = sent_w.wrapping_add(1); held_w += 1;
                },
                2 => for _ in 0..u32::from(k).min(held_l) { if d.grant(lora, 1).is_ok() { held_l -= 1; } },
                3 => for _ in 0..u32::from(k).min(held_w) { if h.grant(wifi, 1).is_ok() { held_w -= 1; } },
                4 => try_carry(&mut d, &mut h, lora, &mut last_to_h),
                5 => try_carry(&mut h, &mut d, wifi, &mut last_to_d),
                6 => try_carry(&mut h, &mut d, lora, &mut last_to_d),
                7 => try_carry(&mut d, &mut h, wifi, &mut last_to_h),
                // the transport re-delivers the last carrier: accepted or refused, it must change nothing
                8 => { let _ = h.on_frame(&last_to_h, &mut r); }
                _ => { let _ = d.on_frame(&last_to_d, &mut r); }
            }
            let (c, w) = (d.chan(lora), h.chan(wifi));
            prop_assert_eq!(h.tx_credit(lora), c.rx_sent);
            prop_assert_eq!(d.tx_credit(wifi), w.rx_sent);
            prop_assert_eq!(u32::from(c.rx_sent) + u32::from(c.rx_pending) + held_l, u32::from(c.rx_max));
            prop_assert_eq!(u32::from(w.rx_sent) + u32::from(w.rx_pending) + held_w, u32::from(w.rx_max));
        }
        let want = |n: usize| -> Vec<u8> { (0..n as u32).map(|i| i as u8).collect() };
        prop_assert_eq!(&got_l, &want(got_l.len()));
        prop_assert_eq!(&got_w, &want(got_w.len()));
    }
}

fn try_carry(from: &mut Link, to: &mut Link, ch: Channel, last: &mut Vec<u8>) {
    let mut buf = [0u8; 64];
    let mut r = [0u8; 8];
    if let Ok(n) = from.carrier(ch, &mut buf) {
        assert_eq!(to.on_frame(&buf[..n], &mut r).unwrap().event, Event::Ack);
        *last = buf[..n].to_vec();
    }
}

/// Everything the receiver must keep true after any frame it accepted.
fn invariants_hold(l: &Link) -> bool {
    l.chans
        .iter()
        .all(|c| c.tx_credit <= c.tx_max && u32::from(c.rx_sent) + u32::from(c.rx_pending) <= u32::from(c.rx_max))
}

/// A frame with a valid CRC whose fields lean on the live link state: this is what a buggy or hostile peer sends.
#[derive(Clone, Debug)]
struct Forged {
    major: u8,
    channel: u8,
    session: u8,
    seq: i8,
    ack: i8,
    wild: bool,
    credit: u8,
    payload: u8,
    junk: Vec<u8>,
}

fn forged() -> impl Strategy<Value = Forged> {
    (
        prop_oneof![Just(1u8), Just(1), Just(1), any::<u8>()],
        0u8..7,
        0u8..3,
        -3i8..4,
        -3i8..4,
        any::<bool>(),
        prop_oneof![Just(0u8), Just(0), Just(1), Just(255)],
        0u8..5,
        proptest::collection::vec(any::<u8>(), 0..24),
    )
        .prop_map(|(major, channel, session, seq, ack, wild, credit, payload, junk)| Forged {
            major,
            channel,
            session,
            seq,
            ack,
            wild,
            credit,
            payload,
            junk,
        })
}

fn build(f: &Forged, l: &Link, junk_seq: u32) -> Vec<u8> {
    let channel = Channel::from_u8(f.channel).unwrap();
    let session = match f.session {
        0 => 0,
        1 => l.s.session,
        _ => junk_seq as u16,
    };
    let (seq, ack) = if f.wild {
        (junk_seq, junk_seq.rotate_left(7))
    } else {
        (l.s.rx_next.wrapping_add(f.seq as u32), l.s.tx_acked.wrapping_add(f.ack as u32))
    };
    let credit = if f.credit == 255 { u16::MAX } else { u16::from(f.credit) };
    let mut ctl = [0u8; 48];
    let payload: Vec<u8> = match f.payload {
        0 => vec![],
        1 => vec![f.junk.first().copied().unwrap_or(1)],
        2 => f.junk.clone(),
        3 => {
            let n = Control::IdentReq.encode(&mut ctl).unwrap();
            ctl[..n].to_vec()
        }
        _ => {
            let n = Control::Hello(base_hello(junk_seq)).encode(&mut ctl).unwrap();
            ctl[..n].to_vec()
        }
    };
    let hdr = Header { major: f.major, minor: 0, channel, session, seq, ack, credit };
    let mut out = vec![0u8; 2048];
    let n = encode(&hdr, &payload, &mut out).unwrap();
    out.truncate(n);
    out
}

proptest! {
    /// The state machine against a peer that computes valid CRCs: any refusal leaves the core state unchanged and
    /// moves exactly one counter; any acceptance keeps the credit invariants. (The substitute for a fuzz target.)
    #[test]
    fn valid_crc_garbage_keeps_the_invariants(
        frames in proptest::collection::vec((forged(), any::<u32>()), 1..40), state in 0u8..4,
    ) {
        let (h, d) = up_pair(ALL);
        let mut link = match state {
            0 => Link::new(Role::Device, cfg(ALL)),
            1 => d,
            2 => h,
            _ => { let mut x = Link::new(Role::Host, cfg(ALL)); x.start(1, &mut [0u8; 64]).unwrap(); x }
        };
        let mut reply = [0u8; 2048];
        for (f, junk) in frames {
            let bytes = build(&f, &link, junk);
            let before = core_of(&link);
            let c0 = *link.counters();
            match link.on_frame(&bytes, &mut reply) {
                Err(e) => {
                    prop_assert_eq!(core_of(&link), before);
                    let c1 = *link.counters();
                    prop_assert_eq!(c1.refused.iter().sum::<u32>(), c0.refused.iter().sum::<u32>() + 1);
                    prop_assert_eq!(c1.refused(e), c0.refused(e) + 1);
                }
                Ok(_) => prop_assert!(invariants_hold(&link)),
            }
        }
    }
}

// --- #636 link deltas ----------------------------------------------------------------------------------------

fn deliver(a: &mut Link, b: &mut Link, n: usize, buf: &[u8]) -> Event<'static> {
    let mut r = [0u8; 128];
    let ev = b.on_frame(buf.get(..n).unwrap(), &mut r).unwrap().event;
    let _ = a;
    match ev {
        Event::Control(c) => Event::Control(c),
        Event::Ack => Event::Ack,
        Event::PeerLost => Event::PeerLost,
        _ => Event::Ack,
    }
}

#[test]
fn quiesce_and_ack_round_trip_with_roles() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 128];
    let q = Control::Quiesce { reason: QuiesceReason::Install, token: 0xABCD };
    assert_eq!(d.send_control(&q, &mut buf), Err(SendError::NotAllowed), "only the host quiesces");
    let n = h.send_control(&q, &mut buf).unwrap();
    assert_eq!(deliver(&mut h, &mut d, n, &buf), Event::Control(q));
    let ack = Control::QuiesceAck { token: 0xABCD };
    assert_eq!(h.send_control(&ack, &mut buf), Err(SendError::NotAllowed), "only the device acks");
    let n = d.send_control(&ack, &mut buf).unwrap();
    assert_eq!(deliver(&mut d, &mut h, n, &buf), Event::Control(ack));
}

#[test]
fn quiesce_in_the_wrong_direction_is_refused_by_the_receiver() {
    let (mut h, mut d) = up_pair(ALL);
    d.s.role = Role::Host; // a device that (wrongly) sends what only the host may
    let mut buf = [0u8; 128];
    let n = d.send_control(&Control::Quiesce { reason: QuiesceReason::Reset, token: 1 }, &mut buf).unwrap();
    let mut r = [0u8; 8];
    assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::NotAllowed);
    assert_eq!(h.counters().refused(Refusal::NotAllowed), 1);
}

#[test]
fn error_message_travels_both_ways() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 128];
    let e = Control::Error { code: 2, channel: Channel::Lora as u8, detail: 77 };
    let n = d.send_control(&e, &mut buf).unwrap();
    assert_eq!(deliver(&mut d, &mut h, n, &buf), Event::Control(e));
    let n = h.send_control(&e, &mut buf).unwrap();
    assert_eq!(deliver(&mut h, &mut d, n, &buf), Event::Control(e));
}

#[test]
fn minor_one_messages_are_never_sent_to_a_minor_zero_peer() {
    let (mut h, _d) = up_pair(ALL);
    h.s.peer_minor = 0;
    let mut buf = [0u8; 128];
    assert_eq!(
        h.send_control(&Control::Quiesce { reason: QuiesceReason::Install, token: 1 }, &mut buf),
        Err(SendError::NotAllowed)
    );
    assert_eq!(
        h.send_control(&Control::Error { code: 1, channel: 0xFF, detail: 0 }, &mut buf),
        Err(SendError::NotAllowed)
    );
    assert!(h.send_control(&Control::IdentReq, &mut buf).is_ok());
}

#[test]
fn time_messages_need_a_minor_two_peer_both_ways() {
    let mut buf = [0u8; 128];
    let req = Control::TimeReq { t1: 5 };
    let ans = Control::Time { t1: 5, t2: 9, r#gen: 1 };
    for old in [0u8, 1] {
        // sending: never to a peer below minor 2
        let (mut h, mut d) = up_pair(ALL);
        h.s.peer_minor = old;
        d.s.peer_minor = old;
        assert_eq!(h.send_control(&req, &mut buf), Err(SendError::NotAllowed), "minor {old}");
        assert_eq!(d.send_control(&ans, &mut buf), Err(SendError::NotAllowed), "minor {old}");
        // receiving: a frame from such a peer is refused and advances nothing
        let (mut h, mut d) = up_pair(ALL);
        let n = h.send_control(&req, &mut buf).unwrap();
        let mut r = [0u8; 8];
        d.s.peer_minor = old;
        assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::NotAllowed, "minor {old}");
        let (mut h, mut d) = up_pair(ALL);
        let n = d.send_control(&ans, &mut buf).unwrap();
        h.s.peer_minor = old;
        assert_eq!(h.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::NotAllowed, "minor {old}");
    }
    let (mut h, mut d) = up_pair(ALL);
    let n = h.send_control(&req, &mut buf).unwrap();
    assert_eq!(deliver(&mut h, &mut d, n, &buf), Event::Control(req));
}

#[test]
fn bulk_cannot_take_the_control_window_slot() {
    let (mut h, mut d) = up_pair(ALL);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 8];
    for _ in 0..3 {
        let n = h.send(Channel::Lora, b"x", &mut buf).unwrap();
        assert!(d.on_frame(&buf[..n], &mut r).is_ok());
    }
    assert_eq!(h.send(Channel::Wifi, b"x", &mut buf), Err(SendError::WouldBlock(Block::Window)));
    assert!(!h.may_send(Channel::Wifi));
    assert!(h.may_send(Channel::Control));
    let n = h.send_control(&Control::IdentReq, &mut buf).unwrap();
    assert!(d.on_frame(&buf[..n], &mut r).is_ok());
    // the receiver enforces it too: a fourth bulk frame is a window overflow
    let (mut h2, mut d2) = up_pair(ALL);
    for _ in 0..3 {
        let n = h2.send(Channel::Lora, b"x", &mut buf).unwrap();
        d2.on_frame(&buf[..n], &mut r).unwrap();
    }
    h2.s.peer_minor = 0; // the sender forgets the reserve, the receiver must still refuse
    let n = h2.send(Channel::Wifi, b"x", &mut buf).unwrap();
    assert_eq!(d2.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::WindowOverflow);
}

#[test]
fn no_reserve_towards_a_minor_zero_peer() {
    let (mut h, _d) = up_pair(ALL);
    h.s.peer_minor = 0;
    let mut buf = [0u8; 2048];
    for ch in [Channel::Wifi, Channel::Wifi, Channel::Lora, Channel::Lora] {
        h.send(ch, b"x", &mut buf).unwrap();
    }
    assert_eq!(h.send(Channel::Wifi, b"x", &mut buf), Err(SendError::WouldBlock(Block::Window)));
}

fn big_cfg() -> Config {
    Config { window: 16, credits: [32; 8], ..cfg(ALL) }
}

#[test]
fn saturating_wifi_never_starves_control_or_lora_and_diag_still_moves() {
    let (mut h, mut d) = pair_with(big_cfg(), big_cfg());
    up(&mut h, &mut d, 1, 2);
    let mut sched = Scheduler::new();
    let (mut buf, mut r) = ([0u8; 2048], [0u8; 128]);
    let mut served = [0u32; 7];
    for i in 0..400u32 {
        // wifi and diag always have a frame queued; lora every 5th round, control every 50th
        let mut ready = Channel::Wifi.cap() | Channel::Diag.cap();
        if i % 5 == 0 {
            ready |= Channel::Lora.cap();
        }
        if i % 50 == 0 {
            ready |= Channel::Control.cap();
        }
        let Some(ch) = sched.pick(&h, ready) else { panic!("nothing sendable at round {i}") };
        let n = match ch {
            Channel::Control => h.send_control(&Control::IdentReq, &mut buf).unwrap(),
            _ => h.send(ch, b"payload", &mut buf).unwrap(),
        };
        served[ch.index()] += 1;
        d.on_frame(&buf[..n], &mut r).unwrap();
        // the device frees its buffers and acks every frame
        d.grant(ch, 1).unwrap();
        let n = d.carrier(ch, &mut buf).unwrap();
        h.on_frame(&buf[..n], &mut r).unwrap();
    }
    assert_eq!(served[Channel::Control.index()], 8, "every control request goes out in its own round");
    // lora outranks wifi; it loses its 8 control rounds and a few rounds to the aging promotion of wifi and diag
    assert!((60..=72).contains(&served[Channel::Lora.index()]), "{}", served[Channel::Lora.index()]);
    assert!(served[Channel::Diag.index()] >= 400 / (u32::from(STARVE_LIMIT) + 2), "diag served by the aging rule");
    assert!(served[Channel::Wifi.index()] > 250);
    assert_eq!(served[Channel::Image.index()], 0);
    assert_eq!(served[Channel::Hci.index()] + served[Channel::Backlight.index()], 0);
}

#[test]
fn control_goes_out_when_wifi_has_used_every_slot_bulk_may_have() {
    let (mut h, mut d) = up_pair(ALL);
    let mut sched = Scheduler::new();
    let (mut buf, mut r) = ([0u8; 2048], [0u8; 8]);
    let wifi = Channel::Wifi.cap();
    for _ in 0..3 {
        let ch = sched.pick(&h, wifi).unwrap();
        let n = h.send(ch, b"x", &mut buf).unwrap();
        d.on_frame(&buf[..n], &mut r).unwrap();
    }
    assert_eq!(sched.pick(&h, wifi), None, "bulk is blocked, nothing dropped");
    assert_eq!(sched.pick(&h, wifi | Channel::Control.cap()), Some(Channel::Control));
}

#[test]
fn priority_order_and_image_is_never_scheduled() {
    let (h, _d) = up_pair(ALL);
    let mut s = Scheduler::new();
    let all = ALL;
    assert_eq!(s.pick(&h, all), Some(Channel::Control));
    for (ready, want) in [
        (Channel::Wifi.cap() | Channel::Diag.cap(), Channel::Wifi),
        (Channel::Hci.cap() | Channel::Wifi.cap(), Channel::Hci),
        (Channel::Lora.cap() | Channel::Hci.cap(), Channel::Lora),
        (Channel::Backlight.cap() | Channel::Lora.cap(), Channel::Backlight),
        (Channel::Control.cap() | Channel::Backlight.cap(), Channel::Control),
    ] {
        assert_eq!(Scheduler::new().pick(&h, ready), Some(want));
    }
    assert_eq!(Scheduler::new().pick(&h, Channel::Image.cap()), None);
}

#[test]
fn image_channel_is_never_granted() {
    let (mut h, mut d) = up_pair(ALL);
    assert_eq!(h.caps() & IMG, 0);
    assert_eq!(d.caps() & IMG, 0);
    assert_eq!(h.grant(Channel::Image, 1), Err(GrantError::ChannelOff));
    let mut buf = [0u8; 2048];
    assert_eq!(h.send(Channel::Image, b"x", &mut buf), Err(SendError::ChannelOff));
    // a peer that sends on channel 6 anyway is refused
    h.s.caps = ALL;
    h.chan_mut(Channel::Image).tx_credit = 1;
    let n = h.send(Channel::Image, b"x", &mut buf).unwrap();
    let mut r = [0u8; 8];
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::ChannelOff);
}

fn hb_cfg() -> Config {
    Config { heartbeat_ms: 100, loss_ms: 2000, ..cfg(ALL) }
}

#[test]
fn heartbeats_keep_an_idle_link_alive_and_cost_no_credit() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    up(&mut h, &mut d, 1, 2);
    let (mut buf, mut r) = ([0u8; 64], [0u8; 64]);
    let credit = h.tx_credit(Channel::Control);
    let mut beats = 0;
    for t in (0..=2000u32).step_by(25) {
        if let Some(rx) = h.tick(t, &mut buf).unwrap() {
            assert_eq!(rx.event, Event::Ack);
            beats += 1;
            assert_eq!(d.on_frame(&buf[..rx.reply], &mut r).unwrap().event, Event::Ack);
        }
        if let Some(rx) = d.tick(t, &mut buf).unwrap() {
            assert_eq!(rx.event, Event::Ack);
            beats += 1;
            assert_eq!(h.on_frame(&buf[..rx.reply], &mut r).unwrap().event, Event::Ack);
        }
    }
    assert!((30..=42).contains(&beats), "{beats}");
    assert_eq!((h.state(), d.state()), (State::Up, State::Up));
    assert_eq!(h.tx_credit(Channel::Control), credit);
    // data still flows in order after all those empty frames
    assert_eq!(xfer(&mut h, &mut d, Channel::Lora, b"ok").unwrap(), b"ok");
}

#[test]
fn silence_declares_the_peer_lost_on_either_end() {
    for host_listens in [true, false] {
        let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
        up(&mut h, &mut d, 1, 2);
        let mut buf = [0u8; 64];
        let l = if host_listens { &mut h } else { &mut d };
        assert!(l.tick(0, &mut buf).unwrap().is_none(), "the first tick only starts the timers");
        assert!(l.tick(1999, &mut buf).unwrap().is_none() || l.state() == State::Up);
        let mut lost = None;
        for t in [2000u32, 2001] {
            if let Some(rx) = l.tick(t, &mut buf).unwrap()
                && rx.event == Event::PeerLost
            {
                lost = Some(t);
                break;
            }
        }
        assert_eq!(lost, Some(2000));
        assert_eq!(l.state(), State::Down);
        assert_eq!(l.counters().down, 1);
        assert!(l.tick(10_000, &mut buf).unwrap().is_none(), "no second loss, no heartbeat while down");
    }
}

#[test]
fn clock_wrap_does_not_fake_a_loss() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    let mut buf = [0u8; 64];
    up(&mut h, &mut d, 1, 2);
    h.tick(u32::MAX - 100, &mut buf).unwrap();
    d.tick(u32::MAX - 100, &mut buf).unwrap();
    assert!(h.tick(50, &mut buf).unwrap().is_none_or(|rx| rx.event == Event::Ack), "151 ms after the handshake");
    assert_eq!(h.state(), State::Up);
}

#[test]
fn device_reset_recovers_by_heartbeat_loss_and_a_new_handshake() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    up(&mut h, &mut d, 1, 2);
    let mut buf = [0u8; 2048];
    let mut r = [0u8; 2048];
    // the C6 resets: a brand new link knows nothing; the host's frames are refused (NotUp), nothing answers
    d = Link::new(Role::Device, hb_cfg());
    let n = h.send(Channel::Lora, b"x", &mut buf).unwrap();
    assert_eq!(d.on_frame(&buf[..n], &mut r).unwrap_err(), Refusal::NotUp);
    let mut t = 0;
    let lost = loop {
        t += 25;
        assert!(t < 4000, "never lost");
        if let Some(rx) = h.tick(t, &mut buf).unwrap()
            && rx.event == Event::PeerLost
        {
            break t;
        }
    };
    assert!(lost >= 2000);
    // the host handshakes again; the device is not re-initialised by hand
    up(&mut h, &mut d, 3, 4);
    assert_eq!(xfer(&mut h, &mut d, Channel::Wifi, b"again").unwrap(), b"again");
}

#[test]
fn host_reset_recovers_without_the_device_reinitialising() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    up(&mut h, &mut d, 1, 2);
    let (mut b, mut r) = ([0u8; 2048], [0u8; 2048]);
    h = Link::new(Role::Host, hb_cfg()); // the P4 restarts
    d.set_nonce(9);
    let n = h.start(5, &mut b).unwrap();
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(e) if e.restarted));
    let rx = h.on_frame(&r[..rx.reply], &mut b).unwrap();
    assert!(matches!(rx.event, Event::Up(_)));
    assert_eq!(xfer(&mut h, &mut d, Channel::Lora, b"hi").unwrap(), b"hi");
}

fn tick_all(l: &mut Link, from: u32, to: u32, step: u32) -> Option<u32> {
    let mut b = [0u8; 64];
    (from..=to)
        .step_by(step as usize)
        .find(|t| matches!(l.tick(*t, &mut b).unwrap(), Some(rx) if rx.event == Event::PeerLost))
}

#[test]
fn a_stale_clock_at_handshake_does_not_fake_a_loss() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    let mut b = [0u8; 64];
    d.tick(0, &mut b).unwrap(); // the device's clock last moved at 0 and is not ticked while down
    up(&mut h, &mut d, 1, 2); // handshake "at" 5000 ms, but the clock still reads 0
    assert!(d.tick(5000, &mut b).unwrap().is_none(), "first tick after the handshake only starts the timers");
    assert_eq!(d.state(), State::Up);
    assert_eq!(tick_all(&mut d, 5001, 6999, 1), None);
    assert_eq!(tick_all(&mut d, 7000, 7010, 1), Some(7000), "loss is measured from the first tick");
}

#[test]
fn a_new_session_after_a_long_down_period_starts_fresh() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    up(&mut h, &mut d, 1, 2);
    let mut b = [0u8; 64];
    d.tick(0, &mut b).unwrap();
    assert_eq!(tick_all(&mut d, 1, 2100, 1), Some(2000));
    d.tick(3000, &mut b).unwrap();
    up(&mut h, &mut d, 3, 4); // the device's clock still reads 3000
                              // the first tick comes later than loss_ms after that stamp: it must arm, not report a loss
    assert!(d.tick(3000 + 2000 + 1, &mut b).unwrap().is_none());
    assert_eq!(d.state(), State::Up, "no flapping");
}

/// A minor-0 peer sends no heartbeat, so its silence says nothing: it is never dropped for it, and for that reason it
/// holds no channel that can put a radio on air.
#[test]
fn a_minor_zero_peer_is_never_dropped_for_silence_and_so_gets_no_radio_channel() {
    let mut d = Link::new(Role::Device, hb_cfg());
    let (mut b, mut r) = ([0u8; 2048], [0u8; 2048]);
    d.set_nonce(7);
    let n = hello_frame(base_hello(1), 1, &mut b); // base_hello speaks minor 0
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    let wired = Channel::Control.cap() | Channel::Diag.cap() | Channel::Backlight.cap();
    assert!(matches!(rx.event, Event::Up(e) if e.peer_minor == 0 && e.caps == wired), "{:?}", rx.event);
    let ack = decode(&r[..rx.reply]).unwrap();
    assert!(matches!(Control::decode(ack.payload), Some(Control::HelloAck { hello, .. }) if hello.caps == wired));
    let hdr = Header { major: 1, minor: 0, channel: Channel::Wifi, session: d.session(), seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, b"x", &mut b).unwrap();
    assert_eq!(d.on_frame(&b[..n], &mut r).unwrap_err(), Refusal::ChannelOff);
    assert!(d.tick(0, &mut b).unwrap().is_none());
    assert!(d.tick(5_000, &mut b).unwrap().is_none(), "no heartbeat to a minor-0 peer, no loss either");
    assert!(d.tick(500_000, &mut b).unwrap().is_none());
    assert_eq!(d.state(), State::Up);
}

#[test]
fn every_peer_that_holds_a_radio_channel_is_dropped_for_silence() {
    for minor in 0..=u8::MAX {
        let mut d = Link::new(Role::Device, Config { caps: u32::MAX, ..hb_cfg() });
        let (mut b, mut r) = ([0u8; 2048], [0u8; 2048]);
        d.set_nonce(7);
        let n = hello_frame(Hello { minor, caps: u32::MAX, ..base_hello(1) }, 1, &mut b);
        assert!(matches!(d.on_frame(&b[..n], &mut r).unwrap().event, Event::Up(_)));
        let radio = d.caps() & RADIO_CAPS;
        assert_eq!(radio, if minor == 0 { 0 } else { RADIO_CAPS }, "minor {minor}");
        d.tick(0, &mut b).unwrap();
        let lost = tick_all(&mut d, 1, 10_000, 1);
        assert_eq!(lost.is_some(), radio != 0, "minor {minor}");
    }
}

#[test]
fn a_device_that_requires_a_radio_refuses_a_minor_zero_host() {
    let mut d = Link::new(Role::Device, Config { required: Channel::Wifi.cap(), ..hb_cfg() });
    let (mut b, mut r) = ([0u8; 2048], [0u8; 2048]);
    let n = hello_frame(base_hello(1), 1, &mut b);
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, local: true, .. }));
}

#[test]
fn heartbeats_cannot_be_switched_off_between_minor_one_peers() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL)); // heartbeat_ms 0, loss_ms 0
    up(&mut h, &mut d, 1, 2);
    let mut b = [0u8; 64];
    assert!(h.tick(0, &mut b).unwrap().is_none());
    assert!(h.tick(crate::link::HEARTBEAT_DEFAULT_MS - 1, &mut b).unwrap().is_none());
    let rx = h.tick(crate::link::HEARTBEAT_DEFAULT_MS, &mut b).unwrap().unwrap();
    assert_eq!(rx.event, Event::Ack);
    assert!(rx.reply > 0);
    assert!(h.tick(1_000_000, &mut b).unwrap().is_some_and(|rx| rx.event == Event::Ack), "loss_ms 0 never drops");
}

#[test]
fn a_heartbeat_that_does_not_fit_is_an_error_and_changes_nothing() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    up(&mut h, &mut d, 1, 2);
    let mut small = [0u8; 4];
    assert!(h.tick(0, &mut small).unwrap().is_none());
    assert_eq!(h.tick(100, &mut small), Err(SendError::BufferTooSmall));
    let mut b = [0u8; 64];
    let rx = h.tick(100, &mut b).unwrap().unwrap();
    assert_eq!(d.on_frame(&b[..rx.reply], &mut [0u8; 8]).unwrap().event, Event::Ack);
}

#[test]
fn a_refused_hello_is_not_liveness_and_a_restart_forgets_the_peer_minor() {
    let (mut h, mut d) = pair_with(hb_cfg(), hb_cfg());
    up(&mut h, &mut d, 1, 2);
    let (mut b, mut r) = ([0u8; 2048], [0u8; 2048]);
    d.tick(0, &mut b).unwrap();
    d.tick(1900, &mut b).unwrap();
    let n = h.start(1, &mut b).unwrap(); // nonce 1 was accepted: the device refuses the replay
    assert_eq!(h.s.peer_minor, 0, "start clears what the old session knew");
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { local: true, .. }));
    assert_eq!(d.tick(2000, &mut b).unwrap().map(|rx| rx.event), Some(Event::PeerLost));
    // a refusal of the ACK on the host clears it too
    let (mut h2, _) = pair_with(Config { required: Channel::Hci.cap(), ..hb_cfg() }, hb_cfg());
    h2.start(5, &mut b).unwrap();
    let ack = Control::HelloAck {
        hello: Hello { nonce: 6, caps: Channel::Control.cap(), ..base_hello(6) },
        echo: 5,
        session: 9,
    };
    let mut body = [0u8; 48];
    let m = ack.encode(&mut body).unwrap();
    let hdr = Header { major: 1, minor: 1, channel: Channel::Control, session: 0, seq: 0, ack: 0, credit: 0 };
    let n = encode(&hdr, &body[..m], &mut r).unwrap();
    assert!(matches!(h2.on_frame(&r[..n], &mut b).unwrap().event, Event::Refused { local: true, .. }));
    assert_eq!((h2.state(), h2.s.peer_minor), (State::Down, 0));
}

#[test]
fn window_of_one_is_shared_and_window_of_two_keeps_a_control_slot() {
    let mk = |w: u16| {
        let c = Config { window: w, ..cfg(ALL) };
        let (mut h, mut d) = pair_with(c, c);
        up(&mut h, &mut d, 1, 2);
        (h, d)
    };
    let (mut b, mut r) = ([0u8; 2048], [0u8; 8]);
    // window 1: no room for a reserve, bulk and control take turns
    let (mut h, mut d) = mk(1);
    let n = h.send(Channel::Lora, b"x", &mut b).unwrap();
    d.on_frame(&b[..n], &mut r).unwrap();
    assert_eq!(h.send_control(&Control::IdentReq, &mut b), Err(SendError::WouldBlock(Block::Window)));
    carry(&mut d, &mut h, Channel::Lora);
    assert!(h.send_control(&Control::IdentReq, &mut b).is_ok());
    // window 2: one bulk frame, then bulk is blocked while control still goes
    let (mut h, mut d) = mk(2);
    let n = h.send(Channel::Lora, b"x", &mut b).unwrap();
    d.on_frame(&b[..n], &mut r).unwrap();
    assert_eq!(h.send(Channel::Wifi, b"x", &mut b), Err(SendError::WouldBlock(Block::Window)));
    let mut s = Scheduler::new();
    assert_eq!(s.pick(&h, Channel::Wifi.cap() | Channel::Control.cap()), Some(Channel::Control));
    let n = h.send_control(&Control::IdentReq, &mut b).unwrap();
    assert!(d.on_frame(&b[..n], &mut r).is_ok());
}

#[test]
fn a_minor_one_receiver_takes_a_full_window_from_a_real_minor_zero_sender() {
    let mut d = Link::new(Role::Device, cfg(ALL));
    let (mut b, mut r) = ([0u8; 2048], [0u8; 2048]);
    d.set_nonce(9);
    let n = hello_frame(base_hello(1), 1, &mut b); // a minor-0 host
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(e) if e.peer_minor == 0));
    let session = d.session();
    for (seq, channel) in (0..4u32).zip([Channel::Diag, Channel::Diag, Channel::Backlight, Channel::Backlight]) {
        let hdr = Header { major: 1, minor: 0, channel, session, seq, ack: 0, credit: 0 };
        let n = encode(&hdr, b"x", &mut b).unwrap();
        assert!(d.on_frame(&b[..n], &mut r).is_ok(), "frame {seq}: no reserve against a minor-0 sender");
    }
    let hdr = Header { major: 1, minor: 0, channel: Channel::Control, session, seq: 4, ack: 0, credit: 0 };
    let n = encode(&hdr, b"x", &mut b).unwrap();
    assert_eq!(d.on_frame(&b[..n], &mut r).unwrap_err(), Refusal::WindowOverflow, "the full window is still the limit");
}

#[test]
fn aging_survives_a_round_where_control_is_picked_and_bulk_is_window_blocked() {
    let (mut h, _d) = pair_with(big_cfg(), big_cfg());
    let mut d = _d;
    up(&mut h, &mut d, 1, 2);
    let mut s = Scheduler::new();
    let bulk = Channel::Wifi.cap() | Channel::Diag.cap();
    for _ in 0..10 {
        assert_eq!(s.pick(&h, bulk), Some(Channel::Wifi)); // diag is passed over and ages
    }
    let mut b = [0u8; 2048];
    for _ in 0..15 {
        h.send(Channel::Lora, b"x", &mut b).unwrap(); // the bulk window is full (16 less the reserve)
    }
    assert_eq!(s.pick(&h, Channel::Diag.cap() | Channel::Control.cap()), Some(Channel::Control));
    h.s.tx_acked = h.s.tx_next; // everything acked
    for i in 0..6 {
        assert_eq!(s.pick(&h, bulk), Some(Channel::Wifi), "pick {i}");
    }
    assert_eq!(s.pick(&h, bulk), Some(Channel::Diag), "diag kept its age through the blocked round");
}

#[test]
fn heartbeat_interval_is_capped_and_loss_must_outlast_two_of_them() {
    let ok = |loss_ms| Config { loss_ms, ..cfg(ALL) }.usable();
    let two = 2 * crate::link::HEARTBEAT_DEFAULT_MS;
    assert!(ok(0) && ok(two) && ok(two + 1));
    assert!(!ok(1) && !ok(two - 1), "a loss timeout under two default heartbeats could fire between two beats");
    let mut h = Link::new(Role::Host, Config { loss_ms: 500, ..cfg(ALL) });
    assert_eq!(h.start(1, &mut [0u8; 64]), Err(SendError::NotAllowed));
    // heartbeat_ms above the default is capped: the peer can rely on one every 1000 ms
    let slow = Config { heartbeat_ms: 60_000, ..cfg(ALL) };
    let (mut h, mut d) = pair_with(slow, slow);
    up(&mut h, &mut d, 1, 2);
    let mut b = [0u8; 64];
    assert!(h.tick(0, &mut b).unwrap().is_none());
    assert!(h.tick(crate::link::HEARTBEAT_DEFAULT_MS - 1, &mut b).unwrap().is_none());
    assert!(h.tick(crate::link::HEARTBEAT_DEFAULT_MS, &mut b).unwrap().is_some());
}

const NET_ALL: u32 = ALL | Channel::Net.cap();

#[test]
fn net_channel_carries_a_full_ethernet_frame_both_ways() {
    let (mut h, mut d) = up_pair(NET_ALL);
    let frame = vec![0x5Au8; crate::net::MAX_ETH];
    assert_eq!(xfer(&mut h, &mut d, Channel::Net, &frame), Ok(frame.clone()));
    assert_eq!(xfer(&mut d, &mut h, Channel::Net, &frame), Ok(frame.clone()));
    assert_eq!(h.send(Channel::Net, &vec![0u8; crate::net::MAX_ETH + 1], &mut [0u8; 2048]), Err(SendError::TooLarge));
}

#[test]
fn net_channel_stays_off_unless_both_ends_enable_it() {
    let (mut h, mut d) = pair_with(cfg(NET_ALL), cfg(ALL));
    up(&mut h, &mut d, 1, 2);
    assert_eq!(h.send(Channel::Net, &[0u8; 60], &mut [0u8; 2048]), Err(SendError::ChannelOff));
}

#[test]
fn net_credit_starvation_stalls_net_only_and_control_still_flows() {
    let (mut h, mut d) = up_pair(NET_ALL);
    let (mut buf, mut r) = ([0u8; 2048], [0u8; 128]);
    // two Net credits: both used while the device frees nothing
    for _ in 0..2 {
        let n = h.send(Channel::Net, &[0u8; 60], &mut buf).unwrap();
        d.on_frame(&buf[..n], &mut r).unwrap();
        // the device acks the frame (window) but grants no Net credit back
        let n = d.carrier(Channel::Net, &mut buf).unwrap_or(0);
        if n > 0 {
            h.on_frame(&buf[..n], &mut r).unwrap();
        }
    }
    assert!(matches!(h.send(Channel::Net, &[0u8; 60], &mut buf), Err(SendError::WouldBlock(_))));
    let n = h.send_control(&Control::IdentReq, &mut buf).unwrap();
    assert!(matches!(d.on_frame(&buf[..n], &mut r).unwrap().event, Event::Control(Control::IdentReq)));
    // a grant restores it
    d.grant(Channel::Net, 1).unwrap();
    let n = d.carrier(Channel::Net, &mut buf).unwrap();
    h.on_frame(&buf[..n], &mut r).unwrap();
    assert!(h.send(Channel::Net, &[0u8; 60], &mut buf).is_ok());
}

#[test]
fn net_ranks_below_wifi_and_above_diag() {
    let (h, _d) = up_pair(NET_ALL);
    let mut s = Scheduler::new();
    let c = |a: Channel, b: Channel| a.cap() | b.cap();
    assert_eq!(s.pick(&h, c(Channel::Wifi, Channel::Net)), Some(Channel::Wifi));
    assert_eq!(Scheduler::new().pick(&h, c(Channel::Net, Channel::Diag)), Some(Channel::Net));
}

/// A device built before minor 3 (the `c6rec` in flash, #899): its HELLO decoder takes only the 33-byte form and
/// answers a longer one with nothing.
fn legacy_device_takes(frame: &[u8]) -> bool {
    frame.get(crate::frame::HEADER_LEN..).is_some_and(|p| p.len() == 33)
}

#[test]
fn compat_hello_reaches_a_device_that_predates_minor_three() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    let n = h.start(1, &mut b).unwrap();
    assert!(!legacy_device_takes(&b[..n]), "the current HELLO is the longer form: a legacy device stays silent");
    h.set_compat(true);
    assert!(h.compat());
    d.set_nonce(2);
    let n = h.start(3, &mut b).unwrap();
    assert!(legacy_device_takes(&b[..n]), "the compat HELLO is the minor-2 form");
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(e) if e.peer_minor == COMPAT_MINOR));
    assert!(matches!(h.on_frame(&r[..rx.reply], &mut b).unwrap().event, Event::Up(_)));
    // only the minor-2 channels are granted: nothing of Net, Lora, Wifi or Hci is sent to a device that predates them
    assert_eq!(h.caps(), COMPAT_CAPS);
    assert_eq!(d.caps(), COMPAT_CAPS);
    assert_eq!(h.send(Channel::Net, b"x", &mut b), Err(SendError::ChannelOff));
    assert_eq!(h.send(Channel::Lora, b"x", &mut b), Err(SendError::ChannelOff));
    assert!(h.send(Channel::Diag, b"x", &mut b).is_ok());
    // off again: the next HELLO is the full contract
    h.set_compat(false);
    let n = h.start(4, &mut b).unwrap();
    assert!(!legacy_device_takes(&b[..n]));
}

#[test]
fn an_ack_to_a_compat_hello_may_not_grant_what_the_compat_hello_did_not_offer() {
    let (mut h, mut d) = pair_with(cfg(ALL), cfg(ALL));
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    h.set_compat(true);
    // the same device answers a full HELLO first, to get a full-contract ACK on the wire
    let mut full = Link::new(Role::Host, cfg(ALL));
    d.set_nonce(2);
    let n = full.start(3, &mut b).unwrap();
    let rx = d.on_frame(&b[..n], &mut r).unwrap();
    let full_ack = r[..rx.reply].to_vec();
    assert!(full.caps() == 0 && !full_ack.is_empty());
    // the compat host (nonce 3 too) is handed that full ACK: it grants Net, Lora, Wifi and Hci it never offered
    let n = h.start(3, &mut b).unwrap();
    assert!(n > 0);
    let rx = h.on_frame(&full_ack, &mut b).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, local: true, .. }), "{:?}", rx.event);
    assert_eq!(h.state(), State::Down);
}

/// #873: an end that does not offer CAP_BT is never sent BT_SET or BT_STATE, and refuses them if they come.
#[test]
fn the_bluetooth_switch_needs_both_ends_to_know_it() {
    use crate::msg::BtState;
    let (set, state) = (Control::BtSet { on: true }, Control::BtState(BtState::On));
    let mut b = [0u8; 2048];
    for (host, dev) in [(ALL, ALL | CAP_BT), (ALL | CAP_BT, ALL), (ALL, ALL)] {
        let (mut h, mut d) = pair_with(cfg(host), cfg(dev));
        up(&mut h, &mut d, 1, 2);
        assert_eq!((h.caps() & CAP_BT, d.caps() & CAP_BT), (0, 0));
        assert_eq!(h.send_control(&set, &mut b), Err(SendError::NotAllowed));
        assert_eq!(d.send_control(&state, &mut b), Err(SendError::NotAllowed));
        assert_eq!(h.send_bt_set(true, &mut b), Err(SendError::NotAllowed));
        // sent all the same, it is refused and changes nothing
        h.caps_for_test(ALL | CAP_BT);
        let n = h.send_control(&set, &mut b).unwrap();
        assert_eq!(d.on_frame(&b[..n], &mut [0u8; 8]), Err(Refusal::NotAllowed));
    }
    // a compat HELLO does not offer it either
    let (mut h, mut d) = pair_with(cfg(ALL | CAP_BT), cfg(ALL | CAP_BT));
    h.set_compat(true);
    up(&mut h, &mut d, 1, 2);
    assert_eq!(h.caps() & CAP_BT, 0);
}

#[test]
fn the_host_asks_for_bluetooth_and_the_device_says_what_is() {
    use crate::msg::BtState;
    let (set, state) = (Control::BtSet { on: true }, Control::BtState(BtState::Refused(2)));
    // the switch is there without the HCI channel: that is how an image without a controller can say so
    let (mut h, mut d) = pair_with(cfg(ALL | CAP_BT), cfg((ALL | CAP_BT) & !BT));
    up(&mut h, &mut d, 1, 2);
    let (mut b, mut r) = ([0u8; 2048], [0u8; 8]);
    let n = h.send_control(&set, &mut b).unwrap();
    assert_eq!(d.on_frame(&b[..n], &mut r).unwrap().event, Event::Control(set));
    for on in [false, true] {
        let n = h.send_bt_set(on, &mut b).unwrap();
        assert_eq!(d.on_frame(&b[..n], &mut r).unwrap().event, Event::Control(Control::BtSet { on }));
        d.grant(Channel::Control, 1).unwrap();
        let n = d.carrier(Channel::Control, &mut b).unwrap();
        h.on_frame(&b[..n], &mut r).unwrap();
    }
    let n = d.send_control(&state, &mut b).unwrap();
    assert_eq!(h.on_frame(&b[..n], &mut r).unwrap().event, Event::Control(state));
    assert_eq!(d.send_bt_set(true, &mut b), Err(SendError::NotAllowed));
    // neither end may play the other
    assert_eq!(d.send_control(&set, &mut b), Err(SendError::NotAllowed));
    assert_eq!(h.send_control(&state, &mut b), Err(SendError::NotAllowed));
}

#[test]
fn compat_is_a_host_setting_only() {
    let mut d = Link::new(Role::Device, cfg(ALL));
    d.set_compat(true);
    assert!(!d.compat());
}

fn unhex(h: &str) -> Vec<u8> {
    (0..h.len() / 2).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap()).collect()
}

/// The HELLO and HELLO_ACK frames of a3d3621c's `link/vectors/handshake.txt` (the build the `c6rec` in flash is made
/// from, #899), copied byte for byte. They are the contract a device of that age speaks, and they never change.
const LEGACY_HELLO: &str =
    "0102000021000000000000000000000000006e5cba400101023f00000000060400020002000200040004000200000044332211ddccbbaa";
const LEGACY_ACK: &str = "0102000027000000000000000000000000000b6d00a20201023f00000000060400020002000200040004000200000088776655ddccbbaa443322113be6";

#[test]
fn compat_hello_keeps_the_frozen_minor_two_layout_and_the_old_ack_brings_the_link_up() {
    let mut c = cfg(0x3F);
    c.credits = [2, 2, 2, 4, 4, 2, 0, 0];
    c.window = 4;
    c.max_frame = 1536;
    c.build_id = 0xAABB_CCDD;
    let mut h = Link::new(Role::Host, c);
    h.set_compat(true);
    let mut b = [0u8; 2048];
    let mut r = [0u8; 2048];
    let n = h.start(0x1122_3344, &mut b).unwrap();
    // the old HELLO offered channels 0..=5; the compat one offers only 0..=2 (COMPAT_CAPS), in the same 33-byte layout
    let old = unhex(LEGACY_HELLO);
    assert_eq!(n, old.len());
    let (a, o) = (&b[crate::frame::HEADER_LEN..n], &old[crate::frame::HEADER_LEN..]);
    assert_eq!(a.first(), o.first(), "HELLO type");
    assert_eq!((a.get(1..3), a.get(7..9)), (o.get(1..3), o.get(7..9)), "major, minor, max_frame");
    assert_eq!(a.get(a.len() - 8..), o.get(o.len() - 8..), "nonce and build id");
    assert_eq!(b.get(..2), old.get(..2), "header major and minor");
    // the old ACK grants channels 0..=5, which only the old full HELLO offered: to a compat host (offer 0..=2) it is a
    // mismatch and is refused (a real device answers a compat HELLO with the intersection)
    let ack = unhex(LEGACY_ACK);
    let rx = h.on_frame(&ack, &mut r).unwrap();
    assert!(matches!(rx.event, Event::Refused { reason: RefuseReason::Caps, local: true, .. }), "{:?}", rx.event);
    // to the host that sent that HELLO (the same nonce) it brings the link up
    let mut full = Link::new(Role::Host, c);
    full.start(0x1122_3344, &mut b).unwrap();
    let rx = full.on_frame(&ack, &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(e) if e.peer_minor == 2 && e.peer_build == 0xAABB_CCDD), "{:?}", rx.event);
    assert_eq!(full.state(), State::Up);
}

#[test]
fn a_current_device_still_takes_the_legacy_hello() {
    let mut d = Link::new(Role::Device, cfg(0x3F));
    d.set_nonce(0x5566_7788);
    let mut r = [0u8; 2048];
    let hello = unhex(LEGACY_HELLO);
    let rx = d.on_frame(&hello, &mut r).unwrap();
    assert!(matches!(rx.event, Event::Up(e) if e.peer_minor == 2));
}

#[test]
fn the_minor_two_hello_layout_is_frozen() {
    // The forward rule (#899): the minor-2 HELLO (33 bytes) is frozen and every later device accepts it; a host that is
    // not answered falls back to it. A device decodes a HELLO exactly, so a newer minor must not lengthen it again.
    let mut b = [0u8; 64];
    let n = Control::Hello(Hello { minor: 2, ..base_hello(1) }).encode(&mut b).unwrap();
    assert_eq!(n, 33);
    assert!(matches!(Control::decode(&b[..n]), Some(Control::Hello(h)) if h.minor == 2));
}
