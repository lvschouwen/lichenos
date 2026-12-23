//! EP_SIGNAL (#876): a service in its own process signals a client. Who may, whom it reaches, and that a client gets one
//! signal at most until its next call, whatever the service does.
use super::*;
use std::collections::BTreeMap;

const SVC: usize = 0;
const A: usize = 1;
const B: usize = 2;
/// The process the kernel bound FS to (`bound_world`).
const SERVICE: Caller = Caller { pid: 0x100, caps: 0, badge: 0, tag: 0, services: 0, system: true };

fn who(p: usize, badge: u32) -> Caller {
    Caller { pid: 0x100 + p as u32, badge, services: 1 << id::FS | 1 << id::ECHO, ..Caller::default() }
}
/// What went to the client hart since the last look: the answers and the signalled connections.
fn drain(w: &mut Wire) -> (Vec<(usize, isize)>, Vec<u32>) {
    let (mut a, mut s) = (Vec::new(), Vec::new());
    for m in w.back.drain(..) {
        match m {
            ToClient::Answer(p, x) => a.push((p, x.a0)),
            ToClient::Signal(c) => s.push(c),
        }
    }
    (a, s)
}
fn open(r: &mut Router<P>, w: &mut Wire, p: usize, badge: u32) -> u32 {
    r.request(p, who(p, badge), Req::Connect { service: id::FS, badge }, &mut NoServices, w);
    let a0 = drain(w).0.pop().expect("answered").1;
    assert!(a0 > 0, "connected: {a0}");
    a0 as u32
}
/// The client's next call on `conn`, which the service reads (after the notices that wait).
fn talk(r: &mut Router<P>, w: &mut Wire, p: usize, badge: u32, conn: u32) {
    let send = Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None };
    r.request(p, who(p, badge), send, &mut NoServices, w);
    while r.parked(p) {
        read(r, w);
    }
}
fn read(r: &mut Router<P>, w: &mut Wire) {
    r.request(SVC, SERVICE, Req::Recv { id: EP, rx: Rx { poll: true, ..RX } }, &mut NoServices, w);
}
/// A connection the service heard from.
fn heard(r: &mut Router<P>, w: &mut Wire, p: usize, badge: u32) -> u32 {
    let conn = open(r, w, p, badge);
    talk(r, w, p, badge, conn);
    drain(w);
    conn
}
/// EP_SIGNAL by process `by` at place `p`: its answer, and the connections signalled with it.
fn signal_as(r: &mut Router<P>, w: &mut Wire, p: usize, by: Caller, ep: u32, badge: u32) -> (isize, Vec<u32>) {
    drain(w);
    r.request(p, by, Req::Signal { id: ep, badge }, &mut NoServices, w);
    let (a, s) = drain(w);
    assert_eq!(a.len(), 1, "one answer, at once");
    assert_eq!(a[0].0, p);
    (a[0].1, s)
}
fn signal(r: &mut Router<P>, w: &mut Wire, badge: u32) -> (isize, Vec<u32>) {
    signal_as(r, w, SVC, SERVICE, EP, badge)
}

/// The client is signalled over its own connection, once until its next call; that call lets the next one through.
#[test]
fn a_client_gets_one_signal_until_its_next_call() {
    let (mut r, mut w) = bound_world();
    let (a, _b) = (heard(&mut r, &mut w, A, 10), heard(&mut r, &mut w, B, 20));
    assert_eq!(signal(&mut r, &mut w, 10), (0, vec![a]));
    assert_eq!(signal(&mut r, &mut w, 10), (0, vec![]), "it has one it did not act on");
    talk(&mut r, &mut w, A, 10, a);
    // what the service had after the first signal is not lost: the call lets that one out
    r.poll(&mut NoServices, &mut w);
    assert_eq!(drain(&mut w).1, [a]);
    talk(&mut r, &mut w, A, 10, a);
    r.poll(&mut NoServices, &mut w);
    assert_eq!(drain(&mut w).1, [], "nothing new, nothing sent");
    assert_eq!(signal(&mut r, &mut w, 10), (0, vec![a]));
}

