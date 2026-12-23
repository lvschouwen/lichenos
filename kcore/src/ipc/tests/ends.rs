//! The end of a client always reaches the service behind a bound id (#967): by name, once, however many connections it
//! had, and never as PEER_LOST, which costs every other client its state. And the share each client has of the
//! connections, those it left behind included.
use super::*;
use crate::objects::{CONN_QUOTA, ENDPOINT_MAX};
use lichen_abi::kobj::recv::{PEER_CLOSED, PEER_LOST};
use std::collections::BTreeSet;

/// The place the service runs at; its clients are at 1 to 3.
const SVC: usize = 0;
const HOME: usize = 1;
const APP: usize = 2;

fn who(p: usize, life: u32, badge: u32) -> Caller {
    let pid = life << 8 | p as u32;
    Caller { pid, badge, services: 1 << id::FS, system: p == HOME, ..Caller::default() }
}
fn open(r: &mut Router<P>, w: &mut Wire, who: Caller, p: usize) -> isize {
    r.request(p, who, Req::Connect { service: id::FS, badge: who.badge }, &mut NoServices, w);
    answers(w).pop().expect("answered").1.a0
}
/// One message over connection `conn`, taken by the service: false while a notice goes first.
fn talk(r: &mut Router<P>, w: &mut Wire, who: Caller, p: usize, conn: u32) {
    r.request(p, who, Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None }, &mut NoServices, w);
    let o = read(r, w).expect("the message");
    assert_eq!((o.badge, o.pid, o.flags & (PEER_CLOSED | PEER_LOST)), (who.badge, who.pid, 0));
}
/// The service's next receive, a poll.
fn read(r: &mut Router<P>, w: &mut Wire) -> Option<Out> {
    let rx = Rx { poll: true, ..RX };
    r.request(SVC, Caller::default(), Req::Recv { id: EP, rx }, &mut NoServices, w);
    answers(w).into_iter().find(|(p, _)| *p == SVC).expect("answered").1.out
}
/// `n` connections of place `p` that the service heard from, with the badges `first..`.
fn heard(r: &mut Router<P>, w: &mut Wire, p: usize, first: u32, n: u32) -> Vec<u32> {
    let mut ids = Vec::new();
    for badge in first..first + n {
        let c = who(p, 1, badge);
        let conn = open(r, w, c, p);
        assert!(conn > 0, "connection {badge}: {conn}");
        talk(r, w, c, p, conn as u32);
        ids.push(conn as u32);
    }
    ids
}
/// Every notice that waits: (badge, pid).
fn notices(r: &mut Router<P>, w: &mut Wire) -> Vec<(u32, u32)> {
    let mut got = Vec::new();
    while let Some(o) = read(r, w) {
        assert_eq!(o.flags, PEER_CLOSED, "a notice that names its client, none lost");
        got.push((o.badge, o.pid));
    }
    got
}

/// An app with as many connections as it may have ends: the service hears of each one, and of nobody else.
#[test]
fn the_end_of_an_app_with_many_connections_is_never_lost() {
    let (mut r, mut w) = bound_world();
    heard(&mut r, &mut w, HOME, 1, 1);
    let ids = heard(&mut r, &mut w, APP, 100, 10);
    r.ended(APP, &mut NoServices, &mut w);
    // the connections close after the end, some before the service read its notices and some after
    ids[..5].iter().for_each(|&c| r.disconnect(c, &mut NoServices, &mut w));
    let want: Vec<(u32, u32)> = (100..110).map(|b| (b, 1 << 8 | APP as u32)).collect();
    assert_eq!(notices(&mut r, &mut w), want);
    ids[5..].iter().for_each(|&c| r.disconnect(c, &mut NoServices, &mut w));
    assert!(read(&mut r, &mut w).is_none(), "each once");
    assert_eq!(r.connections(), 1, "Home's");
}

