//! What the service waits for (#986): room in the kernel's queue, an answer, a deadline, a socket with something under way.

use super::*;
use core::cell::Cell;
use lichen_abi::err::{EAGAIN, ETIMEDOUT};

fn started(pc: PeerCfg) -> (Path, Sleeper) {
    let (mut p, mut s) = (path(pc), Sleeper::new());
    s.run(&mut p, 15_000);
    p.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
    (p, s)
}

/// Every IPv4 frame of protocol `proto` that we send is lost.
fn lose(p: &Path, proto: u8) {
    p.wire.borrow_mut().drop_to_peer =
        Some(Box::new(move |f: &[u8]| f.get(12..14) == Some(&[0x08, 0x00]) && f.get(23) == Some(&proto)));
}

const TCP: u8 = 6;
const UDP: u8 = 17;

/// 16 KB out and back on each of `each` connections of `apps` apps, with one frame per ms from the kernel to the C6 and one per
/// `air_ms` on: how long it takes, and the frames the kernel's queue dropped.
fn echoed(apps: u8, each: usize, air_ms: u64) -> (u64, u32) {
    const BYTES: usize = 16 * 1024;
    let (mut p, mut s) = started(PeerCfg { echo: 8, echo_buf: 16 * 1024, ..PeerCfg::default() });
    p.net.register_owner(OTHER, Caps::ALL, QUOTA).unwrap();
    let mut socks = std::vec::Vec::new();
    for o in [APP, OTHER].into_iter().take(apps.into()) {
        for _ in 0..each {
            let t = p.net.tcp_open(o, Family::V4).unwrap();
            p.net.at(p.now);
            p.net.tcp_connect(o, t, IpAddr::V4(ROUTER4), 7).unwrap();
            s.request(&mut p);
            s.run(&mut p, 100);
            assert_eq!(p.net.tcp_status(o, t).unwrap().phase, TcpPhase::Established);
            socks.push((o, t, 0usize, 0usize));
        }
    }
    p.air = Some(Air { ms: air_ms, ..Air::default() });
    let from = p.now;
    while socks.iter().any(|s| s.3 < BYTES) && p.now < from + 20_000 {
        for (o, t, sent, got) in &mut socks {
            while let Ok(n @ 1..) = p.net.tcp_send(*o, *t, &[7; 192][..192.min(BYTES - *sent)]) {
                *sent += n;
            }
            while let Ok(n @ 1..) = p.net.tcp_recv(*o, *t, &mut [0; 192]) {
                *got += n;
            }
        }
        s.request(&mut p);
        s.run(&mut p, 1);
    }
    let lost = p.svc.borrow().dropped().1;
    (p.now - from, lost)
}

/// Several senders have more to send than the kernel's queue holds: the rest waits with its socket. A frame lost there would
/// stand still for a second, until its repeat.
#[test]
fn what_the_kernels_queue_cannot_hold_waits_with_its_socket() {
    for (apps, each, air_ms, most) in [(1, 4, 1, 90), (2, 4, 1, 200), (2, 4, 3, 500), (2, 4, 8, 1200)] {
        let (ms, lost) = echoed(apps, each, air_ms);
        std::println!("{apps} apps x {each}, {air_ms} ms a frame: {ms} ms, {lost} lost");
        assert!(lost == 0 && ms <= most, "{apps} apps x {each}, {air_ms} ms a frame: {ms} ms, {lost} lost");
    }
}

/// Nothing signals that the queue has room again, so the service looks again soon, on every network.
#[test]
fn a_full_queue_brings_the_next_look_soon() {
    for pc in v4_only() {
        let (mut p, mut s) = started(PeerCfg { echo_buf: 16 * 1024, ..pc });
        let socks = [(); 3].map(|()| connected(&mut p, &mut s));
        // the C6 takes nothing
        p.air = Some(Air { ms: u64::MAX, held: [const { std::vec::Vec::new() }; 12].into(), ..Air::default() });
        for t in socks {
            assert_eq!(p.net.tcp_send(APP, t, &[7; 8192]), Ok(8192));
        }
        s.request(&mut p);
        assert_eq!(p.net.loop_sleep_ms(p.now, false), REST_MS);
        assert_eq!((p.svc.borrow().queued().1, p.svc.borrow().dropped().1), (TX_FRAMES - 2, 0));
    }
}

