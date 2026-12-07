//! Host tests of the kernel objects (#625): rights never widen, refusals, stale handles, the IPC state machine,
//! timers, and that a process end reclaims everything.
extern crate std;
use super::*;
use crate::handles::PER_APP;
use lichen_abi::calls::{TIMEOUT_FOREVER, TIMEOUT_POLL};
use lichen_abi::rights::{CONTROL, DUP, RECV, SEND, SIGNAL, TRANSFER, WAIT};
use proptest::prelude::*;
use std::vec::Vec;

const N: usize = 4;
const MEM: usize = 1024;
/// Where each test process keeps its descriptor (the out-words land at +IN_SIZE).
const DESC: u32 = 0x300;

/// A machine with N byte arrays as process memories; it records wakes and out-words.
struct Mock {
    mem: [[u8; MEM]; N],
    woke: Vec<(usize, isize)>,
    out: [Option<[u8; IpcDesc::OUT_SIZE]>; N],
}
impl Mock {
    fn new() -> Self {
        Mock { mem: [[0; MEM]; N], woke: Vec::new(), out: [None; N] }
    }
    fn woke(&mut self) -> Vec<(usize, isize)> {
        core::mem::take(&mut self.woke)
    }
    /// Out-words of process p as (len, handle, badge, pid, reply, flags, caps).
    fn out(&self, p: usize) -> [u32; 7] {
        let b = self.out[p].expect("no out-words written");
        core::array::from_fn(|i| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap()))
    }
}
impl Machine for Mock {
    fn copy(&mut self, from: usize, src: u32, to: usize, dst: u32, len: usize) {
        let b: Vec<u8> = self.mem[from][src as usize..src as usize + len].to_vec();
        self.mem[to][dst as usize..dst as usize + len].copy_from_slice(&b);
    }
    fn write_out(&mut self, p: usize, desc: u32, out: &[u8; IpcDesc::OUT_SIZE]) {
        assert_eq!(desc, DESC);
        self.out[p] = Some(*out);
    }
    fn wake(&mut self, p: usize, a0: isize) {
        self.woke.push((p, a0));
    }
    fn pid(&self, p: usize) -> u32 {
        0x100 | p as u32
    }
    fn caps(&self, p: usize) -> u32 {
        0x10 + p as u32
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
    /// An endpoint made by `server`, with a SEND-only handle moved to... no: dup'd into `client` by the kernel the way
    /// a stage starts them (create in the client's table directly, as the loader does).
    fn pair(&mut self, server: usize, client: usize) -> (Obj, Obj) {
        let e = self.o.ep_create(server, &mut self.h);
        let se = self.obj(server, e);
        let d = self.o.dup(server, se, SEND | DUP | TRANSFER, &mut self.h);
        let ce = self.o.transfer(
            server,
            &Msg { handle: d as u32, rights: SEND, ..Msg::default() },
            client,
            &mut self.h,
            &mut self.m,
        );
        (se, self.obj(client, ce.unwrap() as isize))
    }
    fn send(&mut self, p: usize, ep: Obj, msg: Msg) -> Step {
        self.o.send(p, ep, msg, None, 0, 0, &mut self.h, &mut self.m)
    }
    fn call(&mut self, p: usize, ep: Obj, msg: Msg, cap: u32, timeout: u32, now: u64) -> Step {
        let buf = Buf { ptr: 0x200, cap, desc: DESC };
        self.o.send(p, ep, msg, Some(buf), timeout, now, &mut self.h, &mut self.m)
    }
    fn recv(&mut self, p: usize, ep: Obj, cap: u32, timeout: u32, now: u64) -> Step {
        self.o.recv(p, ep, Buf { ptr: 0x100, cap, desc: DESC }, timeout, now, &mut self.h, &mut self.m)
    }
    fn msg(&mut self, p: usize, bytes: &[u8]) -> Msg {
        self.m.mem[p][..bytes.len()].copy_from_slice(bytes);
        Msg { ptr: 0, len: bytes.len() as u32, ..Msg::default() }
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
    assert_eq!(w.o.close(0, n as usize, &mut w.h, &mut w.m), 0);
    assert_eq!(w.o.live(), (1, 0, 0), "the copy keeps it alive");
    assert_eq!(w.o.close(0, d as usize, &mut w.h, &mut w.m), 0);
    assert_eq!(w.o.live(), (0, 0, 0));
    assert_eq!(w.o.close(0, d as usize, &mut w.h, &mut w.m), err::EBADF, "stale after close");
    assert_eq!(w.o.usage(0), Usage::default());
}

#[test]
fn notify_wait_signal_and_timeout() {
    let mut w = World::new();
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 0), Step::Done(err::ETIMEDOUT), "a poll with no bit");
    assert_eq!(w.o.signal(no, 0b101, &mut w.m), 0);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_FOREVER, 0), Step::Done(0b101));
    assert_eq!(w.o.signal(no, 1 << 24, &mut w.m), err::EINVAL, "outside NOTIFY_BITS");
    // two waiters: the oldest takes all bits
    assert_eq!(w.o.event_wait(2, no, TIMEOUT_FOREVER, 0), Step::Block);
    assert_eq!(w.o.event_wait(3, no, 100, 0), Step::Block);
    w.o.signal(no, 0b11, &mut w.m);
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
    w.o.timer_set(to, 50, 0, 10, &mut w.m);
    w.o.expire(49, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 49), Step::Done(err::ETIMEDOUT));
    w.o.expire(50, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 50), Step::Done(0b10));
    w.o.expire(1000, &mut w.m);
    assert_eq!(w.o.event_wait(1, no, TIMEOUT_POLL, 1000), Step::Done(err::ETIMEDOUT), "fired once");
    // a past deadline fires at once; periodic re-arms, missed periods coalesce into one signal
    w.o.timer_set(to, 900, 100, 1000, &mut w.m);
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
    w.o.close(0, n as usize, &mut w.h, &mut w.m);
    w.o.close(0, ro as usize, &mut w.h, &mut w.m);
    assert_eq!(w.o.live(), (1, 1, 0));
    w.o.close(0, t as usize, &mut w.h, &mut w.m);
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

