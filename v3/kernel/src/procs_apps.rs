//! The #618 stage's processes: two apps built as their own crates (apps/worker, apps/rogue), linked for the app slots
//! on their own and loaded by core 0 into core 1's process table (as `procs::prepare` does for the spinners).
//!
//! `worker` is the well-behaved process: it only counts rounds and checks its own memory and handle. `rogue` misbehaves
//! as its mode says (apps/rogue). Termination here gives everything back (`Kernel::reclaim`).
use crate::loader::{self, LoadError};
use crate::platform;
use crate::procs;
use crate::sched::{self, Supervisor};

static WORKER: &[u8] = include_bytes!(env!("LICHEN_APP_WORKER"));
static ROGUE: &[u8] = include_bytes!(env!("LICHEN_APP_ROGUE"));
/// The same crate linked for slot 0 (an image runs only in the slot it was linked for).
static ROGUE_SLOT0: &[u8] = include_bytes!(env!("LICHEN_APP_ROGUE0"));

/// The worker is process 0 (slot 0), the rogue process 1 (slot 1); idle is `procs::IDLE`.
pub const WORKER_SLOT: usize = 0;
pub const ROGUE_SLOT: usize = 1;
/// apps/rogue's modes (its a0), PING's count of one-byte WRITEs and EXIT's code: one definition in lichen_abi.
pub use lichen_abi::rogue::{CRASH, EXIT, EXIT_CODE as ROGUE_EXIT_CODE, PING, PINGS, SPIN, WRITE_LOOP};
/// Where in the worker's data the crashing rogue stores: inside its canary block, so a store that got through would
/// also end the worker.
pub const TARGET_OFFSET: usize = 64;

/// The address the rogue attacks.
pub fn target() -> usize {
    platform::slot(WORKER_SLOT).data + TARGET_OFFSET
}

/// Core 0: core 1's table gets the worker and a rogue in `mode`, which ends on `cycle_budget` cycles (None: no budget).
/// Same hand-off rules as `procs::prepare`.
pub fn prepare_pair(mode: usize, cycle_budget: Option<u64>) -> Result<(), LoadError> {
    prepare_pair_ping(0, mode, cycle_budget)
}

/// As `prepare_pair`, with the worker also a pinger: a forwarded WRITE every `ping_every` rounds (0: never).
pub fn prepare_pair_ping(ping_every: usize, mode: usize, cycle_budget: Option<u64>) -> Result<(), LoadError> {
    let k = fresh();
    let s = platform::slot(WORKER_SLOT);
    loader::load(k, WORKER_SLOT, "worker", WORKER, s, [ping_every, 0, 0, 0], None)?;
    let s = platform::slot(ROGUE_SLOT);
    loader::load(k, ROGUE_SLOT, "rogue", ROGUE, s, [mode, target(), 0, 0], None)?;
    k.procs[ROGUE_SLOT].cycle_budget = cycle_budget;
    procs::install_idle(k);
    Ok(())
}

/// Core 0 (#625): the rogue alone in slot 0 calling the echo service, with the service in its grant or (`granted`
/// false) without it, to be refused.
#[cfg(not(feature = "check-a"))]
pub fn prepare_ipc_echo(granted: bool) -> Result<(), LoadError> {
    prepare_solo(lichen_abi::rogue::IPC_ECHO)?;
    if granted {
        // SAFETY: as in `fresh`: core 1 waits for OP_PROCS, this is the only reference to its table.
        let k = unsafe { sched::of(1) };
        let g = &mut k.procs[WORKER_SLOT].grant;
        *g = g.with_services(1 << lichen_abi::svc::id::ECHO);
    }
    Ok(())
}

/// Core 0 (#625): the app-to-app ping-pong. The rogue serves in slot 0 (IPC_SERVE) and calls from slot 1
/// (IPC_CLIENT), each with its end of one endpoint as a1.
#[cfg(not(feature = "check-a"))]
pub fn prepare_ipc_pair() -> Result<(), LoadError> {
    use lichen_abi::rogue::{IPC_CLIENT, IPC_SERVE};
    let k = fresh();
    let s = platform::slot(WORKER_SLOT);
    loader::load(k, WORKER_SLOT, "server", ROGUE_SLOT0, s, [IPC_SERVE, 0, 0, 0], None)?;
    let s = platform::slot(ROGUE_SLOT);
    loader::load(k, ROGUE_SLOT, "client", ROGUE, s, [IPC_CLIENT, 0, 0, 0], None)?;
    let (srv, cli) = crate::ipc::pair(k, WORKER_SLOT, ROGUE_SLOT).ok_or(LoadError::TooBig)?;
    k.procs[WORKER_SLOT].ctx.regs[11] = srv;
    k.procs[ROGUE_SLOT].ctx.regs[11] = cli;
    procs::install_idle(k);
    Ok(())
}

/// Core 0: the rogue in EXIT mode alone in the worker's slot, over the code core 1 ran from there before.
pub fn prepare_replace() -> Result<(), LoadError> {
    prepare_solo(EXIT)
}

/// Core 0: the rogue in `mode` alone, in slot 0 (a stage needs process 0), with idle.
pub fn prepare_solo(mode: usize) -> Result<(), LoadError> {
    let k = fresh();
    let s = platform::slot(WORKER_SLOT);
    loader::load(k, WORKER_SLOT, "rogue", ROGUE_SLOT0, s, [mode, 0, 0, 0], None)?;
    procs::install_idle(k);
    Ok(())
}

fn fresh() -> &'static mut sched::Kernel {
    // SAFETY: core 1 does not use its Kernel until OP_PROCS (see `procs::prepare`); this is the only reference to it.
    let k = unsafe { sched::of(1) };
    k.reset();
    k.sup = Supervisor::Procs;
    k.reclaim = true;
    k
}