/// Only the process the kernel bound to the endpoint may signal over it.
#[test]
fn nobody_but_the_bound_process_signals() {
    let (mut r, mut w) = bound_world();
    heard(&mut r, &mut w, A, 10);
    let (app, own) = (who(B, 0), 0x0103);
    assert_eq!(signal_as(&mut r, &mut w, B, app, own, 10), (err::EPERM, vec![]), "an app's own endpoint");
    assert_eq!(signal_as(&mut r, &mut w, B, app, EP, 10), (err::EPERM, vec![]), "the service's, passed on to an app");
    let next = Caller { pid: 0x200, ..SERVICE };
    assert_eq!(signal_as(&mut r, &mut w, SVC, next, EP, 10), (err::EPERM, vec![]), "a later process in the place");
    assert_eq!(signal_as(&mut r, &mut w, B, SERVICE, EP, 10), (err::EPERM, vec![]), "another place");
    for ep in [0, EP + 0x100, CONN_BIT | 0x100] {
        assert_eq!(signal_as(&mut r, &mut w, SVC, SERVICE, ep, 10), (err::EPERM, vec![]), "endpoint {ep:#x}");
    }
    r.ep_closed(EP, &mut w);
    assert_eq!(signal(&mut r, &mut w, 10).0, err::EPERM, "the endpoint is closed: no service any more");
}

/// A service that still runs when its successor is bound (`bind_replacing`) signals nobody any more, not over its own
/// endpoint and not over the new one; the successor reaches its own clients only.
#[test]
fn a_replaced_service_that_still_runs_signals_nobody() {
    let (mut r, mut w) = bound_world();
    heard(&mut r, &mut w, A, 10);
    assert_eq!(signal(&mut r, &mut w, 10).0, 0);
    let (next, place, new_ep) = (Caller { pid: 0x103, ..SERVICE }, 3, 0x0303);
    assert!(r.bind_replacing(id::FS, new_ep, place, next.pid, &mut NoServices, &mut w));
    assert_eq!(signal(&mut r, &mut w, 10), (err::EPERM, vec![]), "its old client");
    assert_eq!(signal_as(&mut r, &mut w, SVC, SERVICE, new_ep, 10), (err::EPERM, vec![]));
    assert_eq!(signal_as(&mut r, &mut w, place, next, new_ep, 10), (err::ENOENT, vec![]), "not the successor's client");
    let conn = open(&mut r, &mut w, B, 20);
    let send = Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None };
    r.request(B, who(B, 20), send, &mut NoServices, &mut w);
    r.request(place, next, Req::Recv { id: new_ep, rx: RX }, &mut NoServices, &mut w);
    assert!(!r.parked(B), "the successor heard from it");
    assert_eq!(signal(&mut r, &mut w, 20), (err::EPERM, vec![]), "the new client is not the old service's");
    assert_eq!(signal_as(&mut r, &mut w, place, next, new_ep, 20), (0, vec![conn]));
}

/// A badge that is no client the service knows is ENOENT: none at all, another service's, one that never sent it anything.
#[test]
fn only_a_client_the_service_heard_from_is_signalled() {
    let (mut r, mut w) = bound_world();
    let other = 0x0103;
    assert!(r.bind_service(id::ECHO, other, 3, 0x103));
    r.request(B, who(B, 20), Req::Connect { service: id::ECHO, badge: 20 }, &mut NoServices, &mut w);
    let theirs = drain(&mut w).0.pop().expect("answered").1 as u32;
    let send = Req::Send { id: theirs, len: 0, moved: Moved::NONE, call: None };
    r.request(B, who(B, 20), send, &mut NoServices, &mut w);
    r.request(3, who(3, 0), Req::Recv { id: other, rx: RX }, &mut NoServices, &mut w);
    assert!(!r.parked(B), "the other service heard from it");
    let quiet = open(&mut r, &mut w, A, 10);
    for badge in [0, 1, u32::MAX, 20, 10, quiet] {
        assert_eq!(signal(&mut r, &mut w, badge), (err::ENOENT, vec![]), "badge {badge:#x}");
    }
    assert_eq!(signal_as(&mut r, &mut w, 3, who(3, 0), other, 20), (0, vec![theirs]), "its own service may");
    talk(&mut r, &mut w, A, 10, quiet);
    assert_eq!(signal(&mut r, &mut w, 10), (0, vec![quiet]), "now it knows it");
}

