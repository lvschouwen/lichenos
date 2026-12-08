//! Peripheral interrupts on core 0 (#628): the interrupt matrix and the CLIC glued to `lichen_kcore::irq::Table`.
//!
//! Core 0 takes no trap for a peripheral. It sleeps in `wfi` with MIE clear (prod's serve loop, a check row), a routed
//! line that is pending and enabled wakes it, and `poll` dispatches: an owned line is masked and its bit posted to the
//! owning service (`take`), which clears the cause at its peripheral and calls `ack` to unmask the line; a line
//! nobody owns is masked and counted. So no service ever runs in a trap, nothing nests, and a source that stays up
//! costs its owner its device, not core 0 its loop (kcore::irq's storm limit bounds even an owner that acks blindly).
//! The bits become #625's notification once that lands.
//!
//! Core 1 never gets a peripheral line: `init` unroutes every source in its matrix but its doorbell, and `claim`
//! writes core 0's matrix only.
use crate::global::Global;
use crate::platform::hw;
use hw::intmtx::{self, Core};
use lichen_kcore::irq::{self as k, Fired, Owner, Table, Trigger};

pub use k::Error;

/// The services that own peripheral lines. The bench rows of check-a (#628) own the GPIO and SYSTIMER lines there.
pub const BENCH: Owner = Owner(0);
/// The keyboard service (#629): the chip's ~INT pin (GPIO_INTR0, when wired) and the I2C0 controller's end-of-transfer line.
pub const INPUT: Owner = Owner(1);

/// Lines the kernel keeps: the doorbell (core1.rs).
const RESERVED_LINES: u32 = 1 << (hw::core1::DOORBELL_LINE - k::EXT_BASE);

/// What core 0 has seen since boot, for the log and the bench rows.
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub delivered: u32,
    pub spurious: u32,
    pub storms: u32,
}

struct Irq {
    table: Table,
    delivered: u32,
}

static IRQ: Global<Irq> = Global::new(Irq { table: Table::new(RESERVED_LINES, intmtx::KERNEL_SOURCES), delivered: 0 });

/// Core 0's table. Safety: core 0 only, never in a trap except `stray` (whose trap cannot interrupt core 0's own
/// use: core 0 runs MIE clear wherever it holds this), and the reference ends with the caller's call.
fn irq() -> &'static mut Irq {
    debug_assert!(crate::smp::hartid() == 0);
    // SAFETY: see above; every public entry takes it once.
    unsafe { IRQ.get() }
}

/// What `init` found.
#[derive(Clone, Copy, Debug)]
pub struct Swept {
    /// Sources that were routed in core 0's and core 1's matrix (other than their doorbells) and are not now.
    pub stale: [u32; 2],
}

/// Unroute every source but the two doorbells and mask every external line of core 0's CLIC but the doorbell. Run
/// once on core 0 before any `claim`, after core 1 routed its doorbell (`smp::start`). Refused (`Error::Taken`, nothing
/// touched) once any line is claimed.
pub fn init() -> Result<Swept, Error> {
    // The sweep unroutes behind the table's back: with a line claimed it would strand that owner (rev-628 L3).
    if irq().table.allocated() != 0 {
        return Err(Error::Taken);
    }
    let stale = [
        intmtx::sweep(Core::C0, intmtx::src::FROM_CPU0 as usize),
        intmtx::sweep(Core::C1, intmtx::src::FROM_CPU1 as usize),
    ];
    hw::clic::mask_external(hw::core1::DOORBELL_LINE);
    Ok(Swept { stale })
}

/// Route `source` to a free line of core 0 for `owner`, masked: the owner unmasks it with `ack` once its peripheral is
/// set up. `Error::Route` if the matrix did not read back (the line is freed again).
pub fn claim(source: u8, owner: Owner, trigger: Trigger, prio: u8) -> Result<usize, Error> {
    let s = irq();
    let id = s.table.alloc(source, owner, trigger, prio)?;
    let attr = match trigger {
        Trigger::Level => hw::clic::ATTR_M_LEVEL,
        Trigger::Edge => hw::clic::ATTR_M_EDGE,
    };
    hw::clic::configure(id, attr, k::ctl(prio));
    if !intmtx::route(source as usize, id) {
        intmtx::unroute(source as usize);
        let _ = s.table.free(id, owner);
        return Err(Error::Route);
    }
    hw::clic::clear_pending(id);
    Ok(id)
}

/// The owner gives its line back: masked, unrouted, freed.
pub fn release(id: usize, owner: Owner) -> Result<(), Error> {
    let s = irq();
    s.table.mask(id, owner)?;
    hw::clic::set_enabled(id, false);
    let source = s.table.free(id, owner)?;
    intmtx::unroute(source as usize);
    hw::clic::clear_pending(id);
    Ok(())
}

/// The owner has cleared the cause at its peripheral: unmask its line (now, or at the next window after a storm).
pub fn ack(id: usize, owner: Owner) -> Result<(), Error> {
    if irq().table.unmask(id, owner)? {
        hw::clic::set_enabled(id, true);
    }
    Ok(())
}

/// The owner's lines that fired since its last call (bit n = CLIC id 16 + n), cleared.
pub fn take(owner: Owner) -> u32 {
    irq().table.take(owner)
}

/// Dispatch after a wake: start a new storm window if a millisecond passed, then mask and post every pending,
/// enabled external line. Returns the lines delivered to an owner. Core 0, MIE clear.
pub fn poll() -> u32 {
    let s = irq();
    let due = s.table.window(crate::timebase::now_us() / 1000);
    for n in (0..k::EXT_LINES).filter(|n| due & (1 << n) != 0) {
        hw::clic::set_enabled(k::EXT_BASE + n, true);
    }
    let mut got = 0u32;
    for id in k::EXT_BASE..k::EXT_BASE + k::EXT_LINES {
        if id == hw::core1::DOORBELL_LINE {
            continue;
        }
        let [ip, ie, ..] = hw::clic::line(id);
        if ip & 1 == 0 || ie & 1 == 0 {
            continue;
        }
        if dispatch(s, id) {
            got |= 1 << (id - k::EXT_BASE);
        }
    }
    s.delivered = s.delivered.wrapping_add(got.count_ones());
    got
}

/// One pending, enabled line: masked first, then posted (or counted as spurious). True if delivered.
fn dispatch(s: &mut Irq, id: usize) -> bool {
    hw::clic::set_enabled(id, false);
    match s.table.fired(id) {
        Fired::Deliver { clear_ip, .. } => {
            if clear_ip {
                hw::clic::clear_pending(id);
            }
            true
        }
        Fired::Spurious => false,
    }
}

/// A line taken as a trap (the process trap path, `sched::on_trap`): masked always; on core 0 an owned line is
/// posted to its owner as `poll` would, so the table and the CLIC agree.
pub fn stray(id: usize) {
    if crate::smp::hartid() != 0 || k::ext(id).is_none() || id == hw::core1::DOORBELL_LINE {
        hw::clic::set_enabled(id, false);
        return;
    }
    dispatch(irq(), id);
}

pub fn stats() -> Stats {
    let s = irq();
    Stats { delivered: s.delivered, spurious: s.table.spurious(), storms: s.table.storms() }
}

/// The route of line `id`, for the bench rows.
pub fn route(id: usize) -> Option<k::Route> {
    irq().table.route(id)
}