/// Answers `e` to the requests `f` picks.
fn answer(p: &Path, e: isize, mut f: impl FnMut(&wire_link::Request<'_>) -> bool + 'static) {
    *p.fail.borrow_mut() = Some(Box::new(move |r| f(r).then_some(e)));
}

/// "No room for the call" comes back at once: however often, it is the time without an answer that makes a lost link, and an
/// answer in between starts it again.
#[test]
fn only_time_without_an_answer_loses_the_link() {
    let (mut p, mut s) = started(PeerCfg::default());
    answer(&p, EAGAIN, |r| matches!(r, wire_link::Request::Status));
    for _ in 0..20 {
        s.request(&mut p);
    }
    s.run(&mut p, 900);
    *p.fail.borrow_mut() = None;
    s.run(&mut p, 100);
    answer(&p, EAGAIN, |r| matches!(r, wire_link::Request::Status));
    s.request(&mut p);
    s.run(&mut p, 900);
    assert_eq!((p.net.link_losses, p.net.status().link_up), (0, true));
    s.run(&mut p, 200);
    assert_eq!((p.net.link_losses, p.net.status().link_up), (1, false), "a second is enough");
}

/// The kernel had no room for the call that reads a frame: the frame does not lie there until the idle look.
#[test]
fn a_frame_whose_call_found_no_room_is_read_soon() {
    let (mut p, mut s) = started(PeerCfg::default());
    let t = connected(&mut p, &mut s);
    p.net.tcp_send(APP, t, b"hello").unwrap();
    s.request(&mut p);
    // fails once, when the echo is there to be read
    let (svc, mut left) = (p.svc.clone(), 1);
    p.fail.borrow_mut().replace(Box::new(move |r| {
        // the service is not borrowed while the call is on its way
        let there = matches!(r, wire_link::Request::RxRead { .. }) && svc.borrow().queued().0 > 0;
        (there && left > 0).then(|| {
            left -= 1;
            EAGAIN
        })
    }));
    s.run(&mut p, 10 + ASK_AGAIN_MS);
    assert_eq!(p.net.tcp_recv(APP, t, &mut [0; 32]), Ok(5));
}

/// A STATUS without an answer in time: no further call in this look, each could take as long.
#[test]
fn a_look_makes_one_call_that_runs_out_of_time() {
    let (mut p, mut s) = started(PeerCfg::default());
    let calls = Rc::new(Cell::new(0));
    let n = calls.clone();
    answer(&p, ETIMEDOUT, move |_| {
        n.set(n.get() + 1);
        true
    });
    s.request(&mut p);
    assert_eq!(calls.get(), 1);
    assert_eq!(p.net.loop_sleep_ms(p.now, false), ASK_AGAIN_MS);
    assert_eq!(p.net.loop_sleep_ms(p.now, true), REST_MS, "a client is still to be signalled");
}

/// The deadlines of a connect and of a lookup are named exactly, not left to a timer or a look near them.
#[test]
fn the_deadline_of_a_connect_and_of_a_lookup_is_the_next_wakeup() {
    let (mut p, mut s) = started(PeerCfg::default());
    lose(&p, TCP);
    let t = p.net.tcp_open(APP, Family::V4).unwrap();
    p.net.at(p.now);
    p.net.tcp_connect(APP, t, IpAddr::V4(ROUTER4), 7).unwrap();
    let end = p.now + p.net.cfg.connect_timeout_ms;
    s.request(&mut p);
    let ms = end - p.now - 100;
    s.run(&mut p, ms);
    p.net.poll(p.now);
    assert_eq!(p.net.next_wakeup(), Some(end));

    let (mut p, mut s) = started(PeerCfg { dns: names(), ..PeerCfg::default() });
    lose(&p, UDP);
    p.net.at(p.now);
    p.net.dns_query(APP, "v4.test", Family::V4).unwrap();
    let end = p.now + p.net.cfg.dns_timeout_ms;
    s.request(&mut p);
    let ms = end - p.now - 50;
    s.run(&mut p, ms);
    p.net.poll(p.now);
    assert_eq!(p.net.next_wakeup(), Some(end));
}

/// What counts as under way, one thing at a time; an idle connection is not.
#[test]
fn what_is_under_way() {
    let (mut p, mut s) = started(PeerCfg { v6: false, dns: names(), ..PeerCfg::default() });
    assert!(!p.net.under_way(), "nothing open");

    let idle = connected(&mut p, &mut s);
    assert!(!p.net.under_way(), "an idle connection");
    p.net.tcp_send(APP, idle, b"x").unwrap();
    s.request(&mut p);
    while p.net.dev.last_rx_ms != Some(p.now) {
        s.run(&mut p, 1);
    }
    assert!(p.net.under_way(), "a segment just came, its acknowledgement may be due");
    s.run(&mut p, 100);
    assert!(!p.net.under_way());

    p.net.dns_query(APP, "v4.test", Family::V4).unwrap();
    assert!(p.net.under_way(), "a lookup");
    s.request(&mut p);
    s.run(&mut p, 1000);
    assert!(!p.net.under_way());

    lose(&p, TCP);
    p.net.tcp_close(APP, idle).unwrap();
    s.request(&mut p);
    s.run(&mut p, 100);
    assert!(p.net.under_way(), "a close the peer has not answered");
    p.net.tcp_cancel(APP, idle).unwrap();
    s.request(&mut p);
    s.run(&mut p, 100);
    assert!(!p.net.under_way());

    let t = p.net.tcp_open(APP, Family::V4).unwrap();
    p.net.tcp_connect(APP, t, IpAddr::V4(ROUTER4), 7).unwrap();
    s.request(&mut p);
    s.run(&mut p, 100);
    assert!(p.net.under_way(), "a handshake");
    p.net.tcp_cancel(APP, t).unwrap();
    s.request(&mut p);
    assert!(!p.net.under_way());

    let u = p.net.udp_open(APP, Family::V4).unwrap();
    // nobody answers for this address, so the datagram waits for its neighbour
    p.net.udp_send_to(APP, u, IpAddr::V4(Ipv4Addr::from(u32::from(ROUTER4) + 77)), 7, b"x").unwrap();
    s.request(&mut p);
    s.run(&mut p, 100);
    assert!(p.net.under_way(), "a datagram that waits");
}
