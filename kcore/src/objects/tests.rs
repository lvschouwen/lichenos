//! Host tests of the kernel objects (#625): rights never widen, refusals, stale handles, timers, the endpoint and
//! connection records the IPC client keeps, and that a process end reclaims everything. The IPC state machine itself
//! is tested in `ipc`.
extern crate std;
use super::*;
use crate::handles::PER_APP;
use lichen_abi::calls::{TIMEOUT_FOREVER, TIMEOUT_POLL};
use lichen_abi::rights::{CONTROL, DUP, SEND, SIGNAL, WAIT};
use proptest::prelude::*;
use std::vec::Vec;

const N: usize = 4;

/// Records wakes and cancel requests.
struct Mock {
    woke: Vec<(usize, isize)>,
    cancels: Vec<usize>,
}
impl Mock {
    fn new() -> Self {
        Mock { woke: Vec::new(), cancels: Vec::new() }
    }
    fn woke(&mut self) -> Vec<(usize, isize)> {
        core::mem::take(&mut self.woke)
    }
}
impl Machine for Mock {
    fn wake(&mut self, p: usize, a0: isize) {
        self.woke.push((p, a0));
    }
    fn cancel(&mut self, p: usize) {
        self.cancels.push(p);
    }
}

struct World {
    o: Objects<N>,
    h: Handles<N>,
    m: Mock,
}
impl World {
    fn new() -> Self {
        let mut h = Handles::new();
        (0..N).for_each(|p| h.set_limit(p, PER_APP));
        World { o: Objects::new(), h, m: Mock::new() }
    }
    fn obj(&self, p: usize, v: isize) -> Obj {
        assert!(v > 0, "not a handle: {v}");
        self.h.get(p, v as usize).unwrap()
    }
}

#[test]
fn dup_narrows_and_needs_a_subset() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let d = w.o.dup(0, no, WAIT, &mut w.h);
    assert_eq!(w.obj(0, d).rights, WAIT);
    assert_eq!(w.o.dup(0, no, SEND, &mut w.h), err::EPERM, "not a Notify right the source holds");
    let wo = w.obj(0, d);
    assert_eq!(w.o.dup(0, wo, WAIT, &mut w.h), err::EPERM, "the copy holds no DUP");
    assert_eq!(w.o.live(), (1, 0, 0));
    assert_eq!(w.o.close(0, n as usize, &mut w.h), 0);
    assert_eq!(w.o.live(), (1, 0, 0), "the copy keeps it alive");
    assert_eq!(w.o.close(0, d as usize, &mut w.h), 0);
    assert_eq!(w.o.live(), (0, 0, 0));
    assert_eq!(w.o.close(0, d as usize, &mut w.h), err::EBADF, "stale after close");
    assert_eq!(w.o.usage(0), Usage::default());
}

#[test]
fn notify_wait_signal_and_timeout() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 0), Step::Done(err::ETIMEDOUT), "a poll with no bit");
    assert_eq!(w.o.signal(0, no, 0b101, &mut w.m), 0);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_FOREVER, 0), Step::Done(0b101));
    assert_eq!(w.o.signal(0, no, 1 << 24, &mut w.m), err::EINVAL, "outside NOTIFY_BITS");
    // two waiters: the oldest takes all bits
    assert_eq!(w.o.event_wait(2, no, TIMEOUT_FOREVER, 0), Step::Block);
    assert_eq!(w.o.event_wait(3, no, 100, 0), Step::Block);
    w.o.signal(0, no, 0b11, &mut w.m);
    assert_eq!(w.m.woke(), [(2, 0b11)]);
    w.o.expire(99, &mut w.m);
    assert!(w.m.woke().is_empty());
    w.o.expire(100, &mut w.m);
    assert_eq!(w.m.woke(), [(3, err::ETIMEDOUT)]);
    assert_eq!(w.o.wait_of(3), Wait::None);
}

#[test]
fn sleep_ends_at_its_deadline() {
    let mut w = World::new();
    assert_eq!(w.o.sleep(1, 0, 5), Step::Done(0));
    assert!(!w.o.pending());
    assert_eq!(w.o.sleep(1, 1000, 5), Step::Block);
    assert!(w.o.pending());
    w.o.expire(1004, &mut w.m);
    assert!(w.m.woke().is_empty());
    w.o.expire(1005, &mut w.m);
    assert_eq!(w.m.woke(), [(1, 0)]);
    assert!(!w.o.pending());
}

