//! Badges over the whole path: a connection has one, a refused connect has none, and the range ends in a refusal.
use super::*;

/// The last badge a connect may have (`Objects::BADGE_LAST`).
const END: u32 = u32::MAX - P as u32;

fn world() -> Sim {
    let mut s = Sim::new();
    s.services = [1 << id::ECHO | 1 << id::FS; P];
    s
}
fn connect(s: &mut Sim, p: usize, service: u16) -> isize {
    match s.connect(p, service, None) {
        Ok(()) => {
            s.settle();
            s.a0(p).unwrap()
        }
        Err(e) => e,
    }
}

#[test]
fn only_a_connection_that_is_made_takes_a_badge() {
    let mut s = world();
    for _ in 0..10 {
        assert_eq!(connect(&mut s, 1, id::FS), err::ENOENT, "nobody serves it");
    }
    assert_eq!(s.o.badges(), 0);
    let a = connect(&mut s, 1, id::ECHO);
    let b = connect(&mut s, 2, id::ECHO);
    assert_eq!((s.obj(1, a).badge, s.obj(2, b).badge), (1, 2));
}

/// Two connects at once: a refused one gives its badge back only while it is the last, so the other keeps its own.
#[test]
fn a_refused_connect_never_gives_back_what_another_has() {
    let mut s = world();
    s.connect(1, id::FS, None).unwrap();
    s.connect(2, id::ECHO, None).unwrap();
    s.settle();
    assert_eq!(s.a0(1), Some(err::ENOENT));
    let two = s.a0(2).unwrap();
    assert_eq!(s.obj(2, two).badge, 2);
    let one = connect(&mut s, 1, id::ECHO);
    assert_eq!(s.obj(1, one).badge, 3);
}

