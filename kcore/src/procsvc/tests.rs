//! The launch book and the proc service over a scripted host.
extern crate std;
use super::*;
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use crate::launch::{Launcher, RETRY_MS, WAIT_MS};
use crate::procman::resident;
use crate::sched::End;
use lichen_abi::err;
use lichen_abi::manifest::cap;
use lichen_abi::svc::id;
use lichen_abi::svc::proc::EndReason;
use std::vec::Vec;

const HOME: u32 = 0x100;
const OTHER: u32 = 0x777;
const SETTINGS: usize = 1;
const STATUS: usize = 2;
const T0: u32 = 1000;
const FULL: u32 = cap::SPAWN | cap::SHELL;

struct Bufs([[u8; MSG_MAX]; 4]);
impl Host for Bufs {
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
        &mut self.0[p]
    }
}

fn rec<'a>(name: &'a str, entry: u8, place: u8) -> Option<Rec<'a>> {
    Some(Rec {
        name,
        entry,
        place,
        places: 1,
        st: St::Idle,
        parent: 0,
        spawn: None,
        spawn_ans: None,
        wait: None,
        wait_ans: None,
        since: None,
        not_before: None,
        parent_place: 0,
        kill: false,
        orphan: false,
    })
}

fn svc() -> ProcSvc<'static, Bufs> {
    // the table of prod: Home resident, Settings and Status launch-only
    let mut l = Launcher::empty();
    (l.recs[0], l.recs[1]) = (rec("Settings", 2, 1), rec("Status", 3, 2));
    ProcSvc { launcher: l, host: Bufs([[0; MSG_MAX]; 4]) }
}

fn conn(pid: u32, caps: u32, client: u8) -> ConnInfo {
    ConnInfo { conn: client, client, pid, badge: 1, caps }
}

fn ask(s: &mut ProcSvc<'static, Bufs>, c: &ConnInfo, req: Request, txn: u32) -> (SvcOut, [u8; MSG_MAX]) {
    let mut buf = [0u8; MSG_MAX];
    let n = lichen_abi::msg::encode_at(&req, 1, txn, &mut buf).unwrap();
    let out = s.call(id::PROC, c, &mut buf, n, Moved::NONE, false);
    (out, buf)
}

fn replied(out: SvcOut, buf: &[u8; MSG_MAX]) -> Result<Reply, i32> {
    let SvcOut::Reply { len, .. } = out else { panic!("{out:?}") };
    lichen_abi::msg::decode::<Reply>(&buf[..len as usize]).unwrap().1
}

fn polled(s: &mut ProcSvc<'static, Bufs>) -> Vec<(usize, Result<Reply, i32>)> {
    let mut v = Vec::new();
    let mut ev = Vec::new();
    s.poll(&mut |_, e| ev.push(e));
    for e in ev {
        let SvcEvent::Reply { p, len, .. } = e else { panic!() };
        let m = lichen_abi::msg::decode::<Reply>(&s.host.0[p][..len as usize]).unwrap().1;
        v.push((p, m));
    }
    v
}

/// Home (place 0) launches `name`: held, taken by the kernel, started as `pid`, answered.
fn launch(s: &mut ProcSvc<'static, Bufs>, name: &str, pid: u32) -> usize {
    let (out, _) = ask(s, &conn(HOME, FULL, 0), Request::Spawn { name, arg: 0 }, 1);
    assert_eq!(out, SvcOut::Hold);
    let l = s.launcher.next_start(T0).expect("a start is due");
    assert_eq!(l.name, name);
    s.launcher.started(l.index, pid);
    assert_eq!(polled(s), [(0, Ok(Reply::Spawned { pid }))]);
    l.index
}

#[test]
fn a_launch_is_held_until_core_1_says_which_pid_and_then_it_runs() {
    let mut s = svc();
    let i = launch(&mut s, "Settings", 0x201);
    assert_eq!(i, SETTINGS);
    let (out, b) = ask(&mut s, &conn(HOME, FULL, 0), Request::State { pid: 0x201 }, 2);
    assert_eq!(replied(out, &b), Ok(Reply::State(State::Running)));
}

#[test]
fn only_a_caller_with_spawn_and_shell_launches_and_only_a_table_name() {
    let mut s = svc();
    for caps in [0, cap::SPAWN, cap::SHELL, cap::SD_CEILING] {
        let (out, _) = ask(&mut s, &conn(OTHER, caps, 1), Request::Spawn { name: "Settings", arg: 0 }, 1);
        assert_eq!(out, SvcOut::Fail(err::EPERM), "caps {caps:#x}");
    }
    let c = conn(HOME, FULL, 0);
    for name in ["Home", "home", "Updater", "", "Settings ", "../x"] {
        let (out, _) = ask(&mut s, &c, Request::Spawn { name, arg: 0 }, 1);
        assert_eq!(out, SvcOut::Fail(err::ENOENT), "{name:?}");
    }
    let (out, _) = ask(&mut s, &c, Request::Spawn { name: "Settings", arg: 1 }, 1);
    assert_eq!(out, SvcOut::Fail(err::EINVAL), "the argument word has no meaning");
    assert!(s.launcher.next_start(T0).is_none(), "nothing refused started anything");
}