/// A closed connection is ENOENT, before the service read of it and after; so is its badge once a new client has its
/// place, and that client gets nothing.
#[test]
fn an_old_badge_never_reaches_the_client_that_has_its_place() {
    let (mut r, mut w) = bound_world();
    let old = heard(&mut r, &mut w, A, 10);
    r.disconnect(old, &mut NoServices, &mut w);
    assert_eq!(signal(&mut r, &mut w, 10).0, err::ENOENT, "its notice still waits");
    read(&mut r, &mut w);
    assert_eq!(signal(&mut r, &mut w, 10).0, err::ENOENT);
    let new = heard(&mut r, &mut w, B, 11);
    assert_eq!(new & 0xFF, old & 0xFF, "the same place in the table");
    assert_eq!(signal(&mut r, &mut w, 10), (err::ENOENT, vec![]));
    assert_eq!(signal(&mut r, &mut w, 11), (0, vec![new]));
}

/// A client that ends with a signal waiting for room: nothing is sent for it any more once its connection is closed, and
/// from its end on the service gets ENOENT, also while its notice waits.
#[test]
fn a_client_that_ends_takes_its_waiting_signal_along() {
    let (mut r, mut w) = bound_world();
    let a = heard(&mut r, &mut w, A, 10);
    w.no_signals = true;
    assert_eq!(signal(&mut r, &mut w, 10), (0, vec![]), "no room: accepted, it waits");
    assert!(r.signals_pending());
    r.ended(A, &mut NoServices, &mut w);
    assert_eq!(signal(&mut r, &mut w, 10).0, err::ENOENT, "ended, its handles not closed yet");
    r.disconnect(a, &mut NoServices, &mut w);
    assert!(!r.signals_pending(), "nothing keeps core 0 trying");
    w.no_signals = false;
    r.poll(&mut NoServices, &mut w);
    read(&mut r, &mut w);
    let new = heard(&mut r, &mut w, B, 11);
    assert_eq!(new & 0xFF, a & 0xFF, "its place, a new client");
    r.poll(&mut NoServices, &mut w);
    assert_eq!(drain(&mut w).1, [], "which is not signalled for it");
}

/// A service that ends with a signal waiting: the client gets one signal, finds the service gone with its next call, and
/// the service's next life cannot signal the old connection.
#[test]
fn a_service_that_ends_leaves_its_client_one_signal() {
    let (mut r, mut w) = bound_world();
    let a = heard(&mut r, &mut w, A, 10);
    w.no_signals = true;
    assert_eq!(signal(&mut r, &mut w, 10), (0, vec![]));
    r.ended(SVC, &mut NoServices, &mut w);
    w.no_signals = false;
    r.poll(&mut NoServices, &mut w);
    r.poll(&mut NoServices, &mut w);
    assert_eq!(drain(&mut w).1, [a]);
    let ep = EP + 0x100;
    assert!(r.bind_service(id::FS, ep, SVC, 0x200));
    let next = Caller { pid: 0x200, ..SERVICE };
    assert_eq!(signal_as(&mut r, &mut w, SVC, next, ep, 10), (err::ENOENT, vec![]));
    let send = Req::Send { id: a, len: 0, moved: Moved::NONE, call: None };
    r.request(A, who(A, 10), send, &mut NoServices, &mut w);
    assert_eq!(drain(&mut w).0, [(A, err::EPIPE)]);
}