#[test]
fn timers_one_shot_periodic_and_past() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let ro = w.o.dup(0, no, WAIT, &mut w.h);
    let wait_only = w.obj(0, ro);
    assert_eq!(w.o.timer_create(0, no, 0, &mut w.h), err::EINVAL, "no bits");
    let _ = wait_only; // the gate refuses TIMER_CREATE on a WAIT-only handle (syscall tests)
    let t = w.o.timer_create(0, no, 0b10, &mut w.h);
    let to = w.obj(0, t);
    assert_eq!(to.rights, Kind::Timer.create());
    assert!(to.rights & CONTROL != 0);
    // one-shot at 50
    w.o.timer_set(0, to, 50, 0, 10, &mut w.m);
    w.o.expire(49, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 49), Step::Done(err::ETIMEDOUT));
    w.o.expire(50, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 50), Step::Done(0b10));
    w.o.expire(1000, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 1000), Step::Done(err::ETIMEDOUT), "fired once");
    // a past deadline fires at once; periodic re-arms, missed periods coalesce into one signal
    w.o.timer_set(0, to, 900, 100, 1000, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 1000), Step::Done(0b10));
    w.o.expire(1099, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 1099), Step::Done(err::ETIMEDOUT));
    w.o.expire(1450, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 1450), Step::Done(0b10), "three periods, one signal");
    w.o.expire(1499, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 1499), Step::Done(err::ETIMEDOUT), "next at 1500");
    // a waiter is woken by the timer
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_FOREVER, 1499), Step::Block);
    w.o.expire(1500, &mut w.m);
    assert_eq!(w.m.woke(), [(1, 0b10)]);
    w.o.timer_cancel(to);
    w.o.expire(5000, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 5000), Step::Done(err::ETIMEDOUT), "cancelled");
    // the timer holds its notification: closing every notify handle leaves it alive until the timer goes
    w.o.close(0, n as usize, &mut w.h);
    w.o.close(0, ro as usize, &mut w.h);
    assert_eq!(w.o.live(), (1, 1, 0));
    w.o.close(0, t as usize, &mut w.h);
    assert_eq!(w.o.live(), (0, 0, 0));
    assert_eq!(w.o.usage(0), Usage::default());
}

#[test]
fn next_period_coalesces() {
    assert_eq!(next_period(100, 0, 500), 100);
    assert_eq!(next_period(100, 10, 100), 110);
    assert_eq!(next_period(100, 10, 109), 110);
    assert_eq!(next_period(100, 10, 110), 120);
    assert_eq!(next_period(u64::MAX - 1, 10, u64::MAX), u64::MAX, "saturates");
}

/// An app endpoint owes EpClosed when its last RECV holder goes, and is reused only after the router heard it; its
/// router id changes with every reuse.
#[test]
fn endpoint_notices_and_generations() {
    let mut w = World::new();
    let e = w.o.ep_create(0, &mut w.h);
    let eo = w.obj(0, e);
    let id = w.o.ep_id(eo.object);
    let send = w.o.dup(0, eo, SEND, &mut w.h);
    assert_eq!(w.o.ep_route(eo.object), (0, true));
    assert_eq!(w.o.close(0, e as usize, &mut w.h), 0);
    assert_eq!(w.o.ep_route(eo.object), (0, false), "only a SEND holder left");
    assert_eq!(w.o.peek_notice(), Some(Notice::EpClosed(id)));
    w.o.close(0, send as usize, &mut w.h);
    assert_eq!(w.o.live(), (0, 0, 0));
    let mut h2 = Handles::<N>::new();
    h2.set_limit(1, 4);
    // still owed: the entry is not handed out again
    let e2 = w.o.ep_create(1, &mut h2);
    assert_ne!(h2.get(1, e2 as usize).unwrap().object, eo.object);
    w.o.ack_notice(Notice::EpClosed(id));
    assert_eq!(w.o.peek_notice(), None);
    let mut h3 = Handles::<N>::new();
    h3.set_limit(2, 32);
    let vals: Vec<isize> = (0..EP_MAX).map(|_| w.o.ep_create(2, &mut h3)).filter(|&v| v > 0).collect();
    let made: Vec<u16> = vals.iter().map(|&v| h3.get(2, v as usize).unwrap().object).collect();
    assert!(made.contains(&eo.object), "reusable after the ack");
    assert_ne!(w.o.ep_id(eo.object), id, "with a new id");
}

