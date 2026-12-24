//! The kernel side of handles, notifications and timers (#625): `lichen_kcore::objects` decides, this file does what
//! it asks on this hart's process table (`Mach`) and turns the syscalls' registers into its calls. IPC and SVC go
//! through the router (`ipc`). The contract is v3/docs/abi.md, "Kernel objects".
use crate::sched::{Kernel, Pcb, State, MAX_PROCS};
use lichen_abi::sys;
use lichen_kcore::account::{after_trap, event_wait_restarts};
use lichen_kcore::handles::Handles;
use lichen_kcore::handles::Obj;
use lichen_kcore::objects::{Machine, Objects, Step};

/// The process table as kcore's `Machine`; the cancels it is asked for are collected for `ipc` (`cancels`).
pub struct Mach<'a> {
    pub procs: &'a mut [Pcb; MAX_PROCS],
    pub cancels: u32,
}

impl Machine for Mach<'_> {
    fn cancel(&mut self, p: usize) {
        self.cancels |= 1 << p;
    }
    fn wake(&mut self, p: usize, a0: isize) {
        let q = &mut self.procs[p];
        // only a process blocked on an object; a forwarded call's wait (#619) is woken by its reply alone
        if q.state == State::Blocked {
            q.ctx.regs[10] = a0 as usize;
            q.state = State::Ready;
        }
    }
}

/// TIME_MONO microseconds on this hart.
pub fn now_us() -> u64 {
    #[cfg(feature = "esp32p4")]
    return crate::timebase::now_us();
    #[cfg(not(feature = "esp32p4"))]
    crate::platform::now_us()
}

/// The time moved on (a tick, or core 1's idle wait): due timers fire, expired waits end.
pub fn expire(k: &mut Kernel) {
    // dead shared-memory blocks the last reap could not give back (a window was still loaded, #626)
    if k.objects.shm.pending() {
        crate::shm::sync(k);
    }
    // the tick path: nothing armed and nobody waiting with a deadline costs no clock read
    if !k.objects.pending() {
        return;
    }
    let now = now_us();
    let mut m = Mach { procs: &mut k.procs, cancels: 0 };
    k.objects.expire(now, &mut m);
    let cancels = m.cancels;
    // calls to the router past their deadline: withdrawn there (`ipc::flush` sends them)
    for p in (0..MAX_PROCS).filter(|p| cancels & 1 << p != 0) {
        k.ipc.want_cancel(p);
    }
}

/// Process `i` ended: a call to the router in flight is withdrawn and its answer, when it comes, let go; the router
/// hears of the end (`ipc::client::orphan`); its waits and handles go.
pub fn ended(k: &mut Kernel, i: usize) {
    k.ipc.orphan(i);
    release(k, i);
}

/// Place `i` takes a new process (the loader; the place is not busy, `loader`): nothing of the last one stays in the
/// objects or the handle table. No Ended notice: the last process's end sent one already.
pub fn release(k: &mut Kernel, i: usize) {
    k.objects.release_proc(i, &mut k.handles);
    crate::shm::sync(k);
}

/// EP_BIND (#766): the gate checked the endpoint (RECV); the notification is `ep_bind_args`'.
fn ep_bind(
    ob: &mut Objects<MAX_PROCS>,
    h: &Handles<MAX_PROCS>,
    m: &mut Mach,
    cur: usize,
    ep: Obj,
    a: [usize; 6],
) -> isize {
    match lichen_kcore::syscall::ep_bind_args(h, cur, a[1], a[2]) {
        Ok(n) => ob.ep_bind(cur, ep, n, m),
        Err(e) => e,
    }
}

/// The handlers of the object calls `gate` passed (`obj` is the checked handle argument): None for any other call.
pub fn call(k: &mut Kernel, cur: usize, nr: usize, a: [usize; 6], obj: Option<Obj>) -> Option<Step> {
    if let Some(v) = crate::shm::call(k, cur, nr, a, obj) {
        return Some(Step::Done(v));
    }
    // the calls below that take a handle always have one (`gate` checked it); the rest never read `o`
    let o = obj.unwrap_or(Obj { kind: lichen_abi::rights::Kind::Legacy, rights: 0, object: 0, badge: 0 });
    let (ob, h) = (&mut k.objects, &mut k.handles);
    let mut m = Mach { procs: &mut k.procs, cancels: 0 };
    let done = Step::Done;
    Some(match nr {
        sys::SLEEP => ob.sleep(cur, a[0] as u32, now_us()),
        sys::HANDLE_CLOSE => {
            let r = ob.close(cur, a[0], h);
            // closing the handle a window was mapped through, or the REVOKE handle, changes views (#626)
            crate::shm::sync(k);
            done(r)
        }
        sys::HANDLE_DUP => done(ob.dup(cur, o, a[1] as u32, h)),
        sys::HANDLE_INFO => done(lichen_abi::rights::info(o.kind, o.rights)),
        sys::NOTIFY_CREATE => done(ob.notify_create(cur, h)),
        sys::NOTIFY_SIGNAL => done(ob.signal(cur, o, a[1] as u32, &mut m)),
        sys::EVENT_WAIT => {
            let others = ob.from_others(cur, o);
            let step = ob.event_wait(cur, o, a[1] as u32, now_us());
            // a timed wait that found an event pending is a wait for the runaway watchdog (#708, review M2), unless the
            // app raised it itself (#903)
            if let Step::Done(bits) = step
                && event_wait_restarts(a[1] as u32, bits, others)
            {
                let p = &mut k.procs[cur];
                p.cycle_budget = after_trap(true, false, p.grant.origin, true, p.meter.cycles(), p.cycle_budget).0;
            }
            step
        }
        sys::TIMER_CREATE => done(ob.timer_create(cur, o, a[1] as u32, h)),
        sys::TIMER_SET => {
            let deadline = (a[2] as u32 as u64) << 32 | a[1] as u32 as u64;
            done(ob.timer_set(cur, o, deadline, a[3] as u32, now_us(), &mut m))
        }
        sys::TIMER_CANCEL => done(ob.timer_cancel(o)),
        sys::EP_BIND => done(ep_bind(ob, h, &mut m, cur, o, a)),
        _ => return None,
    })
}