/// A service that signals one client without a pause: one message to the client hart in all, and the other client's calls
/// and signals go as if it did not.
#[test]
fn a_service_that_signals_in_a_loop_costs_nobody_else_anything() {
    let (mut r, mut w) = bound_world();
    let (a, b) = (heard(&mut r, &mut w, A, 10), heard(&mut r, &mut w, B, 20));
    let (mut to_a, mut to_b) = (0, 0);
    for n in 0..1000 {
        for c in signal(&mut r, &mut w, 10).1 {
            assert_eq!(c, a);
            to_a += 1;
        }
        if n % 100 == 0 {
            to_b += (signal(&mut r, &mut w, 20) == (0, vec![b])) as u32;
            talk(&mut r, &mut w, B, 20, b);
        }
    }
    assert_eq!((to_a, to_b), (1, 10));
}

/// Both halves, as the kernel runs them: the client's own bit is raised, no other; a client that bound none is accepted
/// with the same answer and nothing happens; the service's handle must hold the receive end.
#[test]
fn the_bit_is_the_one_the_client_bound() {
    let mut s = Sim::new();
    s.services = [1 << id::FS; P];
    let e = s.o.ep_create(SVC, &mut s.h);
    let ep = s.o.ep_id(s.obj(SVC, e).object);
    assert!(s.r.bind_service(id::FS, ep, SVC, 0x100));
    let n = s.o.notify_create(A, &mut s.h);
    s.connect(A, id::FS, Some((n, 5))).unwrap();
    s.connect(B, id::FS, None).unwrap();
    s.settle();
    let mut badge = [0; P];
    for p in [A, B] {
        let conn = s.a0(p).unwrap();
        s.recv_on(SVC, e, 8).unwrap();
        s.send_on(p, conn, b"hi", (0, 0)).unwrap();
        s.settle();
        badge[p] = s.out(SVC)[2];
    }
    let signal = |s: &mut Sim, p: usize, v: isize, badge: u32| {
        let c = Call { ep: Some(s.obj(p, v)), badge, ..Call::default() };
        s.syscall(p, CallKind::Signal, c, &[])?;
        s.settle();
        Ok::<isize, isize>(s.a0(p).unwrap())
    };
    let bits = |s: &mut Sim| s.o.event_wait(A, s.obj(A, n), 0, 0);
    assert_eq!(signal(&mut s, SVC, e, badge[B]), Ok(0), "no bit bound: accepted");
    assert_eq!(bits(&mut s), crate::objects::Step::Done(err::ETIMEDOUT), "and nothing happens");
    assert_eq!(signal(&mut s, SVC, e, badge[A]), Ok(0));
    assert_eq!(bits(&mut s), crate::objects::Step::Done(1 << 5));
    // an app's own endpoint, through the same call
    let own = s.o.ep_create(B, &mut s.h);
    assert_eq!(signal(&mut s, B, own, badge[A]), Ok(err::EPERM));
    // the client's end of the connection never gets that far
    let conn = s.h.entries(A).find(|o| o.kind == Kind::Endpoint).unwrap();
    let c = Call { ep: Some(conn), badge: badge[A], ..Call::default() };
    assert_eq!(s.syscall(A, CallKind::Signal, c, &[]), Err(err::EPERM));
    assert_eq!(bits(&mut s), crate::objects::Step::Done(err::ETIMEDOUT));
    assert_eq!(s.requests, s.wire.answers);
}