/// A connection: held while the connect is in flight, bound with its notification bit, signalled, and owing a
/// Disconnect when its last handle goes; a bit names one connection only.
#[test]
fn connections_bind_signal_and_disconnect() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let held = w.o.conn_hold(0, None).unwrap();
    assert!(w.o.bit_free(no.object, 3));
    w.o.conn_bind(held, 0, 0x4000_0105, Some((no.object, 3)));
    let c = w.h.create_badged(0, Kind::Endpoint, rights::CONNECT, held, 9);
    assert!(c > 0);
    assert!(!w.o.bit_free(no.object, 3), "EBUSY for a second connection on bit 3");
    assert_eq!(w.o.ep_route(held), (0x4000_0105, false));
    w.o.conn_signal(0x4000_0105, &mut w.m);
    assert_eq!(w.o.event_wait(0, no, TIMEOUT_POLL, 0), Step::Done(1 << 3));
    // the connection keeps its notification alive
    w.o.close(0, n as usize, &mut w.h);
    assert_eq!(w.o.live().0, 1);
    w.o.close(0, c as usize, &mut w.h);
    assert_eq!(w.o.live(), (0, 0, 0));
    assert_eq!(w.o.peek_notice(), Some(Notice::Disconnect(0x4000_0105)));
    w.o.ack_notice(Notice::Disconnect(0x4000_0105));
    assert_eq!(w.o.peek_notice(), None);
    assert_eq!(w.o.usage(0), Usage::default());
    // a held entry that never connected goes back
    let held = w.o.conn_hold(1, None).unwrap();
    w.o.conn_unhold(held);
    assert_eq!(w.o.conn_hold(1, None), Ok(held));
}

/// A router call's deadline asks for a cancel once and leaves the process waiting for the answer.
#[test]
fn a_remote_deadline_asks_for_a_cancel() {
    let mut w = World::new();
    w.o.wait_remote(2, 100, 0);
    assert!(w.o.pending());
    w.o.expire(100, &mut w.m);
    assert_eq!(w.m.cancels, [2]);
    assert!(w.m.woke().is_empty(), "the router answers, not the deadline");
    assert_eq!(w.o.wait_of(2), Wait::Remote);
    w.o.expire(1000, &mut w.m);
    assert_eq!(w.m.cancels, [2], "once");
    w.o.remote_done(2);
    assert_eq!(w.o.wait_of(2), Wait::None);
    w.o.wait_remote(1, TIMEOUT_FOREVER, 0);
    w.o.expire(u64::MAX, &mut w.m);
    assert_eq!(w.m.cancels, [2], "no deadline, no cancel");
}

#[derive(Clone, Debug)]
enum Op {
    Notify(usize),
    Ep(usize),
    Timer(usize, usize),
    Dup(usize, usize, u32),
    Close(usize, usize),
    End(usize),
    Expire(u16),
    Ack,
}

fn op() -> impl Strategy<Value = Op> {
    let p = 0..N;
    prop_oneof![
        p.clone().prop_map(Op::Notify),
        p.clone().prop_map(Op::Ep),
        (p.clone(), any::<usize>()).prop_map(|(a, b)| Op::Timer(a, b)),
        (p.clone(), any::<usize>(), 0..=rights::ALL).prop_map(|(a, b, c)| Op::Dup(a, b, c)),
        (p.clone(), any::<usize>()).prop_map(|(a, b)| Op::Close(a, b)),
        p.prop_map(Op::End),
        any::<u16>().prop_map(Op::Expire),
        Just(Op::Ack),
    ]
}

fn pick(live: &[(usize, usize)], p: usize, k: usize) -> Option<usize> {
    let mine: Vec<usize> = live.iter().filter(|&&(o, _)| o == p).map(|&(_, v)| v).collect();
    (!mine.is_empty()).then(|| mine[k % mine.len()])
}