#[test]
fn send_to_a_waiting_receiver() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    assert_eq!(w.recv(0, se, 64, TIMEOUT_FOREVER, 0), Step::Block);
    let m = w.msg(1, b"ping");
    assert_eq!(w.send(1, ce, m), Step::Done(0));
    assert_eq!(w.m.woke(), [(0, 0)]);
    assert_eq!(&w.m.mem[0][0x100..0x104], b"ping");
    let [len, handle, badge, pid, reply, flags, caps] = w.m.out(0);
    assert_eq!((len, handle, badge, pid, reply, flags, caps), (4, 0, ce.badge, 0x101, 0, 0, 0x11));
    assert_ne!(ce.badge, 0);
    assert_ne!(ce.badge, se.badge, "every endpoint handle is its own connection");
}

#[test]
fn call_reply_round_trip_and_tokens() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    let m = w.msg(1, b"hi");
    assert_eq!(w.call(1, ce, m, 32, TIMEOUT_FOREVER, 0), Step::Block, "queued: no receiver yet");
    assert_eq!(w.recv(0, se, 64, TIMEOUT_FOREVER, 0), Step::Done(0));
    let token = w.m.out(0)[4];
    assert_ne!(token, 0);
    assert!(matches!(w.o.wait_of(1), Wait::Reply { server: 0, .. }));
    // only the server, only with this token
    let r = w.msg(0, b"pong!");
    assert_eq!(w.o.reply(2, token, r, &mut w.h, &mut w.m), err::EBADF, "another process");
    assert_eq!(w.o.reply(0, token ^ 0x100, r, &mut w.h, &mut w.m), err::EBADF, "a guessed token");
    assert_eq!(w.o.reply(0, token, r, &mut w.h, &mut w.m), 0);
    assert_eq!(w.m.woke(), [(1, 0)]);
    assert_eq!(&w.m.mem[1][0x200..0x205], b"pong!");
    assert_eq!(w.m.out(1)[..4], [5, 0, 0, 0x100]);
    assert_eq!(w.m.out(1)[6], 0, "no caps on a reply");
    assert_eq!(w.o.reply(0, token, r, &mut w.h, &mut w.m), err::EBADF, "single use");
}