#[test]
fn malformed_requests_and_other_shapes_are_refused() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    let mut buf = [0u8; MSG_MAX];
    assert_eq!(s.call(id::PROC, &c, &mut buf, 3, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
    let n = lichen_abi::msg::encode_at(&Request::State { pid: 1 }, 1, 1, &mut buf).unwrap();
    assert_eq!(s.call(id::PROC, &c, &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    assert_eq!(
        s.call(id::PROC, &c, &mut buf, n, Moved { kind: 1, object: 5, rights: 0 }, false),
        SvcOut::Fail(err::EINVAL)
    );
}

#[test]
fn state_kill_and_wait_reach_only_the_callers_own_child() {
    let mut s = svc();
    launch(&mut s, "Status", 0x202);
    let stranger = conn(OTHER, FULL, 1);
    for req in [Request::State { pid: 0x202 }, Request::Kill { pid: 0x202 }, Request::Wait { pid: 0x202 }] {
        let (out, _) = ask(&mut s, &stranger, req, 3);
        assert_eq!(out, SvcOut::Fail(err::ENOENT), "{req:?}");
    }
    // not Home itself, a service or a guessed pid either
    for pid in [HOME, 0x203, 0, u32::MAX] {
        let (out, _) = ask(&mut s, &conn(HOME, FULL, 0), Request::Kill { pid }, 4);
        assert_eq!(out, SvcOut::Fail(err::ENOENT));
    }
    assert!(s.launcher.take_kill().is_none());
    let (out, b) = ask(&mut s, &conn(HOME, FULL, 0), Request::Kill { pid: 0x202 }, 5);
    assert_eq!(replied(out, &b), Ok(Reply::KillSent));
    assert_eq!(s.launcher.take_kill(), Some(STATUS));
    assert_eq!(s.launcher.take_kill(), None, "one kill per request");
}

#[test]
fn a_second_launch_of_a_running_app_is_busy_and_one_that_ended_starts_again() {
    let mut s = svc();
    launch(&mut s, "Settings", 0x201);
    let c = conn(HOME, FULL, 0);
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Settings", arg: 0 }, 2).0, SvcOut::Fail(err::EBUSY));
    s.launcher.ended(SETTINGS, End::Exit(0));
    let (out, b) = ask(&mut s, &c, Request::State { pid: 0x201 }, 3);
    assert_eq!(replied(out, &b), Ok(Reply::State(State::Exited { code: 0 })));
    // Home does not WAIT after STATE: the next launch just replaces the record, a new pid
    launch(&mut s, "Settings", 0x211);
    let (out, _) = ask(&mut s, &c, Request::State { pid: 0x201 }, 4);
    assert_eq!(out, SvcOut::Fail(err::ENOENT), "the old pid is gone");
}

#[test]
fn every_kind_of_end_is_reported_and_cycles_leave_nothing_behind() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    let ends = [
        (End::Exit(0), State::Exited { code: 0 }),
        (End::Exit(-3), State::Exited { code: -3 }),
        (End::Fault { cause: 5, tval: 0, pc: 0, frame: false }, State::Killed { reason: EndReason::Fault }),
        (End::Budget, State::Killed { reason: EndReason::Budget }),
        (End::Killed, State::Killed { reason: EndReason::Killed }),
    ];
    // far more cycles than any table here has places or slots, over both apps
    for n in 0..60u32 {
        let (name, index) = if n % 2 == 0 { ("Settings", SETTINGS) } else { ("Status", STATUS) };
        let pid = 0x300 + n;
        launch(&mut s, name, pid);
        let (end, want) = ends[n as usize % ends.len()];
        s.launcher.ended(index, end);
        let (out, b) = ask(&mut s, &c, Request::State { pid }, 9);
        assert_eq!(replied(out, &b), Ok(Reply::State(want)), "cycle {n}");
        assert!(polled(&mut s).is_empty());
        assert!(s.launcher.take_kill().is_none());
    }
}

#[test]
fn wait_holds_until_the_end_and_reaps_it() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    launch(&mut s, "Settings", 0x201);
    let (out, _) = ask(&mut s, &c, Request::Wait { pid: 0x201 }, 2);
    assert_eq!(out, SvcOut::Hold);
    assert_eq!(ask(&mut s, &c, Request::Wait { pid: 0x201 }, 3).0, SvcOut::Fail(err::EBUSY), "one waiter");
    s.launcher.ended(SETTINGS, End::Killed);
    assert_eq!(polled(&mut s), [(0, Ok(Reply::Killed { reason: EndReason::Killed }))]);
    let (out, _) = ask(&mut s, &c, Request::State { pid: 0x201 }, 4);
    assert_eq!(out, SvcOut::Fail(err::ENOENT), "reaped by the wait");
    // an app already gone answers a wait at once, once
    launch(&mut s, "Settings", 0x202);
    s.launcher.ended(SETTINGS, End::Exit(7));
    let (out, b) = ask(&mut s, &c, Request::Wait { pid: 0x202 }, 5);
    assert_eq!(replied(out, &b), Ok(Reply::Exited { code: 7 }));
    assert_eq!(ask(&mut s, &c, Request::Wait { pid: 0x202 }, 6).0, SvcOut::Fail(err::ENOENT));
}

#[test]
fn a_place_not_reaped_yet_is_retried_by_time_then_refused_busy() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Status", arg: 0 }, 1).0, SvcOut::Hold);
    // thousands of serve rounds inside the window change nothing: it is waited for by the clock, not counted in rounds
    let mut now = T0;
    let l = s.launcher.next_start(now).unwrap();
    s.launcher.deferred(l.index, now);
    for round in 0..5000u32 {
        now = T0 + round % RETRY_MS;
        assert!(s.launcher.next_start(now).is_none(), "not before the pause is over (round {round})");
    }
    // one try per pause, until WAIT_MS after the first "not yet"
    let answered = loop {
        now += RETRY_MS;
        let l = s.launcher.next_start(now).expect("due again");
        s.launcher.deferred(l.index, now);
        let a = polled(&mut s);
        if !a.is_empty() {
            break (now - T0, a);
        }
    };
    assert!(
        answered.0 > WAIT_MS && answered.0 <= WAIT_MS + RETRY_MS,
        "refused when the window ran out: {}",
        answered.0
    );
    assert_eq!(answered.1, [(0, Err(err::EBUSY as i32))]);
    assert!(s.launcher.next_start(now + RETRY_MS).is_none());
    // and the app can be launched again
    launch(&mut s, "Status", 0x205);
}