/// A waiting service is woken by the end itself.
#[test]
fn an_end_wakes_the_waiting_service() {
    let (mut r, mut w) = bound_world();
    heard(&mut r, &mut w, APP, 100, 2);
    r.request(SVC, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    assert!(r.parked(SVC));
    r.ended(APP, &mut NoServices, &mut w);
    let o = answers(&mut w).pop().expect("woken").1.out.unwrap();
    assert_eq!((o.badge, o.flags), (100, PEER_CLOSED));
    assert_eq!(notices(&mut r, &mut w), [(101, 1 << 8 | APP as u32)]);
}

/// Connections an app closed keep their slots until the service read of it, on the app's account: it gets no new ones
/// meanwhile, everybody else does.
#[test]
fn what_an_app_left_behind_counts_against_it_until_the_service_read_it() {
    let (mut r, mut w) = bound_world();
    let ids = heard(&mut r, &mut w, APP, 100, 10);
    ids.iter().for_each(|&c| r.disconnect(c, &mut NoServices, &mut w));
    assert_eq!(r.connections(), 0);
    assert_eq!(open(&mut r, &mut w, who(APP, 1, 200), APP), err::ENOSPC);
    let home = open(&mut r, &mut w, who(HOME, 1, 1), HOME);
    assert!(home > 0, "Home connects");
    assert_eq!(notices(&mut r, &mut w).len(), 10);
    assert!(open(&mut r, &mut w, who(APP, 1, 201), APP) > 0, "and so does the app now");
}

/// One app has its share, both apps together have theirs, and the system's processes find the rest free.
#[test]
fn apps_leave_the_system_its_connections() {
    let (mut r, mut w) = bound_world();
    let mut count = |p: usize, life: u32| {
        (0..CONN_MAX as u32).filter(|&b| open(&mut r, &mut w, who(p, life, life << 16 | b), p) > 0).count()
    };
    assert_eq!(count(APP, 1), CONN_QUOTA.proc);
    assert_eq!(count(3, 1), CONN_QUOTA.apps - CONN_QUOTA.proc, "the second app");
    assert_eq!(count(APP, 2), 0, "a new life in the place gets nothing on top");
    // four lives of system processes stand for the services and the core apps
    let system: usize = (1..=4).map(|life| count(HOME, life)).sum();
    assert_eq!(system, CONN_MAX - CONN_QUOTA.apps);
}

/// A service that ends with notices unread: its next life hears nothing of them, and their slots are free.
#[test]
fn unread_notices_go_with_the_service() {
    let (mut r, mut w) = bound_world();
    heard(&mut r, &mut w, APP, 100, 10);
    r.ended(APP, &mut NoServices, &mut w);
    r.ended(SVC, &mut NoServices, &mut w);
    for i in 0..CONN_MAX as u32 {
        r.disconnect(CONN_BIT | 1 << 8 | i, &mut NoServices, &mut w);
    }
    assert_eq!(r.connections(), 0);
    let ep = EP + 0x100;
    assert!(r.bind_service(id::FS, ep, SVC, 0x200));
    let rx = Rx { poll: true, ..RX };
    r.request(SVC, Caller::default(), Req::Recv { id: ep, rx }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::ETIMEDOUT);
    let again = (0..10).filter(|&b| open(&mut r, &mut w, who(APP, 1, 300 + b), APP) > 0).count();
    assert_eq!(again, 10);
}

/// #967: an endpoint entry reused more often than its generation counts never comes back under the id the router has
/// marked closed, whether connections or endpoints came and went in between.
#[test]
fn a_new_endpoint_is_never_taken_for_a_closed_one() {
    let mut s = Sim::new();
    let mut r: Router<P> = Router::new();
    let mut w = Wire::new();
    let mut o = Objects::<P>::new();
    let mut closed = [0u32; ENDPOINT_MAX];
    let mut ep = |o: &mut Objects<P>, r: &mut Router<P>| {
        let e = o.ep_create(0, &mut s.h);
        let at = s.h.get(0, e as usize).unwrap().object;
        let id = o.ep_id(at);
        assert_ne!(id, closed[at as usize], "the id the router knows as closed");
        r.request(
            1,
            Caller::default(),
            Req::Send { id, len: 0, moved: Moved::NONE, call: CALL },
            &mut NoServices,
            &mut w,
        );
        assert!(r.parked(1), "a call waits for the receiver");
        o.close(0, e as usize, &mut s.h);
        r.ep_closed(id, &mut w);
        o.ack_notice(Notice::EpClosed(id));
        assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::EPIPE);
        closed[at as usize] = id;
    };
    ep(&mut o, &mut r);
    for n in 1..=u16::MAX as u32 - 1 {
        let c = o.conn_hold(0, None).unwrap();
        o.conn_bind(c, 0, CONN_BIT | n, None);
        o.drop_ref(Obj { kind: Kind::Endpoint, rights: rights::CONNECT, object: c, badge: 0 });
        o.ack_notice(Notice::Disconnect(CONN_BIT | n));
    }
    for _ in 0..=u16::MAX as u32 + 1 {
        ep(&mut o, &mut r);
    }
}