#[test]
fn too_long_messages_stay() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    let m = w.msg(1, &[7; 40]);
    assert_eq!(w.call(1, ce, m, 8, TIMEOUT_FOREVER, 0), Step::Block);
    assert_eq!(w.recv(0, se, 16, TIMEOUT_FOREVER, 0), Step::Done(err::E2BIG), "receiver's buffer too small");
    assert!(matches!(w.o.wait_of(1), Wait::Send { .. }), "still queued");
    assert_eq!(w.recv(0, se, 64, TIMEOUT_FOREVER, 0), Step::Done(0));
    let token = w.m.out(0)[4];
    let r = w.msg(0, &[1; 9]);
    assert_eq!(w.o.reply(0, token, r, &mut w.h, &mut w.m), 0, "the caller's buffer is 8: its error, not the server's");
    assert_eq!(w.m.woke(), [(1, err::E2BIG)]);
    assert_eq!(w.o.reply(0, token, r, &mut w.h, &mut w.m), err::EBADF, "the token is spent");
    // a waiting receiver with a short buffer is answered E2BIG and the sender queues
    assert_eq!(w.recv(0, se, 2, TIMEOUT_FOREVER, 0), Step::Block);
    let m = w.msg(1, b"long");
    assert_eq!(w.send(1, ce, m), Step::Block);
    assert_eq!(w.m.woke(), [(0, err::E2BIG)]);
}

#[test]
fn a_handle_moves_atomically_and_only_narrows() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    let n = w.o.notify_create(1, &mut w.h);
    // no TRANSFER right on a dup without it: refused at the sender's entry, nothing moves
    let no = w.obj(1, n);
    let plain = w.o.dup(1, no, SIGNAL, &mut w.h);
    let mut m = w.msg(1, b"x");
    m.handle = plain as u32;
    m.rights = SIGNAL;
    assert_eq!(w.send(1, ce, m), Step::Done(err::EPERM));
    // wider rights than held: refused
    m.handle = n as u32;
    m.rights = SIGNAL | SEND;
    assert_eq!(w.send(1, ce, m), Step::Done(err::EPERM));
    // the receiver's table is full: EMFILE, the receiver keeps waiting, the sender keeps the handle
    w.h.set_limit(0, w.h.count(0));
    assert_eq!(w.recv(0, se, 64, TIMEOUT_FOREVER, 0), Step::Block);
    m.rights = WAIT;
    assert_eq!(w.send(1, ce, m), Step::Done(err::EMFILE));
    assert!(w.h.get(1, n as usize).is_some(), "still the sender's");
    assert!(matches!(w.o.wait_of(0), Wait::Recv { .. }));
    let before = w.h.count(0);
    w.h.set_limit(0, PER_APP);
    assert_eq!(w.send(1, ce, m), Step::Done(0));
    assert_eq!(w.h.get(1, n as usize), None, "moved away");
    let got = w.m.out(0)[1];
    assert_eq!(w.h.get(0, got as usize).map(|o| (o.kind, o.rights)), Some((Kind::Notify, WAIT)));
    assert_eq!(w.h.count(0), before + 1);
    assert_eq!(w.o.live().0, 1, "one object, its references moved with it");
}

#[test]
fn no_receiver_left_is_epipe() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    let m = w.msg(1, b"a");
    assert_eq!(w.send(1, ce, m), Step::Block);
    w.o.close(0, w.h.first_of(0).unwrap(), &mut w.h, &mut w.m);
    let _ = se;
    assert_eq!(w.m.woke(), [(1, EPIPE)], "the queued sender");
    assert_eq!(w.send(1, ce, m), Step::Done(EPIPE));
}

#[test]
fn timeouts_end_calls_and_void_tokens() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    assert_eq!(w.recv(0, se, 8, TIMEOUT_POLL, 0), Step::Done(err::ETIMEDOUT));
    assert_eq!(w.recv(0, se, 8, 10, 0), Step::Block);
    w.o.expire(10, &mut w.m);
    assert_eq!(w.m.woke(), [(0, err::ETIMEDOUT)]);
    let m = w.msg(1, b"q");
    assert_eq!(w.call(1, ce, m, 8, TIMEOUT_POLL, 0), Step::Done(err::ETIMEDOUT), "a poll with no receiver");
    assert_eq!(w.call(1, ce, m, 8, 100, 0), Step::Block);
    assert_eq!(w.recv(0, se, 8, TIMEOUT_FOREVER, 50), Step::Done(0));
    let token = w.m.out(0)[4];
    w.o.expire(100, &mut w.m);
    assert_eq!(w.m.woke(), [(1, err::ETIMEDOUT)], "the server held it too long");
    let r = w.msg(0, b"late");
    assert_eq!(w.o.reply(0, token, r, &mut w.h, &mut w.m), err::EBADF, "the token died with the wait");
}

