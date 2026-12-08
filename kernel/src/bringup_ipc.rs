//! #625 bench rows, check-b, inside the #618 app stages: IPC through the router on core 0 (#624 decision 7), from U
//! processes on core 1 making real ecalls.
//!   refuse  the rogue alone calls SVC_CONNECT(ECHO) without the service in its grant: refused (EPERM) on core 1,
//!           before core 0 is asked. The done-when's "an app without the capability gets a refusal".
//!   svc     the same with the service granted: IPC_ROUNDS checked calls to the echo service, each a round trip core
//!           1 -> core 0 -> core 1 (PERF kernel.ipc.svc_rtt, nothing else runs, so core 1 waits in the trap).
//!   app     the app-to-app ping-pong: one rogue serves (RECV, REPLY), the other calls, IPC_ROUNDS times, every message
//!           through the router on core 0 (PERF kernel.ipc.app_rtt: the caller's round trip, server turn included).
use crate::bringup::record;
use crate::bringup_fwd::load;
#[cfg(feature = "perf")]
use crate::bringup_fwd::perf_line;
use crate::bringup_procs::{alive, stage};
#[cfg(feature = "perf")]
use crate::forward;
use crate::procs;
use crate::procs_apps::{self as apps, ROGUE_SLOT, WORKER_SLOT};
use crate::sched::{self, End};
use crate::smp::Link;
use lichen_abi::rogue::{IPC_REFUSED, IPC_ROUNDS};
use lichen_kcore::check::Tally;

/// Each stage ends once its apps exited and idle ran a tick; this deadline only bounds a hang.
const DEADLINE_MS: u32 = 300;

pub fn run(t: &mut Tally, l: &mut Link, cpu_hz: u64) {
    refuse(t, l);
    svc(t, l, cpu_hz);
    app(t, l, cpu_hz);
}

// The rounds are judged by the apps' exit codes (each exits 0 only after IPC_ROUNDS checked calls or replies) and by
// the calls core 1 forwarded. Their round counters cannot be read back: the stages reclaim an ended app's memory
// (`Kernel::reclaim`), so the word is 0 by the time core 0 looks (the 591aa0ae bench run).

fn refuse(t: &mut Tally, l: &mut Link) {
    if !load(t, "ipc.refuse.load", || apps::prepare_ipc_echo(false)) {
        return;
    }
    let outcome = stage(t, l, "ipc.refuse", DEADLINE_MS, 1)[0];
    // SAFETY: core 1 replied, so its stage is over; the only reference on core 0.
    let k = unsafe { sched::of(1) };
    let r = &k.procs[WORKER_SLOT];
    record(
        t,
        "ipc.refuse",
        Some(outcome == procs::DONE && r.end == Some(End::Exit(IPC_REFUSED)) && k.fwd.sent == 0),
        format_args!(
            "SVC_CONNECT(echo) without the service in the grant: ended {:x?} (want Exit({IPC_REFUSED}): EPERM), \
             {} calls left core 1 (want 0); stage outcome {outcome}",
            r.end, k.fwd.sent
        ),
    );
}

#[cfg_attr(not(feature = "perf"), allow(unused_variables))]
fn svc(t: &mut Tally, l: &mut Link, cpu_hz: u64) {
    if !load(t, "ipc.svc.load", || apps::prepare_ipc_echo(true)) {
        return;
    }
    let outcome = stage(t, l, "ipc.svc", DEADLINE_MS, 1)[0];
    // SAFETY: as in `refuse`.
    let k = unsafe { sched::of(1) };
    let r = &k.procs[WORKER_SLOT];
    // SVC_CONNECT plus IPC_ROUNDS calls, all through core 0
    let want = IPC_ROUNDS + 1;
    record(
        t,
        "ipc.svc",
        Some(outcome == procs::DONE && r.end == Some(End::Exit(0)) && k.fwd.sent == want && k.calls.stale == 0),
        format_args!(
            "the rogue connected to the echo service and made {IPC_ROUNDS} checked calls: ended {:x?} (want Exit(0), \
             only after every reply matched its request; 9 = a call failed, 10 = a wrong reply); core 1 sent {} (want \
             {want}), answered in the trap {}, later {}, refused {}, stale {}; stage outcome {outcome}",
            r.end, k.fwd.sent, k.fwd.fast, k.fwd.slow, k.fwd.refused, k.calls.stale
        ),
    );
    #[cfg(feature = "perf")]
    // SAFETY: core 1 is done with its samples.
    perf_line("kernel.ipc.svc_rtt", &mut unsafe { forward::perf() }.fast, cpu_hz);
    alive(t, l, "ipc.alive");
}

#[cfg_attr(not(feature = "perf"), allow(unused_variables))]
fn app(t: &mut Tally, l: &mut Link, cpu_hz: u64) {
    if !load(t, "ipc.app.load", apps::prepare_ipc_pair) {
        return;
    }
    #[cfg(feature = "perf")]
    forward::sample_only(Some(ROGUE_SLOT));
    let outcome = stage(t, l, "ipc.app", DEADLINE_MS, 1)[0];
    #[cfg(feature = "perf")]
    forward::sample_only(None);
    // SAFETY: as in `refuse`.
    let k = unsafe { sched::of(1) };
    let (s, c) = (&k.procs[WORKER_SLOT], &k.procs[ROGUE_SLOT]);
    // per round: the client's CALL, the server's RECV and REPLY
    let want = 3 * IPC_ROUNDS;
    record(
        t,
        "ipc.app",
        Some(
            outcome == procs::DONE
                && s.end == Some(End::Exit(0))
                && c.end == Some(End::Exit(0))
                && k.fwd.sent == want
                && k.calls.stale == 0,
        ),
        format_args!(
            "two apps ping-ponged {IPC_ROUNDS} rounds through the router: server ended {:x?}, client {:x?} (want \
             Exit(0) each, only after every round checked; 9/10 client call/reply, 11/12 server receive/reply); core 1 \
             sent {} (want {want}), stale {}; stage outcome {outcome}",
            s.end, c.end, k.fwd.sent, k.calls.stale
        ),
    );
    #[cfg(feature = "perf")]
    {
        // SAFETY: core 1 is done with its samples. The client's calls only (`sample_only`): fast and slow together.
        let p = unsafe { forward::perf() };
        for i in 0..p.fast.n {
            let v = p.fast.buf[i];
            p.slow.push(v);
        }
        perf_line("kernel.ipc.app_rtt", &mut p.slow, cpu_hz);
    }
    alive(t, l, "ipc.alive2");
}
