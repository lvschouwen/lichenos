use core::cell::UnsafeCell;

/// Kernel-global state without locks.
///
/// Sound only because the PoC runs on one hart and the kernel is not re-entrant: kernel code runs at boot or inside
/// trap_handler with interrupts off (M-mode traps go to kernel_fault and halt). So at most one `&mut T` is live.
/// A second core or nested traps would break this and need a real lock. On the ESP32-P4 with core 1 running, a
/// `Global` is either per hart (mtrap's State, the PMP shadow) or used by core 0 only (the console ring: hart 1
/// always prints raw, see `smp`).
pub struct Global<T>(UnsafeCell<T>);
// SAFETY: see the type's invariant above.
unsafe impl<T> Sync for Global<T> {}
impl<T> Global<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }
    /// # Safety
    /// The caller must not hold another reference obtained from this Global (see the type invariant).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get(&self) -> &mut T {
        unsafe { &mut *self.0.get() }
    }
    /// The raw pointer, for a read that takes no reference (`pmp::any_shadow_grants`).
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    pub const fn as_ptr(&self) -> *mut T {
        self.0.get()
    }
}

/// Trap handlers running on each hart (#664): `TrapScope` counts one for as long as a trap handler runs, so code that
/// must never run inside one (the PSRAM allocator, whose `Global` a trap could re-enter) can check `in_trap`.
static TRAP_DEPTH: [core::sync::atomic::AtomicU32; 2] = [const { core::sync::atomic::AtomicU32::new(0) }; 2];

fn hart() -> usize {
    let v: usize;
    // SAFETY: mhartid is a read-only CSR with no side effects.
    unsafe { core::arch::asm!("csrr {0}, mhartid", out(reg) v, options(nomem, nostack)) };
    v & 1
}

/// Held by `m_trap` and `trap_handler` for their whole run. A handler that leaves by `task_leave` never drops it:
/// `trap_depth` before `task_run` and `restore_trap_depth` after it put the count back (core 1's process stage).
pub struct TrapScope(usize);
pub fn trap_scope() -> TrapScope {
    let h = hart();
    TRAP_DEPTH[h].fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    TrapScope(h)
}
impl Drop for TrapScope {
    fn drop(&mut self) {
        TRAP_DEPTH[self.0].fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    }
}
/// Is a trap handler running on this hart?
#[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
pub fn in_trap() -> bool {
    TRAP_DEPTH[hart()].load(core::sync::atomic::Ordering::Relaxed) != 0
}
/// This hart's trap depth, saved before a `task_run` (review-664 F5).
#[cfg_attr(not(all(feature = "esp32p4", feature = "check")), allow(dead_code))]
pub fn trap_depth() -> u32 {
    TRAP_DEPTH[hart()].load(core::sync::atomic::Ordering::Relaxed)
}
/// After `task_run` came back through `task_leave`: the trap handlers it left are over, the depth is what it was
/// before.
#[cfg_attr(not(all(feature = "esp32p4", feature = "check")), allow(dead_code))]
pub fn restore_trap_depth(depth: u32) {
    TRAP_DEPTH[hart()].store(depth, core::sync::atomic::Ordering::Relaxed);
}