#[test]
fn a_process_end_reclaims_everything() {
    let mut w = World::new();
    let (se, ce) = w.pair(0, 1);
    // the client calls, the server takes it and dies: the caller wakes with EPIPE
    let m = w.msg(1, b"c");
    assert_eq!(w.call(1, ce, m, 8, TIMEOUT_FOREVER, 0), Step::Block);
    assert_eq!(w.recv(0, se, 8, TIMEOUT_FOREVER, 0), Step::Done(0));
    let token = w.m.out(0)[4];
    let n = w.o.notify_create(0, &mut w.h);
    let no = w.obj(0, n);
    w.o.timer_create(0, no, 1, &mut w.h);
    w.o.release_proc(0, &mut w.h, &mut w.m);
    assert_eq!(w.m.woke(), [(1, EPIPE)]);
    assert_eq!(w.h.count(0), 0);
    assert_eq!(w.o.usage(0), Usage::default());
    assert_eq!(w.o.live(), (0, 0, 1), "the client's handle keeps the endpoint");
    assert_eq!(w.send(1, ce, m), Step::Done(EPIPE), "nobody receives any more");
    let r = Msg::default();
    assert_eq!(w.o.reply(0, token, r, &mut w.h, &mut w.m), err::EBADF);
    // a queued sender that dies leaves no wait behind
    let (se2, ce2) = w.pair(2, 3);
    let m = w.msg(3, b"z");
    assert_eq!(w.send(3, ce2, m), Step::Block);
    w.o.release_proc(3, &mut w.h, &mut w.m);
    assert_eq!(w.recv(2, se2, 8, TIMEOUT_POLL, 0), Step::Done(err::ETIMEDOUT), "nothing queued");
    for p in 0..N {
        w.o.release_proc(p, &mut w.h, &mut w.m);
    }
    assert_eq!(w.o.live(), (0, 0, 0));
}