#[test]
fn the_clock_wrapping_does_not_end_a_wait_early() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Status", arg: 0 }, 1).0, SvcOut::Hold);
    let near_wrap = u32::MAX - 20;
    let l = s.launcher.next_start(near_wrap).unwrap();
    s.launcher.deferred(l.index, near_wrap);
    let l = s.launcher.next_start(near_wrap.wrapping_add(RETRY_MS)).expect("due after the wrap");
    s.launcher.deferred(l.index, near_wrap.wrapping_add(RETRY_MS));
    assert!(polled(&mut s).is_empty());
}

#[test]
fn a_deferred_launch_nobody_waits_for_is_dropped() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Status", arg: 0 }, 1).0, SvcOut::Hold);
    let l = s.launcher.next_start(T0).unwrap();
    s.cancel(id::PROC, 0);
    s.launcher.deferred(l.index, T0);
    assert!(s.launcher.next_start(T0 + 10 * WAIT_MS).is_none(), "no app is started for a caller that left");
    launch(&mut s, "Status", 0x207);
}

#[test]
fn two_answers_ready_together_go_out_one_per_poll_and_none_is_lost() {
    let mut s = svc();
    let a = conn(HOME, FULL, 0);
    let b = conn(OTHER, FULL, 1);
    assert_eq!(ask(&mut s, &a, Request::Spawn { name: "Settings", arg: 0 }, 1).0, SvcOut::Hold);
    assert_eq!(ask(&mut s, &b, Request::Spawn { name: "Status", arg: 0 }, 1).0, SvcOut::Hold);
    let (x, y) = (s.launcher.next_start(T0).unwrap(), s.launcher.next_start(T0).unwrap());
    s.launcher.started(x.index, 0x501);
    s.launcher.started(y.index, 0x502);
    let first = polled(&mut s);
    assert_eq!(first.len(), 1, "one answer per poll");
    let second = polled(&mut s);
    assert_eq!(second.len(), 1, "the other follows");
    let mut got: Vec<_> = first.into_iter().chain(second).collect();
    got.sort_by_key(|(p, _)| *p);
    assert_eq!(got, [(0, Ok(Reply::Spawned { pid: 0x501 })), (1, Ok(Reply::Spawned { pid: 0x502 }))]);
    assert!(polled(&mut s).is_empty());
}

