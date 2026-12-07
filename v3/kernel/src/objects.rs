//! The kernel side of handles, notifications and timers (#625 group a): `lichen_kcore::objects` decides, this file
//! does what it asks on this hart's process table (`Mach`) and turns the syscalls' registers into its calls. IPC and
//! SVC (group b) go through core 0 and are not wired here yet. The contract is v3/docs/abi.md, "Kernel objects".
use crate::sched::{Kernel, Pcb, State, MAX_PROCS};
use lichen_abi::kobj::IpcDesc;
use lichen_abi::sys;
use lichen_kcore::handles::Obj;
use lichen_kcore::objects::{Machine, Step};

/// The process table as kcore's `Machine`.
pub struct Mach<'a> {
    pub procs: &'a mut [Pcb; MAX_PROCS],
}

impl Machine for Mach<'_> {
    // Only IPC copies or writes out-words, and no IPC call reaches kcore on this hart before group b: a call here
    // would be a kernel bug, so it does nothing rather than touch memory nobody checked.
    fn copy(&mut self, _from: usize, _src: u32, _to: usize, _dst: u32, _len: usize) {}
    fn write_out(&mut self, _p: usize, _desc: u32, _out: &[u8; IpcDesc::OUT_SIZE]) {}
    fn wake(&mut self, p: usize, a0: isize) {
        let q = &mut self.procs[p];
        // only a process blocked on an object; a forwarded call's wait (#619) is woken by its reply alone
        if q.state == State::Blocked {
            q.ctx.regs[10] = a0 as usize;
            q.state = State::Ready;
        }
    }
    fn pid(&self, p: usize) -> u32 {
        self.procs[p].pid
    }
    fn caps(&self, p: usize) -> u32 {
        self.procs[p].grant.caps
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
    k.objects.expire(now, &mut Mach { procs: &mut k.procs });
}

/// Process `i` ended or its place is reused: nothing of it stays in the objects or the handle table.
pub fn release(k: &mut Kernel, i: usize) {
    k.objects.release_proc(i, &mut k.handles, &mut Mach { procs: &mut k.procs });
    crate::shm::sync(k);
}

/// The handlers of the object calls `gate` passed (`obj` is the checked handle argument): None for any other call.
pub fn call(k: &mut Kernel, cur: usize, nr: usize, a: [usize; 6], obj: Option<Obj>) -> Option<Step> {
    if let Some(v) = crate::shm::call(k, cur, nr, a, obj) {
        return Some(Step::Done(v));
    }
    // the calls below that take a handle always have one (`gate` checked it); the rest never read `o`
    let o = obj.unwrap_or(Obj { kind: lichen_abi::rights::Kind::Legacy, rights: 0, object: 0, badge: 0 });
    let (ob, h) = (&mut k.objects, &mut k.handles);
    let mut m = Mach { procs: &mut k.procs };
    let done = Step::Done;
    Some(match nr {
        sys::SLEEP => ob.sleep(cur, a[0] as u32, now_us()),
        sys::HANDLE_CLOSE => {
            let r = ob.close(cur, a[0], h, &mut m);
            // closing the handle a window was mapped through, or the REVOKE handle, changes views (#626)
            crate::shm::sync(k);
            done(r)
        }
        sys::HANDLE_DUP => done(ob.dup(cur, o, a[1] as u32, h)),
        sys::HANDLE_INFO => done(lichen_abi::rights::info(o.kind, o.rights)),
        sys::NOTIFY_CREATE => done(ob.notify_create(cur, h)),
        sys::NOTIFY_SIGNAL => done(ob.signal(o, a[1] as u32, &mut m)),
        sys::EVENT_WAIT => ob.event_wait(cur, o, a[1] as u32, now_us()),
        sys::TIMER_CREATE => done(ob.timer_create(cur, o, a[1] as u32, h)),
        sys::TIMER_SET => {
            let deadline = (a[2] as u32 as u64) << 32 | a[1] as u32 as u64;
            done(ob.timer_set(o, deadline, a[3] as u32, now_us(), &mut m))
        }
        sys::TIMER_CANCEL => done(ob.timer_cancel(o)),
        _ => return None,
    })
}