#[test]
fn pools_run_out_with_enospc() {
    let mut w = World::new();
    w.h.set_limit(0, PER_APP);
    w.h.set_limit(1, PER_APP);
    let mut made = 0;
    for p in [0, 1] {
        while w.o.ep_create(p, &mut w.h) > 0 {
            made += 1;
        }
    }
    assert_eq!(made, EP_MAX);
    assert_eq!(w.o.ep_create(2, &mut w.h), err::ENOSPC);
    assert_eq!(w.o.usage(0).endpoint as usize + w.o.usage(1).endpoint as usize, EP_MAX);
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

#[derive(Clone, Debug)]
enum Op {
    Notify(usize),
    Ep(usize),
    Timer(usize, usize),
    Dup(usize, usize, u32),
    Close(usize, usize),
    Send(usize, usize, usize, u32),
    Recv(usize, usize),
    End(usize),
    Expire(u16),
    /// The kernel hands p's handle to q (a stage's bootstrap), with these rights.
    Give(usize, usize, usize, u32),
}

fn op() -> impl Strategy<Value = Op> {
    let p = 0..N;
    prop_oneof![
        p.clone().prop_map(Op::Notify),
        p.clone().prop_map(Op::Ep),
        (p.clone(), any::<usize>()).prop_map(|(a, b)| Op::Timer(a, b)),
        (p.clone(), any::<usize>(), 0..=rights::ALL).prop_map(|(a, b, c)| Op::Dup(a, b, c)),
        (p.clone(), any::<usize>()).prop_map(|(a, b)| Op::Close(a, b)),
        (p.clone(), any::<usize>(), any::<usize>(), 0..=rights::ALL).prop_map(|(a, b, c, d)| Op::Send(a, b, c, d)),
        (p.clone(), any::<usize>()).prop_map(|(a, b)| Op::Recv(a, b)),
        p.prop_map(Op::End),
        any::<u16>().prop_map(Op::Expire),
        (0..N, any::<usize>(), 0..N, 0..=rights::ALL).prop_map(|(a, b, c, d)| Op::Give(a, b, c, d)),
    ]
}

/// The live handles of `p`, by probing every index and generation the table could hand out is too slow; keep the
/// values the ops saw instead.
fn pick(live: &[(usize, usize)], p: usize, k: usize) -> Option<usize> {
    let mine: Vec<usize> = live.iter().filter(|&&(o, _)| o == p).map(|&(_, v)| v).collect();
    (!mine.is_empty()).then(|| mine[k % mine.len()])
}

proptest! {
    /// Any sequence of creates, dups, moves, closes, receives, timer runs and process ends: every handle holds only
    /// rights its kind can hold and no more than what it came from; no process blocked with Step::Block is left
    /// without a wait; and once every process ended, every pool is empty and nobody is charged.
    #[test]
    fn rights_never_widen_and_ends_reclaim(ops in prop::collection::vec(op(), 1..120)) {
        let mut w = World::new();
        let mut live: Vec<(usize, usize)> = Vec::new();
        let mut blocked = [false; N];
        let mut now = 0u64;
        for o in ops {
            // a blocked process makes no syscall
            let busy = |p: usize, b: &[bool; N]| b[p];
            match o {
                Op::Notify(p) | Op::Ep(p) if !busy(p, &blocked) => {
                    let v = if matches!(o, Op::Notify(_)) { w.o.notify_create(p, &mut w.h) } else { w.o.ep_create(p, &mut w.h) };
                    if v > 0 { live.push((p, v as usize)); }
                }
                Op::Timer(p, k) if !busy(p, &blocked) => {
                    if let Some(v) = pick(&live, p, k) {
                        if let Ok(no) = w.h.check(p, v, Some(Kind::Notify), SIGNAL) {
                            let t = w.o.timer_create(p, no, 1, &mut w.h);
                            if t > 0 {
                                live.push((p, t as usize));
                                let to = w.h.get(p, t as usize).unwrap();
                                w.o.timer_set(to, now + 5, 3, now, &mut w.m);
                            }
                        }
                    }
                }
                Op::Dup(p, k, want) if !busy(p, &blocked) => {
                    if let Some(v) = pick(&live, p, k) {
                        if let Ok(src) = w.h.check(p, v, None, DUP) {
                            let d = w.o.dup(p, src, want, &mut w.h);
                            if d > 0 {
                                let got = w.h.get(p, d as usize).unwrap();
                                prop_assert_eq!(got.rights & !src.rights, 0, "widened by dup");
                                live.push((p, d as usize));
                            }
                        }
                    }
                }
                Op::Close(p, k) if !busy(p, &blocked) => {
                    if let Some(v) = pick(&live, p, k) {
                        prop_assert_eq!(w.o.close(p, v, &mut w.h, &mut w.m), 0);
                        live.retain(|&x| x != (p, v));
                        prop_assert!(w.h.get(p, v).is_none());
                    }
                }
                Op::Send(p, k, j, rights) if !busy(p, &blocked) => {
                    let Some(v) = pick(&live, p, k) else { continue };
                    let Ok(ep) = w.h.check(p, v, Some(Kind::Endpoint), SEND) else { continue };
                    let moved = pick(&live, p, j).filter(|&x| x != v);
                    let src = moved.and_then(|x| w.h.get(p, x));
                    let msg = Msg { ptr: 0, len: 1, handle: moved.unwrap_or(0) as u32, rights: if moved.is_some() { rights } else { 0 } };
                    if w.send(p, ep, msg) == Step::Block {
                        blocked[p] = true;
                    }
                    if let (Some(x), Some(src)) = (moved, src) {
                        if w.h.get(p, x).is_none() {
                            live.retain(|&y| y != (p, x));
                            prop_assert_eq!(rights & !src.rights, 0, "a move widened");
                        }
                    }
                }
                Op::Recv(p, k) if !busy(p, &blocked) => {
                    let Some(v) = pick(&live, p, k) else { continue };
                    let Ok(ep) = w.h.check(p, v, Some(Kind::Endpoint), RECV) else { continue };
                    match w.recv(p, ep, 8, 7, now) {
                        Step::Block => blocked[p] = true,
                        Step::Done(0) => {
                            let h = w.m.out(p)[1];
                            if h != 0 { live.push((p, h as usize)); }
                        }
                        Step::Done(_) => {}
                    }
                }
                Op::End(p) => {
                    w.o.release_proc(p, &mut w.h, &mut w.m);
                    w.h.set_limit(p, PER_APP);
                    live.retain(|&(o, _)| o != p);
                    blocked[p] = false;
                    prop_assert_eq!(w.o.usage(p), Usage::default());
                }
                Op::Give(p, k, q, rights) if !busy(p, &blocked) => {
                    let Some(v) = pick(&live, p, k) else { continue };
                    let src = w.h.get(p, v).unwrap();
                    let msg = Msg { handle: v as u32, rights, ..Msg::default() };
                    if let Ok(nv) = w.o.transfer(p, &msg, q, &mut w.h, &mut w.m) {
                        prop_assert_eq!(rights & !src.rights, 0, "a move widened");
                        live.retain(|&y| y != (p, v));
                        live.push((q, nv as usize));
                    } else {
                        prop_assert!(w.h.get(p, v).is_some(), "a failed move lost the handle");
                    }
                }
                Op::Expire(d) => {
                    now += d as u64 % 20;
                    w.o.expire(now, &mut w.m);
                }
                _ => {}
            }
            for (p, _) in w.m.woke() {
                blocked[p] = false;
            }
            for (p, &b) in blocked.iter().enumerate() {
                prop_assert_eq!(b, w.o.wait_of(p) != Wait::None, "process {} block state", p);
            }
            for &(p, v) in &live {
                let o = w.h.get(p, v);
                prop_assert!(o.is_some(), "a live handle vanished");
                let o = o.unwrap();
                prop_assert_eq!(o.rights & !o.kind.valid(), 0);
                prop_assert_eq!(o.rights & rights::REVOKE, 0);
            }
        }
        for p in 0..N {
            w.o.release_proc(p, &mut w.h, &mut w.m);
        }
        prop_assert_eq!(w.o.live(), (0, 0, 0), "every object reclaimed");
        for p in 0..N {
            prop_assert_eq!(w.o.usage(p), Usage::default());
            prop_assert_eq!(w.o.wait_of(p), Wait::None);
        }
    }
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

/// #626: a shared-memory handle moves like any other: the receiver gets the reduced rights, the sender loses the
/// handle and its window with it, and the creator's REVOKE handle never moves.
mod shm_transfer {
    use super::*;
    use crate::shm::{Backing, Pool};
    use lichen_abi::calls::prot;
    use lichen_abi::rights::{MAP, READ, REVOKE};

    struct Mem(Pool);
    impl Backing for Mem {
        fn alloc(&mut self, len: u32) -> Option<(u32, u32)> {
            self.0.alloc(len).map(|a| (a, a))
        }
        fn free(&mut self, t: u32, len: u32) -> bool {
            self.0.free(t, len);
            true
        }
    }

    #[test]
    fn a_grant_moves_with_fewer_rights_and_the_window_stays_with_the_holder() {
        let mut w = World::new();
        let mut mem = Mem(Pool::new(0x4FF4_0000, 4).unwrap());
        let v = w.o.shm.create(0, 4096, 1 << 20, &mut mem, &mut w.h);
        assert!(v > 0);
        let creator = w.obj(0, v);
        // the creator's own handle (REVOKE) cannot be moved
        let msg = Msg { handle: v as u32, rights: READ | MAP, ..Msg::default() };
        assert_eq!(w.o.transfer(0, &msg, 1, &mut w.h, &mut w.m), Err(err::EPERM));
        assert_eq!(w.h.count(1), 0, "nothing moved");
        // a dup with TRANSFER moves; the holder maps it read-only and cannot revoke
        let d = w.o.dup(0, creator, READ | MAP | TRANSFER, &mut w.h);
        let msg = Msg { handle: d as u32, rights: READ | MAP, ..Msg::default() };
        let moved = w.o.transfer(0, &msg, 1, &mut w.h, &mut w.m).unwrap();
        assert_eq!(w.h.get(0, d as usize), None, "the sender lost it");
        let held = w.obj(1, moved as isize);
        assert_eq!((held.kind, held.rights & REVOKE), (Kind::Shm, 0));
        let a = w.o.shm.map(1, held, moved, prot::READ);
        assert!(a > 0);
        assert!(w.o.shm.windows_of(1)[0].is_some());
        // a window mapped through a handle that then moves goes with it: the holder passes it on to process 2
        let onward = Msg { handle: moved, rights: READ | MAP, ..Msg::default() };
        assert_eq!(w.o.transfer(1, &onward, 2, &mut w.h, &mut w.m), Err(err::EPERM), "no TRANSFER right left");
        // a transfer into a full table moves nothing and unmaps nothing
        w.h.set_limit(3, 0);
        let d2 = w.o.dup(0, creator, READ | MAP | TRANSFER, &mut w.h);
        let msg = Msg { handle: d2 as u32, rights: READ, ..Msg::default() };
        assert_eq!(w.o.transfer(0, &msg, 3, &mut w.h, &mut w.m), Err(err::EMFILE));
        assert!(w.h.get(0, d2 as usize).is_some());
    }
}