proptest! {
    /// Any sequence of creates, dups, closes, timer runs, notices and process ends: every handle holds only rights
    /// its kind can hold and no more than what it came from; and once every process ended and the router heard every
    /// notice, every pool is empty and nobody is charged.
    #[test]
    fn rights_never_widen_and_ends_reclaim(ops in prop::collection::vec(op(), 1..120)) {
        let mut w = World::new();
        let mut live: Vec<(usize, usize)> = Vec::new();
        let mut now = 0u64;
        for o in ops {
            match o {
                Op::Notify(p) | Op::Ep(p) => {
                    let v = if matches!(o, Op::Notify(_)) { w.o.notify_create(p, &mut w.h) } else { w.o.ep_create(p, &mut w.h) };
                    if v > 0 { live.push((p, v as usize)); }
                }
                Op::Timer(p, k) => {
                    if let Some(v) = pick(&live, p, k)
                        && let Ok(no) = w.h.check(p, v, Some(Kind::Notify), SIGNAL) {
                            let t = w.o.timer_create(p, no, 1, &mut w.h);
                            if t > 0 {
                                live.push((p, t as usize));
                                let to = w.h.get(p, t as usize).unwrap();
                                w.o.timer_set(0, to, now + 5, 3, now, &mut w.m);
                            }
                        }
                }
                Op::Dup(p, k, want) => {
                    if let Some(v) = pick(&live, p, k)
                        && let Ok(src) = w.h.check(p, v, None, DUP) {
                            let d = w.o.dup(p, src, want, &mut w.h);
                            if d > 0 {
                                let got = w.h.get(p, d as usize).unwrap();
                                prop_assert_eq!(got.rights & !src.rights, 0, "widened by dup");
                                live.push((p, d as usize));
                            }
                        }
                }
                Op::Close(p, k) => {
                    if let Some(v) = pick(&live, p, k) {
                        prop_assert_eq!(w.o.close(p, v, &mut w.h), 0);
                        live.retain(|&x| x != (p, v));
                        prop_assert!(w.h.get(p, v).is_none());
                    }
                }
                Op::End(p) => {
                    w.o.release_proc(p, &mut w.h);
                    w.h.set_limit(p, PER_APP);
                    live.retain(|&(o, _)| o != p);
                    prop_assert_eq!(w.o.usage(p), Usage::default());
                }
                Op::Expire(d) => {
                    now += d as u64 % 20;
                    w.o.expire(now, &mut w.m);
                }
                Op::Ack => {
                    if let Some(n) = w.o.peek_notice() { w.o.ack_notice(n); }
                }
            }
            w.m.woke();
            for &(p, v) in &live {
                let o = w.h.get(p, v);
                prop_assert!(o.is_some(), "a live handle vanished");
                let o = o.unwrap();
                prop_assert_eq!(o.rights & !o.kind.valid(), 0);
                prop_assert_eq!(o.rights & rights::REVOKE, 0);
            }
        }
        for p in 0..N {
            w.o.release_proc(p, &mut w.h);
        }
        while let Some(n) = w.o.peek_notice() { w.o.ack_notice(n); }
        prop_assert_eq!(w.o.live(), (0, 0, 0), "every object reclaimed");
        for p in 0..N {
            prop_assert_eq!(w.o.usage(p), Usage::default());
            prop_assert_eq!(w.o.wait_of(p), Wait::None);
        }
    }
}

/// What the objects of `kind` a process can make, one call after the other.
fn make_all(w: &mut World, p: usize, mut one: impl FnMut(&mut World) -> isize) -> usize {
    w.h.set_limit(p, PER_APP);
    (0..PER_APP).filter(|_| one(w) > 0).count()
}

/// Every pool has a share per process and one for all apps together, so with two greedy apps alive the system still
/// makes its own (#967): endpoints for its services above all, which could not start again without one.
#[test]
fn apps_leave_the_system_its_part_of_every_pool() {
    let mut w = World::new();
    w.o.set_system(2, true);
    w.o.set_system(3, true);
    let ep = |w: &mut World, p: usize| make_all(w, p, |w| w.o.ep_create(p, &mut w.h));
    assert_eq!((ep(&mut w, 0), ep(&mut w, 1)), (ENDPOINT_QUOTA.proc, ENDPOINT_QUOTA.apps - ENDPOINT_QUOTA.proc));
    assert_eq!(w.o.ep_create(0, &mut w.h), err::ENOSPC);
    assert_eq!((ep(&mut w, 2), ep(&mut w, 3)), (ENDPOINT_QUOTA.proc, ENDPOINT_QUOTA.proc));
    assert_eq!(ENDPOINT_MAX - ENDPOINT_QUOTA.apps, 8, "twice the four services");

    let mut w = World::new();
    w.o.set_system(2, true);
    let note = |w: &mut World, p: usize| make_all(w, p, |w| w.o.notify_create(p, &mut w.h));
    assert_eq!((note(&mut w, 0), note(&mut w, 1)), (NOTIFY_QUOTA.proc, NOTIFY_QUOTA.apps - NOTIFY_QUOTA.proc));
    assert_eq!(note(&mut w, 2), NOTIFY_QUOTA.proc);

    let mut w = World::new();
    w.o.set_system(2, true);
    let timer = |w: &mut World, p: usize| {
        let n = w.o.notify_create(p, &mut w.h);
        let no = w.obj(p, n);
        make_all(w, p, |w| w.o.timer_create(p, no, 1, &mut w.h))
    };
    assert_eq!((timer(&mut w, 0), timer(&mut w, 1)), (TIMER_QUOTA.proc, TIMER_QUOTA.apps - TIMER_QUOTA.proc));
    assert_eq!(timer(&mut w, 2), TIMER_QUOTA.proc, "a core app");

    let mut w = World::new();
    w.o.set_system(2, true);
    w.o.set_system(3, true);
    let mut n = 0;
    let mut conn = |w: &mut World, p: usize| {
        make_all(w, p, |w| {
            n += 1;
            let Ok(c) = w.o.conn_hold(p, None) else { return err::ENOSPC };
            w.o.conn_bind(c, p, 0x4000_0000 | n, None);
            1
        })
    };
    assert_eq!((conn(&mut w, 0), conn(&mut w, 1)), (CONN_QUOTA.proc, CONN_QUOTA.apps - CONN_QUOTA.proc));
    assert_eq!((conn(&mut w, 2), conn(&mut w, 3)), (CONN_QUOTA.proc, CONN_QUOTA.proc));
}