#[derive(Clone, Copy, Debug)]
enum Act {
    Open(usize),
    Talk(usize),
    Close(usize),
    End(usize),
    /// The service signals a badge it was given at some time.
    Signal(usize),
    Poll,
    Room(bool),
}
fn act() -> impl Strategy<Value = Act> {
    let k = any::<usize>();
    prop_oneof![
        3 => (1..P).prop_map(Act::Open),
        4 => k.prop_map(Act::Talk),
        1 => k.prop_map(Act::Close),
        1 => (1..P).prop_map(Act::End),
        6 => k.prop_map(Act::Signal),
        2 => Just(Act::Poll),
        1 => any::<bool>().prop_map(Act::Room),
    ]
}

proptest! {
    /// Any order of calls, ends and signals: a signal reaches only a connection the service asked for since that one's
    /// last signal, never one that is closed, at most one per call of the client; and none is lost.
    #[test]
    fn a_signal_reaches_the_client_it_names_and_no_other(acts in prop::collection::vec(act(), 1..200)) {
        let (mut r, mut w) = bound_world();
        // connection -> (place, badge); what the service knows of it: asked for, signalled since the last call
        let mut live: BTreeMap<u32, (usize, u32)> = BTreeMap::new();
        let (mut asked, mut sent): (BTreeMap<u32, bool>, BTreeMap<u32, bool>) = Default::default();
        let mut badges: Vec<(u32, u32)> = Vec::new();
        for a in acts {
            match a {
                Act::Open(p) => {
                    let badge = badges.len() as u32 + 1;
                    r.request(p, who(p, badge), Req::Connect { service: id::FS, badge }, &mut NoServices, &mut w);
                    let Some(&ToClient::Answer(_, Answer { a0, .. })) = w.back.back() else { panic!("answered") };
                    if a0 > 0 {
                        live.insert(a0 as u32, (p, badge));
                        badges.push((badge, a0 as u32));
                        talk(&mut r, &mut w, p, badge, a0 as u32);
                    }
                }
                Act::Talk(k) => if let Some((&c, &(p, badge))) = live.iter().nth(k % live.len().max(1)) {
                    talk(&mut r, &mut w, p, badge, c);
                    sent.insert(c, false);
                }
                Act::Close(k) => if let Some(c) = live.keys().nth(k % live.len().max(1)).copied() {
                    live.remove(&c);
                    r.disconnect(c, &mut NoServices, &mut w);
                }
                Act::End(p) => {
                    r.ended(p, &mut NoServices, &mut w);
                    let gone: Vec<u32> = live.iter().filter(|(_, v)| v.0 == p).map(|(&c, _)| c).collect();
                    for c in gone {
                        live.remove(&c);
                        r.disconnect(c, &mut NoServices, &mut w);
                    }
                }
                Act::Signal(k) => if !badges.is_empty() {
                    let (badge, c) = badges[k % badges.len()];
                    r.request(SVC, SERVICE, Req::Signal { id: EP, badge }, &mut NoServices, &mut w);
                    let Some(&ToClient::Answer(SVC, Answer { a0, .. })) = w.back.back() else { panic!("answered") };
                    prop_assert_eq!(a0, if live.contains_key(&c) { 0 } else { err::ENOENT });
                    if a0 == 0 { asked.insert(c, true); }
                }
                Act::Poll => r.poll(&mut NoServices, &mut w),
                Act::Room(yes) => w.no_signals = !yes,
            }
            for c in drain(&mut w).1 {
                prop_assert!(live.contains_key(&c), "{c:#x} is closed");
                prop_assert_eq!(asked.insert(c, false), Some(true), "nobody asked for it");
                prop_assert_ne!(sent.insert(c, true), Some(true), "a second one before its call");
            }
        }
        w.no_signals = false;
        r.poll(&mut NoServices, &mut w);
        for c in drain(&mut w).1 { asked.insert(c, false); sent.insert(c, true); }
        for c in live.keys() {
            let lost = asked.get(c) == Some(&true) && sent.get(c) != Some(&true);
            prop_assert!(!lost, "{c:#x} was asked for and never came");
        }
    }
}