#[test]
fn a_cancel_between_the_start_reply_and_its_answer_ends_the_app_nobody_can_name() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Settings", arg: 0 }, 1).0, SvcOut::Hold);
    let l = s.launcher.next_start(T0).unwrap();
    s.launcher.started(l.index, 0x230);
    // the caller's deadline lands before the poll that would answer it
    s.cancel(id::PROC, 0);
    assert!(polled(&mut s).is_empty());
    assert_eq!(s.launcher.take_kill(), Some(SETTINGS));
    s.launcher.ended(SETTINGS, End::Killed);
    launch(&mut s, "Settings", 0x231);
}

#[test]
fn what_a_parent_launched_ends_with_it() {
    let mut s = svc();
    launch(&mut s, "Settings", 0x201);
    // Home (place 0) ends: its child is killed, and a new Home gets a clean slate once that end is in
    s.launcher.parent_ended(0);
    assert_eq!(s.launcher.take_kill(), Some(SETTINGS));
    s.launcher.ended(SETTINGS, End::Killed);
    assert_eq!(s.launcher.take_kill(), None);
    let new_home = conn(0x300, FULL, 0);
    let (out, _) = ask(&mut s, &new_home, Request::State { pid: 0x201 }, 5);
    assert_eq!(out, SvcOut::Fail(err::ENOENT), "the dead parent's child is nobody's now");
    assert_eq!(ask(&mut s, &new_home, Request::Spawn { name: "Settings", arg: 0 }, 6).0, SvcOut::Hold);
    // a launch still being started when its parent ends is killed once it is up; one only wanted is dropped
    let l = s.launcher.next_start(T0).unwrap();
    s.launcher.parent_ended(0);
    s.launcher.started(l.index, 0x302);
    assert_eq!(s.launcher.take_kill(), Some(SETTINGS));
    s.launcher.ended(SETTINGS, End::Killed);
    assert_eq!(ask(&mut s, &new_home, Request::Spawn { name: "Status", arg: 0 }, 7).0, SvcOut::Hold);
    s.launcher.parent_ended(0);
    assert!(s.launcher.next_start(T0).is_none(), "wanted, not sent: dropped");
    // another place's end does not touch it
    launch(&mut s, "Settings", 0x401);
    s.launcher.parent_ended(2);
    assert_eq!(s.launcher.take_kill(), None);
}

#[test]
fn a_refused_start_answers_the_error_and_leaves_the_app_launchable() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Settings", arg: 0 }, 1).0, SvcOut::Hold);
    let l = s.launcher.next_start(T0).unwrap();
    s.launcher.refused(l.index, err::ENOMEM);
    assert_eq!(polled(&mut s), [(0, Err(err::ENOMEM as i32))]);
    launch(&mut s, "Settings", 0x206);
}

#[test]
fn a_start_that_ends_before_its_reply_fails_the_spawn() {
    let mut s = svc();
    assert_eq!(ask(&mut s, &conn(HOME, FULL, 0), Request::Spawn { name: "Settings", arg: 0 }, 1).0, SvcOut::Hold);
    let l = s.launcher.next_start(T0).unwrap();
    s.launcher.ended(l.index, End::Killed);
    assert_eq!(polled(&mut s), [(0, Err(err::EIO as i32))]);
}

#[test]
fn a_cancelled_spawn_leaves_no_child_nobody_asked_for() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    // cancelled before the kernel took it: nothing starts
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Settings", arg: 0 }, 1).0, SvcOut::Hold);
    assert_eq!(s.cancel(id::PROC, 0), Moved::NONE);
    assert!(s.launcher.next_start(T0).is_none());
    // cancelled after it was sent: it is killed the moment it is up, and its end leaves the place launchable
    assert_eq!(ask(&mut s, &c, Request::Spawn { name: "Settings", arg: 0 }, 2).0, SvcOut::Hold);
    let l = s.launcher.next_start(T0).unwrap();
    s.cancel(id::PROC, 0);
    s.launcher.started(l.index, 0x230);
    assert!(polled(&mut s).is_empty(), "nobody is waiting for the pid");
    assert_eq!(s.launcher.take_kill(), Some(SETTINGS));
    s.launcher.ended(SETTINGS, End::Killed);
    launch(&mut s, "Settings", 0x231);
}

#[test]
fn a_cancelled_wait_is_dropped() {
    let mut s = svc();
    let c = conn(HOME, FULL, 0);
    launch(&mut s, "Settings", 0x201);
    assert_eq!(ask(&mut s, &c, Request::Wait { pid: 0x201 }, 2).0, SvcOut::Hold);
    s.cancel(id::PROC, 0);
    s.launcher.ended(SETTINGS, End::Exit(0));
    assert!(polled(&mut s).is_empty());
    let (out, b) = ask(&mut s, &c, Request::State { pid: 0x201 }, 3);
    assert_eq!(replied(out, &b), Ok(Reply::State(State::Exited { code: 0 })));
}