/// What an app made and somebody else still holds after its end counts as an app's: a chain of short-lived apps gets no
/// further than two living ones.
#[test]
fn an_ended_apps_objects_still_count_as_an_apps() {
    let mut w = World::new();
    let mut kept = 0;
    for _ in 0..ENDPOINT_MAX {
        let e = w.o.ep_create(0, &mut w.h);
        if e <= 0 {
            break;
        }
        // place 1 holds it now, and place 0's process ends
        let (o, slot) = w.h.lend(0, e as usize).unwrap();
        w.h.unreserve(0, slot);
        let r = w.h.reserve(1).unwrap();
        w.h.fill(1, r, o.kind, o.rights, o.object, o.badge);
        w.o.release_proc(0, &mut w.h);
        w.h.set_limit(0, PER_APP);
        kept += 1;
    }
    assert_eq!(kept, ENDPOINT_QUOTA.apps);
    w.o.set_system(2, true);
    assert!(w.o.ep_create(2, &mut w.h) > 0, "the system's part is untouched");
}

/// A place belongs to an app until the loader says otherwise, also after a system process ran there.
#[test]
fn a_place_is_an_apps_unless_told() {
    let mut w = World::new();
    w.o.set_system(0, true);
    w.o.release_proc(0, &mut w.h);
    w.h.set_limit(0, PER_APP);
    w.h.set_limit(1, PER_APP);
    let made: usize = [0, 1].iter().map(|&p| make_all(&mut w, p, |w| w.o.ep_create(p, &mut w.h))).sum();
    assert_eq!(made, ENDPOINT_QUOTA.apps);
}

#[test]
fn badges_are_never_reused_across_a_reset() {
    let mut w = World::new();
    let a = w.o.ep_create(0, &mut w.h);
    let b1 = w.obj(0, a).badge;
    let last = w.o.badges();
    // the kernel's reset: init_at in place, then the counter carried (sched::Kernel::reset)
    // SAFETY: `w.o` is a valid, exclusive Objects.
    unsafe { Objects::init_at(&mut w.o) };
    w.o.carry_badges(last);
    let mut h = Handles::<N>::new();
    h.set_limit(0, 4);
    let b = w.o.ep_create(0, &mut h);
    assert!(h.get(0, b as usize).unwrap().badge > b1);
}

/// A badge is taken by a handle that is there: a create or dup refused for a full table, its rights or a full pool takes
/// none, and neither does a handle of another kind.
#[test]
fn a_refused_handle_takes_no_badge() {
    let mut w = World::new();
    let e = w.o.ep_create(0, &mut w.h);
    let (eo, last) = (w.obj(0, e), w.o.badges());
    assert_eq!(w.o.dup(0, eo, CONTROL, &mut w.h), err::EPERM);
    assert!(w.o.notify_create(0, &mut w.h) > 0);
    w.h.set_limit(0, 2);
    assert_eq!(w.o.dup(0, eo, SEND, &mut w.h), err::EMFILE);
    assert_eq!(w.o.ep_create(0, &mut w.h), err::EMFILE);
    assert_eq!(w.o.badges(), last);
    w.h.set_limit(0, 3);
    let d = w.o.dup(0, eo, SEND, &mut w.h);
    assert_eq!(w.obj(0, d).badge, last + 1);
}