#[derive(Clone, Copy, Debug)]
enum Act {
    Open(usize),
    /// A message over the k-th connection of the place, which the service reads (its notices first).
    Talk(usize, usize),
    Close(usize, usize),
    /// The place's process ends; the disconnects of its connections come after it, or later (`Late`).
    End(usize, bool),
    Late,
    Read,
}
fn act() -> impl Strategy<Value = Act> {
    let p = 1..P;
    prop_oneof![
        3 => p.clone().prop_map(Act::Open),
        4 => (p.clone(), any::<usize>()).prop_map(|(p, k)| Act::Talk(p, k)),
        2 => (p.clone(), any::<usize>()).prop_map(|(p, k)| Act::Close(p, k)),
        1 => (p, any::<bool>()).prop_map(|(p, l)| Act::End(p, l)),
        1 => Just(Act::Late),
        2 => Just(Act::Read),
    ]
}

proptest! {
    /// Any order of connects, messages, closes and ends: the service hears of the end of exactly the connections it got
    /// a message over, each once and by name, and every slot comes back.
    #[test]
    fn every_connection_heard_is_a_connection_ended(acts in prop::collection::vec(act(), 1..200)) {
        let (mut r, mut w) = bound_world();
        let mut open_: Vec<(usize, Caller, u32)> = Vec::new();
        let mut late: Vec<u32> = Vec::new();
        let (mut life, mut badge) = ([1u32; P], 0u32);
        let (mut told, mut due) = (BTreeSet::new(), BTreeSet::new());
        let mut hear = |r: &mut Router<P>, w: &mut Wire, due: &mut BTreeSet<u32>| -> Result<(), TestCaseError> {
            while let Some(o) = read(r, w) {
                if o.flags & PEER_CLOSED == 0 {
                    due.insert(o.badge);
                    continue;
                }
                prop_assert_eq!(o.flags, PEER_CLOSED);
                prop_assert!(told.insert(o.badge), "{} told twice", o.badge);
                prop_assert!(due.contains(&o.badge), "{} never heard from", o.badge);
            }
            Ok(())
        };
        for a in acts {
            let pick = |open_: &Vec<(usize, Caller, u32)>, p: usize, k: usize| {
                let mine: Vec<usize> = (0..open_.len()).filter(|&i| open_[i].0 == p).collect();
                (!mine.is_empty()).then(|| mine[k % mine.len()])
            };
            match a {
                Act::Open(p) => {
                    badge += 1;
                    let c = who(p, life[p], badge);
                    let conn = open(&mut r, &mut w, c, p);
                    if conn > 0 { open_.push((p, c, conn as u32)); }
                }
                Act::Talk(p, k) => if let Some(i) = pick(&open_, p, k) {
                    let (p, c, conn) = open_[i];
                    r.request(p, c, Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None }, &mut NoServices, &mut w);
                    hear(&mut r, &mut w, &mut due)?;
                }
                Act::Close(p, k) => if let Some(i) = pick(&open_, p, k) {
                    r.disconnect(open_.remove(i).2, &mut NoServices, &mut w);
                }
                Act::End(p, wait) => {
                    r.ended(p, &mut NoServices, &mut w);
                    life[p] += 1;
                    let gone: Vec<u32> = open_.iter().filter(|c| c.0 == p).map(|c| c.2).collect();
                    open_.retain(|c| c.0 != p);
                    if wait { late.extend(gone) } else { gone.iter().for_each(|&c| r.disconnect(c, &mut NoServices, &mut w)) }
                }
                Act::Late => late.drain(..).for_each(|c| r.disconnect(c, &mut NoServices, &mut w)),
                Act::Read => hear(&mut r, &mut w, &mut due)?,
            }
        }
        for p in 1..P { r.ended(p, &mut NoServices, &mut w); }
        for c in open_.iter().map(|c| c.2).chain(late) { r.disconnect(c, &mut NoServices, &mut w); }
        hear(&mut r, &mut w, &mut due)?;
        prop_assert_eq!(&told, &due, "heard from, and told of the end");
        prop_assert_eq!(r.connections(), 0);
        let again = (0..CONN_MAX as u32).filter(|&b| open(&mut r, &mut w, who(APP, 99, 1 << 20 | b), APP) > 0).count();
        prop_assert_eq!(again, CONN_QUOTA.proc, "every slot came back");
    }
}