#[test]
fn the_resident_app_is_not_the_launchers_and_the_table_decides_who_is() {
    assert!(resident(0) && !resident(1));
    let empty = Launcher::empty();
    assert!(!empty.owns(0) && !empty.owns(1));
    let s = svc();
    assert!(!s.launcher.owns(0), "Home is the supervisor's");
    assert!(s.launcher.owns(SETTINGS) && s.launcher.owns(STATUS));
    assert!(!s.launcher.owns(3), "no updater in this table");
}

/// #841: the launch path's two books move together, over many more cycles than the table has places or slots, with every
/// kind of end, a start refused by core 1 and a kill: each cycle returns the lifecycle book (`life::Book`, whose reap
/// frees the place's memory, grants and handles for the next owner) and the launch book to what they were before.
#[test]
fn many_launch_exit_and_crash_cycles_return_both_books_to_where_they_began() {
    use crate::life::{Book, Phase, Reap};
    let mut s = svc();
    let mut book: Book<4> = Book::new();
    let c = conn(HOME, FULL, 0);
    let ends =
        [End::Exit(0), End::Fault { cause: 5, tval: 0, pc: 0, frame: false }, End::Budget, End::Killed, End::Exit(-1)];
    let mut seq = 0u32;
    let mut done = 0u32;
    for n in 0..250u32 {
        let (name, index) = if n % 3 == 0 { ("Status", STATUS) } else { ("Settings", SETTINGS) };
        assert_eq!(book.phase(index), Some(Phase::Free), "cycle {n}: the place is free to start");
        assert_eq!(ask(&mut s, &c, Request::Spawn { name, arg: 0 }, n + 1).0, SvcOut::Hold);
        let l = s.launcher.next_start(T0).unwrap();
        assert_eq!(l.index, index);
        book.begin_group(index, 0).unwrap();
        seq += 1;
        book.sent(index, seq).unwrap();
        if n % 11 == 7 {
            // core 1 refuses the start: the place goes to its reap and the Spawn answers an error
            book.started(index, false, seq).unwrap();
            s.launcher.ended(index, End::Killed);
            assert_eq!(polled(&mut s), [(0, Err(err::EIO as i32))]);
        } else {
            book.started(index, true, seq).unwrap();
            s.launcher.started(index, 0x400 + n);
            assert_eq!(polled(&mut s), [(0, Ok(Reply::Spawned { pid: 0x400 + n }))]);
            if n % 5 == 4 {
                // a kill: requested, taken by the kernel once, and the end that follows is the kill's
                let (out, b) = ask(&mut s, &c, Request::Kill { pid: 0x400 + n }, 99);
                assert_eq!(replied(out, &b), Ok(Reply::KillSent));
                assert_eq!(s.launcher.take_kill(), Some(index));
                assert!(book.kill(index).unwrap());
                book.ended(index, End::Killed).unwrap();
                s.launcher.ended(index, End::Killed);
            } else {
                let end = ends[n as usize % ends.len()];
                book.ended(index, end).unwrap();
                s.launcher.ended(index, end);
            }
        }
        // the reap waits once for core 1's view drop, then the place is free
        assert_eq!(book.reaped(index, Reap::Wait), Ok(false));
        assert_eq!(book.reaped(index, Reap::Done { zeroed: true }), Ok(true));
        done += 1;
        assert!(book.settled(), "cycle {n}: nothing starting or waiting for its reap");
        assert_eq!(book.count(Phase::Free), 4);
        assert!(polled(&mut s).is_empty());
        assert_eq!(s.launcher.take_kill(), None);
        assert!(s.launcher.next_start(T0).is_none());
    }
    let k = book.counters;
    assert_eq!(k.reaped, done, "every life was reaped, none twice");
    assert_eq!(k.started + k.refused, done, "every start was either run or refused");
    assert_eq!(k.exits + k.faults + k.budgets + k.kills, k.started, "every process that ran ended once");
}

// ---- an app from the card (#634) ----

const HELLO_PLACE: usize = 8;

fn spawn_card(s: &mut ProcSvc<'static, Bufs>, name: &str, txn: u32) -> SvcOut {
    ask(s, &conn(HOME, FULL, 0), Request::Spawn { name, arg: 0 }, txn).0
}