/// An app has a part of the badges for each life: past it its own endpoints, dups and connects are refused, and nobody
/// else's. A new life starts at zero. A system process has no such limit.
#[test]
fn an_app_has_its_part_of_the_badges_and_no_more() {
    let mut w = World::new();
    w.o.set_system(2, true); // Home, or a service
    let ends: Vec<Obj> = (0..3)
        .map(|p| {
            let e = w.o.ep_create(p, &mut w.h);
            w.obj(p, e)
        })
        .collect();
    let round = |w: &mut World, p: usize| {
        let d = w.o.dup(p, ends[p], SEND, &mut w.h);
        if d > 0 {
            w.o.close(p, d as usize, &mut w.h)
        } else {
            d
        }
    };
    for p in [0, 2] {
        (1..APP_BADGES).for_each(|n| assert_eq!(round(&mut w, p), 0, "place {p}, {n}"));
    }
    let (last, live) = (w.o.badges(), w.o.live());
    assert_eq!(round(&mut w, 0), err::ENOSPC);
    assert_eq!(w.o.ep_create(0, &mut w.h), err::ENOSPC);
    assert_eq!(w.o.connect_badge(0), Err(err::ENOSPC));
    assert!(!w.o.badges_left(0), "nor is a receive promised an endpoint handle");
    assert_eq!((w.o.badges(), w.o.live()), (last, live), "nothing taken, nothing made");
    assert!(w.o.notify_create(0, &mut w.h) > 0, "what carries no badge goes on");
    assert_eq!(round(&mut w, 1), 0, "another app");
    assert_eq!(round(&mut w, 2), 0, "a system process past the same number");

    w.o.release_proc(0, &mut w.h);
    w.h.set_limit(0, PER_APP);
    assert!(w.o.ep_create(0, &mut w.h) > 0, "a new life");
    assert_eq!(w.o.drawn[0], 1, "which started at zero");
}

/// A second handle to a connection is the same connection: it has its badge and takes none, also when there is none left.
#[test]
fn a_dup_of_a_connection_keeps_its_badge() {
    let mut w = World::new();
    let badge = w.o.connect_badge(0).unwrap();
    let held = w.o.conn_hold(0, None).unwrap();
    w.o.conn_bind(held, 0, 0x4000_0101, None);
    let v = w.h.create_badged(0, Kind::Endpoint, rights::CONNECT, held, badge);
    let conn = w.obj(0, v);
    w.o.drawn[0] = APP_BADGES;
    let d = w.o.dup(0, conn, SEND, &mut w.h);
    assert_eq!((w.obj(0, d).badge, w.o.badges()), (badge, badge));
    assert_eq!(w.o.refs(Kind::Endpoint, held), 2);
}

/// At the end of the range an endpoint handle is refused and nothing is made; the count does not start over. What has
/// no badge goes on.
#[test]
fn at_the_last_badge_handles_are_refused() {
    let mut w = World::new();
    let e = w.o.ep_create(0, &mut w.h);
    let eo = w.obj(0, e);
    let end = u32::MAX - N as u32;
    w.o.carry_badges(end - 1);
    let last = w.o.ep_create(1, &mut w.h);
    assert_eq!(w.obj(1, last).badge, end);
    let live = w.o.live();
    for _ in 0..3 {
        assert_eq!(w.o.ep_create(1, &mut w.h), err::ENOSPC);
        assert_eq!(w.o.dup(0, eo, SEND, &mut w.h), err::ENOSPC);
        assert_eq!(w.o.connect_badge(1), Err(err::ENOSPC));
    }
    assert_eq!((w.o.live(), w.o.badges(), w.o.refs(Kind::Endpoint, eo.object)), (live, end, 1));
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    assert!(w.o.dup(0, no, WAIT, &mut w.h) > 0);
    assert_eq!(w.o.close(1, last as usize, &mut w.h), 0);
    assert_eq!(w.o.ep_create(1, &mut w.h), err::ENOSPC, "a closed handle gives no badge back");
}

#[test]
fn init_at_is_new() {
    let mut w = World::new();
    w.o.ep_create(0, &mut w.h);
    let b = w.o.badges();
    // SAFETY: `w.o` is a valid, exclusive Objects.
    unsafe { Objects::init_at(&mut w.o) };
    assert_eq!(w.o.live(), (0, 0, 0));
    assert_eq!(w.o.usage(0), Usage::default());
    w.o.carry_badges(b);
    assert_eq!(w.o.badges(), b);
}

/// rev-627-abi M1: a created handle holds exactly `Kind::create()`, which the SDK assumes.
#[test]
fn created_handles_hold_kind_create() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let e = w.o.ep_create(0, &mut w.h);
    let no = w.obj(0, n);
    let t = w.o.timer_create(0, no, 1, &mut w.h);
    for (v, k) in [(n, Kind::Notify), (e, Kind::Endpoint), (t, Kind::Timer)] {
        let o = w.obj(0, v);
        assert_eq!((o.kind, o.rights), (k, k.create()));
    }
}