/// An app that had its part: its connects are refused, its connection goes on, another app connects as before, and so does
/// the next app in its place. Refused connects before that did not count.
#[test]
fn an_app_past_its_part_connects_no_more_until_its_next_life() {
    use crate::objects::APP_BADGES;
    let mut s = world();
    (0..10).for_each(|_| assert_eq!(connect(&mut s, 1, id::FS), err::ENOENT));
    let conn = connect(&mut s, 1, id::ECHO);
    for n in 1..APP_BADGES {
        let e = s.o.ep_create(1, &mut s.h);
        assert!(e > 0, "{n}: {e}");
        s.o.close(1, e as usize, &mut s.h);
        while let Some(n) = s.o.peek_notice() {
            s.o.ack_notice(n);
        }
    }
    assert_eq!(connect(&mut s, 1, id::ECHO), err::ENOSPC);
    s.call_on(1, conn, &[op::ECHO, 1], 8, (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(1), Some(0));
    assert!(connect(&mut s, 2, id::ECHO) > 0);
    s.kill(1);
    s.settle_notices();
    s.alive[1] = true;
    s.h.set_limit(1, PER_APP);
    assert!(connect(&mut s, 1, id::ECHO) > 0);
}

/// At the end a connect is refused with nothing held, and what is connected goes on.
#[test]
fn the_connect_after_the_last_badge_is_refused() {
    let mut s = world();
    s.o.carry_badges(END - 1);
    let last = connect(&mut s, 1, id::ECHO);
    assert_eq!(s.obj(1, last).badge, END);
    let (live, handles) = (s.o.live(), s.h.entries(2).count());
    for _ in 0..40 {
        assert_eq!(connect(&mut s, 2, id::ECHO), err::ENOSPC);
    }
    assert_eq!((s.o.live(), s.h.entries(2).count(), s.o.badges()), (live, handles, END));
    s.call_on(1, last, &[op::ECHO, 1], 8, (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(1), Some(0));
    assert_eq!(s.o.close(1, last as usize, &mut s.h), 0);
    s.settle_notices();
    assert_eq!(connect(&mut s, 1, id::ECHO), err::ENOSPC, "a closed connection gives its badge to nobody");
}

/// An endpoint handle that arrives takes a badge of its receiver's part, not of the sender's.
#[test]
fn an_endpoint_handle_that_arrives_counts_for_its_receiver() {
    let mut s = world();
    let (server, client) = (1, 2);
    let (e, to) = s.pair(server, client);
    let sent = s.o.ep_create(client, &mut s.h);
    let note = s.o.notify_create(client, &mut s.h);
    let before = s.o.drawn;
    for (handle, right) in [(sent, SEND), (note, SIGNAL)] {
        s.recv_on(server, e, 8).unwrap();
        s.settle();
        s.send_on(client, to, b"a", (handle as u32, right)).unwrap();
        s.settle();
        assert_eq!(s.a0(server), Some(0));
        assert_ne!(s.out(server)[1], 0, "the handle came with it");
        assert_eq!(s.o.drawn[server], before[server] + 1, "and only the endpoint takes a badge");
        assert_eq!(s.o.drawn[client], before[client]);
    }
}

/// An app that had its part still gets handles that carry no badge, in a message and in a reply. An endpoint handle is
/// EMFILE for it and stays with its sender.
#[test]
fn an_app_past_its_part_receives_every_handle_but_an_endpoint() {
    let mut s = world();
    let (server, client) = (1, 2);
    let (e, to) = s.pair(server, client);
    let ends = [s.o.ep_create(client, &mut s.h), s.o.ep_create(server, &mut s.h)];
    let notes = [s.o.notify_create(client, &mut s.h), s.o.notify_create(server, &mut s.h)];
    (s.o.drawn[server], s.o.drawn[client]) = (crate::objects::APP_BADGES, crate::objects::APP_BADGES);
    let last = s.o.badges();
    // the client's call brings a handle to the server, the server's reply one to the client
    for (theirs, ours, right, want) in
        [(notes[0], notes[1], SIGNAL, Some(0)), (ends[0], ends[1], SEND, Some(err::EMFILE))]
    {
        s.recv_on(server, e, 8).unwrap();
        s.settle();
        s.call_on(client, to, b"a", 8, (theirs as u32, right)).unwrap();
        s.settle();
        assert_eq!(s.a0(server), want, "the message");
        if want != Some(0) {
            assert!(s.c.lent(client).is_some(), "the handle stays with the message");
            s.timeout(client);
            s.settle();
            assert!(s.obj(client, theirs).kind == Kind::Endpoint, "and goes back when the call ends");
            s.call_on(client, to, b"a", 8, (0, 0)).unwrap();
            s.recv_on(server, e, 8).unwrap();
            s.settle();
        }
        let token = s.out(server)[4];
        s.reply(server, token, b"b", (ours as u32, right)).unwrap();
        s.settle();
        assert_eq!(s.a0(client), want, "the reply");
        s.refs_add_up().unwrap();
    }
    assert_eq!(s.obj(server, ends[1]).kind, Kind::Endpoint, "the refused reply's handle is its sender's again");
    assert_eq!(s.o.badges(), last);
}

/// A receive that waits when the range ends still gets the endpoint handle it was promised, with a badge of its own. A
/// later receive is promised none: the sender keeps the handle.
#[test]
fn a_waiting_receive_gets_its_handle_and_a_later_one_none() {
    let mut s = world();
    let (server, client) = (1, 2);
    let (e, to) = s.pair(server, client);
    let own = s.o.ep_create(client, &mut s.h);
    let second = s.o.ep_create(client, &mut s.h);
    s.recv_on(server, e, 8).unwrap();
    s.settle();
    s.o.carry_badges(END);
    s.send_on(client, to, b"a", (own as u32, SEND)).unwrap();
    s.settle();
    assert_eq!((s.a0(client), s.a0(server)), (Some(0), Some(0)));
    let got = s.out(server)[1] as isize;
    assert_eq!(s.obj(server, got).badge, END + 1);
    s.refs_add_up().unwrap();

    s.recv_on(server, e, 8).unwrap();
    s.settle();
    s.send_on(client, to, b"b", (second as u32, SEND)).unwrap();
    s.settle();
    assert_eq!(s.a0(server), Some(err::EMFILE), "as with a full table");
    assert!(s.c.lent(client).is_some(), "the handle stays with the message");
    assert_eq!(s.o.badges(), END + 1);
    s.refs_add_up().unwrap();
}