#[test]
fn a_card_app_is_loaded_placed_started_and_named_to_services() {
    let mut s = svc();
    assert_eq!(spawn_card(&mut s, "hello", 1), SvcOut::Hold);
    assert!(s.launcher.next_start(T0).is_none(), "its image is not in the table");
    assert_eq!(s.launcher.next_load(T0), Some("hello"));
    assert_eq!(s.launcher.next_load(T0), None, "asked for once");
    assert_eq!(s.launcher.identity(HELLO_PLACE), None, "no place yet");
    assert!(s.launcher.loaded(HELLO_PLACE, 1));
    assert!(s.launcher.owns(HELLO_PLACE) && !s.launcher.owns(HELLO_PLACE + 1));
    assert_eq!(s.launcher.name(HELLO_PLACE), Some("hello"));
    assert_eq!(s.launcher.identity(HELLO_PLACE), Some("hello"), "from before its first instruction");
    // whose message it is cannot be told while it starts
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x1008), Err(err::EAGAIN));
    s.launcher.started(HELLO_PLACE, 0x1018);
    // a late message of the place's last tenant does not get this app's name (#953)
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x1018), Ok(Some("hello")));
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x1008), Ok(None));
    assert_eq!(s.launcher.identity_of(HELLO_PLACE + 1, 0x1018), Ok(None));
    assert_eq!(polled(&mut s), [(0, Ok(Reply::Spawned { pid: 0x1018 }))]);
    assert_eq!(spawn_card(&mut s, "hello", 2), SvcOut::Fail(err::EBUSY), "one instance of an app");
    let (out, _) = ask(&mut s, &conn(HOME, FULL, 0), Request::Kill { pid: 0x1018 }, 3);
    assert!(matches!(out, SvcOut::Reply { .. }));
    assert_eq!(s.launcher.take_kill(), Some(HELLO_PLACE));
    s.launcher.ended(HELLO_PLACE, End::Killed);
    assert_eq!(s.launcher.identity(HELLO_PLACE), None, "an ended app has no identity");
    // and again, a fresh instance
    assert_eq!(spawn_card(&mut s, "hello", 4), SvcOut::Hold);
    assert_eq!(s.launcher.next_load(T0), Some("hello"));
}

#[test]
fn a_card_app_cannot_take_a_built_ins_name_or_a_system_place() {
    let mut s = svc();
    for name in ["home", "settings", "updater", "Settings2", "../x", "A", ""] {
        assert_eq!(spawn_card(&mut s, name, 1), SvcOut::Fail(err::ENOENT), "{name}");
    }
    assert_eq!(s.launcher.next_load(T0), None);
    assert_eq!(spawn_card(&mut s, "hello", 2), SvcOut::Hold);
    s.launcher.next_load(T0);
    assert!(!s.launcher.loaded(1, 1), "an image linked for a core app's place");
    assert_eq!(polled(&mut s), [(0, Err(err::EINVAL as i32))]);
}

#[test]
fn a_card_load_fails_waits_and_is_dropped_like_any_launch() {
    let mut s = svc();
    assert_eq!(spawn_card(&mut s, "gone", 1), SvcOut::Hold);
    s.launcher.next_load(T0);
    s.launcher.load_refused(err::ENOENT);
    assert_eq!(polled(&mut s), [(0, Err(err::ENOENT as i32))]);
    // the job slot is busy: asked again after a pause, until the launch's own bound
    assert_eq!(spawn_card(&mut s, "hello", 2), SvcOut::Hold);
    s.launcher.next_load(T0);
    s.launcher.load_deferred(T0);
    assert_eq!(s.launcher.next_load(T0), None);
    assert_eq!(s.launcher.next_load(T0 + RETRY_MS), Some("hello"));
    s.launcher.load_deferred(T0 + WAIT_MS + 1);
    assert_eq!(polled(&mut s), [(0, Err(err::EBUSY as i32))]);
    // the shell gave up while the image was on its way: nothing is started
    assert_eq!(spawn_card(&mut s, "hello", 3), SvcOut::Hold);
    s.launcher.next_load(T0);
    s.launcher.cancel(0);
    assert!(!s.launcher.loaded(HELLO_PLACE, 1));
    assert!(polled(&mut s).is_empty());
    assert_eq!(spawn_card(&mut s, "hello", 4), SvcOut::Hold, "the slot is free again");
}

// ---- a second card app beside the first (#880) ----

/// Spawns `name`, hands over an image for `place` (a group of `places`) and starts it as `pid`.
fn run_card(s: &mut ProcSvc<'static, Bufs>, name: &str, place: usize, places: usize, pid: u32) {
    assert_eq!(spawn_card(s, name, pid), SvcOut::Hold, "{name}");
    assert_eq!(s.launcher.next_load(T0), Some(name));
    assert!(s.launcher.loaded(place, places), "{name}");
    s.launcher.started(place, pid);
    assert_eq!(polled(s), [(0, Ok(Reply::Spawned { pid }))]);
}

fn state_of(s: &mut ProcSvc<'static, Bufs>, pid: u32) -> Result<Reply, i32> {
    let (out, b) = ask(s, &conn(HOME, FULL, 0), Request::State { pid }, 77);
    replied(out, &b)
}