/// #766 audit: one EVENT_WAIT already waits on several independent sources (a timer, a service connection's bit, a
/// peer's NOTIFY_SIGNAL such as a shutdown request). The word is level-triggered, so a source that fires between
/// the app's check and its wait is not lost, and bounded: any number of signals is one word, no queue to overflow.
/// #903: what a wait takes counts as waited for only when somebody else raised some of it.
#[test]
fn an_event_the_waiter_raised_itself_is_told_apart_from_everybody_elses() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let t = w.o.timer_create(0, no, 1 << 1, &mut w.h);
    let to = w.obj(0, t);
    let e = w.o.ep_create(0, &mut w.h);
    let eo = w.obj(0, e);
    let held = w.o.conn_hold(0, None).unwrap();
    w.o.conn_bind(held, 0, 0x4000_0105, Some((no.object, 3)));
    let take = |w: &mut World| {
        let others = w.o.from_others(0, no);
        (w.o.event_wait(0, no, 20_000, 20), others)
    };
    assert!(!w.o.from_others(0, no), "nothing is pending");
    // its own doing: a signal, a timer set to a moment already past, an endpoint bound
    w.o.signal(0, no, 1 << 5, &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1 << 5), false));
    w.o.timer_set(0, to, 10, 50, 20, &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1 << 1), false));
    w.o.ep_bind(0, eo, Some((no, 4)), &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1 << 4), false));
    // everybody else's: the same timer when it runs out, a service, another process
    w.o.expire(60, &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1 << 1), true));
    w.o.conn_signal(0x4000_0105, &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1 << 3), true));
    w.o.signal(1, no, 1 << 5, &mut w.m);
    // its own signal on top does not hide them, a signal of nothing adds nothing, and a wait clears it all
    w.o.signal(0, no, 1 << 5, &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1 << 5), true));
    w.o.signal(1, no, 0, &mut w.m);
    assert!(!w.o.from_others(0, no));
    w.o.signal(0, no, 1, &mut w.m);
    assert_eq!(take(&mut w), (Step::Done(1), false));
    // a waiter that blocked gets the bits alone
    assert_eq!(w.o.event_wait(0, no, TIMEOUT_FOREVER, 20), Step::Block);
    w.o.signal(1, no, 1 << 23, &mut w.m);
    assert_eq!(w.m.woke(), [(0, 1 << 23)]);
    // another process that waits on it waits for the one that made it
    w.o.signal(0, no, 1, &mut w.m);
    assert!(w.o.from_others(1, no));
}

/// #903 over the real objects: an app that signals itself before every timed wait is ended like any other that never
/// waits; the same loop on a periodic timer goes on for ever.
#[test]
fn a_loop_that_signals_itself_runs_away_and_one_on_a_periodic_timer_does_not() {
    use crate::account::{after_trap, event_wait_restarts, runaway_budget, RUNAWAY_CYCLES};
    use lichen_abi::manifest::Origin::Sd;
    for on_timer in [false, true] {
        let mut w = World::new();
        let n = w.o.notify_create(0, &mut w.h);
        let no = w.obj(0, n);
        let t = w.o.timer_create(0, no, 1, &mut w.h);
        let to = w.obj(0, t);
        if on_timer {
            w.o.timer_set(0, to, 100, 100, 0, &mut w.m);
        }
        let (mut budget, mut ended) = (runaway_budget(Sd, 0), false);
        for round in 1..=100u64 {
            // a tenth of the allowance between two waits
            let (spent, now) = (round * RUNAWAY_CYCLES / 10, round * 100);
            w.o.expire(now, &mut w.m);
            if !on_timer {
                w.o.signal(0, no, 1, &mut w.m);
            }
            let others = w.o.from_others(0, no);
            let Step::Done(bits) = w.o.event_wait(0, no, 20_000, now) else { panic!("its event is pending") };
            let over;
            (budget, over) = after_trap(true, false, Sd, event_wait_restarts(20_000, bits, others), spent, budget);
            ended |= over;
        }
        assert_eq!(ended, !on_timer, "on a timer: {on_timer}");
    }
}

#[test]
fn one_wait_takes_a_timer_a_connection_and_a_signal_together() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let t = w.o.timer_create(0, no, 1 << 1, &mut w.h);
    let to = w.obj(0, t);
    let held = w.o.conn_hold(0, None).unwrap();
    w.o.conn_bind(held, 0, 0x4000_0105, Some((no.object, 3)));
    let c = w.h.create_badged(0, Kind::Endpoint, rights::CONNECT, held, 9);
    assert!(c > 0);
    // every source fires while the app is not waiting (register, then check, then wait): nothing is lost
    w.o.timer_set(0, to, 10, 0, 0, &mut w.m);
    w.o.expire(10, &mut w.m);
    w.o.conn_signal(0x4000_0105, &mut w.m);
    (0..1000).for_each(|_| {
        w.o.signal(0, no, 1 << 5, &mut w.m);
    });
    assert_eq!(w.o.event_wait(0, no, TIMEOUT_FOREVER, 20), Step::Done(1 << 1 | 1 << 3 | 1 << 5));
    assert_eq!(w.o.event_wait(0, no, TIMEOUT_POLL, 20), Step::Done(err::ETIMEDOUT), "taken: the word is empty again");
    // a waiter blocked first is woken by whichever source comes first, with only that source's bit
    assert_eq!(w.o.event_wait(0, no, TIMEOUT_FOREVER, 20), Step::Block);
    w.o.conn_signal(0x4000_0105, &mut w.m);
    assert_eq!(w.m.woke(), [(0, 1 << 3)]);
    // an overall deadline is the wait's own timeout
    assert_eq!(w.o.event_wait(0, no, 50, 100), Step::Block);
    w.o.expire(150, &mut w.m);
    assert_eq!(w.m.woke(), [(0, err::ETIMEDOUT)]);
}

