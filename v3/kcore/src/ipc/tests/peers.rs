//! PEER_CLOSED for U-mode servers (#625, owner decision (A)): the notice, the ring's overflow into PEER_LOST and its
//! clearing, and a peer that ends in the middle of a CALL.
use super::*;
use lichen_abi::kobj::recv::{PEER_CLOSED, PEER_LOST};

/// The out-words of place `p`'s last answer as (len, badge, pid, flags).
fn notice(s: &Sim, p: usize) -> (u32, u32, u32, u32) {
    let [len, _, badge, pid, _, flags, _] = s.out(p);
    (len, badge, pid, flags)
}

/// A client that sent and ended: the server's next receive is a notice naming its badge and pid, then nothing.
#[test]
fn a_peer_that_ends_is_a_notice() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let badge = s.obj(1, client).badge;
    s.send_on(1, client, b"hi", (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(s.out(0)[5], 0, "a message, no flag");
    s.kill(1);
    s.settle();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(0));
    assert_eq!(notice(&s, 0), (0, badge, 0x101, PEER_CLOSED));
    let c = Call { ep: Some(s.obj(0, server)), recv_cap: 8, desc: 0x300, poll: true, ..Call::default() };
    s.syscall(0, CallKind::Recv, c, &[]).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::ETIMEDOUT), "one notice per peer");
}

/// A receiver already waiting gets the notice when the peer ends; the notice goes before a queued message.
#[test]
fn notices_go_first_and_wake_a_waiting_receiver() {
    let mut s = Sim::new();
    let (server, c1) = s.pair(0, 1);
    let d = s.o.dup(1, s.obj(1, c1), SEND, &mut s.h);
    let c2 = s.give(1, d, 2);
    s.send_on(1, c1, b"a", (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    s.send_on(2, c2, b"queued", (0, 0)).unwrap();
    s.settle();
    s.kill(1);
    s.settle();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(notice(&s, 0).3, PEER_CLOSED, "before the queued message");
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(&s.rx[0][..], b"queued");
    // and a waiting receiver is woken by the end itself
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    s.kill(2);
    s.settle();
    assert_eq!(notice(&s, 0).3, PEER_CLOSED);
}

/// Nine peers (one process, nine badges) on a ring of eight: the ninth is untracked; when they end, the first notice
/// carries PEER_LOST, the rest do not; the flag is cleared once read.
#[test]
fn ring_overflow_is_peer_lost_then_cleared() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let mut ends = std::vec![client];
    for _ in 0..crate::ipc::peers::PEER_RING {
        let d = s.o.dup(1, s.obj(1, client), SEND, &mut s.h);
        ends.push(d);
    }
    for &e in &ends {
        s.send_on(1, e, b"m", (0, 0)).unwrap();
        s.recv_on(0, server, 8).unwrap();
        s.settle();
        assert_eq!(s.a0(0), Some(0));
    }
    s.kill(1);
    s.settle();
    let mut flags = std::vec::Vec::new();
    for _ in 0..crate::ipc::peers::PEER_RING {
        s.recv_on(0, server, 8).unwrap();
        s.settle();
        flags.push(notice(&s, 0).3);
    }
    assert_eq!(flags[0], PEER_CLOSED | PEER_LOST, "the next notice says some were lost");
    assert!(flags[1..].iter().all(|&f| f == PEER_CLOSED), "cleared once read: {flags:?}");
    let c = Call { ep: Some(s.obj(0, server)), recv_cap: 8, desc: 0x300, poll: true, ..Call::default() };
    s.syscall(0, CallKind::Recv, c, &[]).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::ETIMEDOUT), "8 tracked, 8 notices, the ninth only as PEER_LOST");
}

/// PEER_LOST alone: the untracked peer ends while every tracked one lives.
#[test]
fn peer_lost_alone() {
    let mut s = Sim::new();
    let (server, c1) = s.pair(0, 1);
    let mut ends = std::vec![c1];
    for _ in 1..crate::ipc::peers::PEER_RING {
        let d = s.o.dup(1, s.obj(1, c1), SEND, &mut s.h);
        ends.push(d);
    }
    let d = s.o.dup(1, s.obj(1, c1), SEND, &mut s.h);
    let c2 = s.give(1, d, 2);
    for &e in &ends {
        s.send_on(1, e, b"m", (0, 0)).unwrap();
        s.recv_on(0, server, 8).unwrap();
        s.settle();
    }
    s.send_on(2, c2, b"x", (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    s.kill(2);
    s.settle();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(notice(&s, 0), (0, 0, 0, PEER_LOST));
}

/// A peer that ends in the middle of a CALL the server received: the call is withdrawn, the server's REPLY with its
/// token answers EBADF, and its next receive is the peer's notice.
#[test]
fn a_peer_that_ends_mid_call() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    s.call_on(1, client, b"q", 8, (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    let token = s.out(0)[4];
    s.kill(1);
    s.settle();
    s.reply(0, token, b"late", (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::EBADF), "the token died with the call");
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(notice(&s, 0).3, PEER_CLOSED);
    assert_eq!(s.requests, s.wire.answers);
}