#[test]
fn two_card_apps_run_side_by_side_and_end_in_either_order() {
    let running = Ok(Reply::State(State::Running));
    for first in [0, 1] {
        let mut s = svc();
        let apps = [("mesh", 8, 0x108), ("notes", 9, 0x109)];
        for (name, place, pid) in apps {
            run_card(&mut s, name, place, 1, pid);
        }
        for (name, place, pid) in apps {
            assert!(s.launcher.owns(place));
            assert_eq!((s.launcher.name(place), s.launcher.identity(place)), (Some(name), Some(name)));
            assert_eq!(state_of(&mut s, pid), running);
        }
        let (gone, left) = (apps[first], apps[1 - first]);
        s.launcher.ended(gone.1, End::Exit(0));
        assert_eq!(s.launcher.identity(gone.1), None, "an ended app has no identity");
        assert_eq!(state_of(&mut s, left.2), running);
        assert_eq!(s.launcher.identity(left.1), Some(left.0));
        assert_eq!(state_of(&mut s, gone.2), Ok(Reply::State(State::Exited { code: 0 })));
        s.launcher.ended(left.1, End::Exit(0));
        assert_eq!(s.launcher.identity(left.1), None);
    }
}

/// What a service trusts about a message's sender (#953) with two card apps up (#880): each by its own pid, in either
/// record, and one that is starting holds up nobody but itself.
#[test]
fn each_of_two_card_apps_is_named_by_its_own_pid() {
    let mut s = svc();
    run_card(&mut s, "meshcore", 12, 4, 0x100c);
    assert_eq!(spawn_card(&mut s, "hello", 2), SvcOut::Hold);
    assert_eq!(s.launcher.next_load(T0), Some("hello"));
    assert!(s.launcher.loaded(HELLO_PLACE, 1));
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x1018), Err(err::EAGAIN), "starting");
    assert_eq!(s.launcher.identity_of(12, 0x100c), Ok(Some("meshcore")), "not held up by the other's start");
    s.launcher.started(HELLO_PLACE, 0x1018);
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x1018), Ok(Some("hello")));
    assert_eq!(s.launcher.identity_of(12, 0x100c), Ok(Some("meshcore")));
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x100c), Ok(None), "the other's pid");
    assert_eq!(s.launcher.identity_of(12, 0x1018), Ok(None), "the other's pid");
    // the first one ends: the second keeps its name
    s.launcher.ended(12, End::Killed);
    assert_eq!(s.launcher.identity_of(12, 0x100c), Ok(None));
    assert_eq!(s.launcher.identity_of(HELLO_PLACE, 0x1018), Ok(Some("hello")));
}

#[test]
fn a_third_card_app_and_the_same_id_twice_are_refused() {
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 1, 0x108);
    assert_eq!(spawn_card(&mut s, "mesh", 1), SvcOut::Fail(err::EBUSY));
    run_card(&mut s, "notes", 9, 1, 0x109);
    for name in ["mesh", "notes", "third"] {
        assert_eq!(spawn_card(&mut s, name, 2), SvcOut::Fail(err::EBUSY), "{name}");
    }
    let (out, _) = ask(&mut s, &conn(HOME, FULL, 0), Request::State { pid: 0x999 }, 3);
    assert_eq!(out, SvcOut::Fail(err::ENOENT), "a stale pid");
}

#[test]
fn the_second_load_waits_for_the_first_and_a_record_without_a_place_is_no_process() {
    let mut s = svc();
    assert_eq!(spawn_card(&mut s, "mesh", 1), SvcOut::Hold);
    assert_eq!(s.launcher.next_load(T0), Some("mesh"));
    assert_eq!(spawn_card(&mut s, "notes", 2), SvcOut::Hold);
    assert_eq!(s.launcher.next_load(T0), None, "one image on the stage at a time");
    assert!(!s.launcher.owns(u8::MAX as usize));
    assert_eq!(s.launcher.name(u8::MAX as usize), None);
    assert!(s.launcher.loaded(8, 1));
    assert_eq!(s.launcher.next_load(T0), Some("notes"));
    s.launcher.load_refused(err::ENOENT);
    assert_eq!(polled(&mut s), [(0, Err(err::ENOENT as i32))]);
    assert_eq!(s.launcher.identity(8), Some("mesh"), "the refusal was the other one's");
}