/// #766 audit: a process that ends while blocked in EVENT_WAIT leaves no wait, no handle and no object behind, and a
/// later signal wakes nobody (no ghost wakeup of a reused place).
#[test]
fn a_waiter_that_ends_leaks_nothing_and_is_never_woken() {
    let mut w = World::new();
    let n = w.o.notify_create(1, &mut w.h);
    let no = w.obj(1, n);
    let d = w.o.dup(1, no, SIGNAL, &mut w.h);
    assert!(d > 0);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_FOREVER, 0), Step::Block);
    w.o.release_proc(1, &mut w.h);
    assert_eq!(w.o.wait_of(1), Wait::None);
    assert_eq!(w.o.live(), (0, 0, 0));
    assert_eq!(w.o.usage(1), Usage::default());
    assert!(!w.o.pending(), "no deadline left armed");
    w.o.expire(u64::MAX, &mut w.m);
    assert!(w.m.woke().is_empty());
}

/// rev-766 L1: a connect in flight owns its (notification, bit) from the hold, so an EP_BIND cannot take it.
#[test]
fn a_connect_in_flight_reserves_its_bit() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let ep = w.o.ep_create(0, &mut w.h);
    let held = w.o.conn_hold(1, Some((no.object, 3))).unwrap();
    assert!(!w.o.bit_free(no.object, 3));
    assert_eq!(w.o.ep_bind(0, w.obj(0, ep), Some((no, 3)), &mut w.m), err::EBUSY);
    w.o.conn_unhold(held);
    assert!(w.o.bit_free(no.object, 3), "a failed connect gives it back");
    assert_eq!(w.o.ep_bind(0, w.obj(0, ep), Some((no, 3)), &mut w.m), 0);
}

/// A connect's reservation holds no reference: held, then bound without a notification (the let-go path of a
/// connect whose process ended) and closed, or unheld, the notification's count is what it was.
#[test]
fn a_reservation_holds_no_reference() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    assert_eq!(w.o.refs(Kind::Notify, no.object), 1);
    let held = w.o.conn_hold(1, Some((no.object, 3))).unwrap();
    assert_eq!(w.o.refs(Kind::Notify, no.object), 1, "holding takes none");
    w.o.conn_unhold(held);
    assert_eq!(w.o.refs(Kind::Notify, no.object), 1);
    // bound with no notification, then its last reference dropped: nothing of the notification is released
    let held = w.o.conn_hold(1, Some((no.object, 3))).unwrap();
    w.o.conn_bind(held, 1, 0x4000_0105, None);
    let c = Obj { kind: Kind::Endpoint, rights: rights::CONNECT, object: held, badge: 0 };
    w.o.drop_ref(c);
    assert_eq!(w.o.refs(Kind::Notify, no.object), 1, "the reservation was never a reference");
    assert!(w.o.bit_free(no.object, 3), "and it is gone with the entry");
}

/// rev-766 L6 (#778): a reservation names a notification index; when that notification is freed and the index reused,
/// the new owner's bit is not busy because of a connect that was reserved against the old one.
#[test]
fn a_freed_notification_drops_the_reservations_naming_it() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    let held = w.o.conn_hold(1, Some((no.object, 3))).unwrap();
    assert!(!w.o.bit_free(no.object, 3));
    w.o.drop_ref(no); // the last reference: the notification is freed
    let n2 = w.o.notify_create(0, &mut w.h);
    let no2 = w.obj(0, n2);
    assert_eq!(no2.object, no.object, "the index is reused");
    assert!(w.o.bit_free(no2.object, 3), "the stale reservation is gone");
    // a reservation on another notification is untouched
    let other = w.o.notify_create(0, &mut w.h);
    let oo = w.obj(0, other);
    let held2 = w.o.conn_hold(1, Some((oo.object, 4))).unwrap();
    w.o.drop_ref(no2);
    assert!(!w.o.bit_free(oo.object, 4));
    w.o.conn_unhold(held);
    w.o.conn_unhold(held2);
}