#[test]
fn a_group_that_overlaps_the_other_apps_places_is_refused() {
    for (mine, theirs) in [((8, 2), (9, 1)), ((9, 1), (8, 2)), ((8, 1), (8, 1)), ((12, 4), (14, 2))] {
        let mut s = svc();
        run_card(&mut s, "mesh", mine.0, mine.1, 0x108);
        assert_eq!(spawn_card(&mut s, "notes", 1), SvcOut::Hold);
        s.launcher.next_load(T0);
        assert!(!s.launcher.loaded(theirs.0, theirs.1), "{mine:?} {theirs:?}");
        assert_eq!(polled(&mut s), [(0, Err(err::EBUSY as i32))]);
        assert_eq!(s.launcher.identity(mine.0), Some("mesh"));
    }
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 2, 0x108);
    run_card(&mut s, "notes", 10, 2, 0x10a);
}

#[test]
fn a_place_passes_on_with_its_name_and_a_put_off_start_holds_none() {
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 1, 0x108);
    s.launcher.ended(8, End::Exit(3));
    run_card(&mut s, "notes", 8, 1, 0x208);
    assert_eq!((s.launcher.name(8), s.launcher.identity(8)), (Some("notes"), Some("notes")));
    assert_eq!(state_of(&mut s, 0x108), Ok(Reply::State(State::Exited { code: 3 })), "the last end is kept");

    // a start the reaper is not ready for holds no place: the other app may take it, this one then may not
    let mut s = svc();
    assert_eq!(spawn_card(&mut s, "mesh", 1), SvcOut::Hold);
    s.launcher.next_load(T0);
    assert!(s.launcher.loaded(8, 1));
    s.launcher.deferred(8, T0);
    assert!(!s.launcher.owns(8));
    run_card(&mut s, "notes", 8, 1, 0x208);
    assert_eq!(s.launcher.next_load(T0 + RETRY_MS), Some("mesh"));
    assert!(!s.launcher.loaded(8, 1));
    assert_eq!(polled(&mut s), [(0, Err(err::EBUSY as i32))]);
    assert_eq!(s.launcher.identity(8), Some("notes"));
}

/// The reaper's line names the app whose place it frees, also when the next app's image was for it already.
#[test]
fn an_ended_app_keeps_its_place_until_the_next_one_is_up_there() {
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 1, 0x108);
    s.launcher.ended(8, End::Exit(0));
    assert_eq!(spawn_card(&mut s, "notes", 1), SvcOut::Hold);
    s.launcher.next_load(T0);
    assert!(s.launcher.loaded(8, 1));
    assert_eq!(s.launcher.identity(8), Some("notes"), "the one on its way, not the ended one");
    s.launcher.deferred(8, T0);
    assert_eq!(s.launcher.name(8), Some("mesh"), "not reaped yet: still its place");
}

#[test]
fn an_orphaned_card_app_does_not_touch_the_other() {
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 1, 0x108);
    assert_eq!(spawn_card(&mut s, "notes", 1), SvcOut::Hold);
    s.launcher.next_load(T0);
    assert!(s.launcher.loaded(9, 1));
    s.launcher.cancel(0);
    s.launcher.started(9, 0x109);
    assert_eq!(s.launcher.take_kill(), Some(9));
    assert_eq!(s.launcher.take_kill(), None);
    s.launcher.ended(9, End::Killed);
    assert_eq!(s.launcher.identity(8), Some("mesh"));
    assert_eq!(state_of(&mut s, 0x108), Ok(Reply::State(State::Running)));
}

/// Both card records ended (#961): the third app takes the one whose end was read, else the older end, so a fault nobody
/// has heard of yet is still told.
#[test]
fn a_third_card_app_keeps_the_end_that_nobody_read() {
    let faulted = Ok(Reply::State(State::Killed { reason: EndReason::Fault }));
    let fault = End::Fault { cause: 2, tval: 0, pc: 0, frame: false };
    // the app in front ended first, then the parked one (slot 0) faulted: neither end read yet, the older one goes
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 1, 0x108);
    run_card(&mut s, "notes", 9, 1, 0x109);
    s.launcher.ended(9, End::Exit(0));
    s.launcher.ended(8, fault);
    run_card(&mut s, "third", 10, 1, 0x10a);
    assert_eq!(state_of(&mut s, 0x108), faulted);
    let (out, _) = ask(&mut s, &conn(HOME, FULL, 0), Request::State { pid: 0x109 }, 3);
    assert_eq!(out, SvcOut::Fail(err::ENOENT), "the older end made way");

    // the newer end was read, the older one in slot 0 was not: the read one goes
    let mut s = svc();
    run_card(&mut s, "mesh", 8, 1, 0x108);
    run_card(&mut s, "notes", 9, 1, 0x109);
    s.launcher.ended(8, fault);
    s.launcher.ended(9, End::Exit(0));
    assert_eq!(state_of(&mut s, 0x109), Ok(Reply::State(State::Exited { code: 0 })));
    run_card(&mut s, "third", 10, 1, 0x10a);
    assert_eq!(state_of(&mut s, 0x108), faulted);
}
