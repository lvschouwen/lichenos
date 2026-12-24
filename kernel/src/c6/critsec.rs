//! The critical section the wakers in the Bluetooth library ask for (#873, `dev-bt` only): machine interrupts off on this hart.
//! Enough here: only core 0's serve loop talks to the library, so there is no other hart to keep out.
use critical_section::RawRestoreState;

const MIE: usize = 1 << 3;

struct Hart0;
critical_section::set_impl!(Hart0);

// SAFETY: with interrupts off nothing else runs on this hart until `release` puts back what `acquire` found; pairs nest.
unsafe impl critical_section::Impl for Hart0 {
    unsafe fn acquire() -> RawRestoreState {
        let old: usize;
        // SAFETY: clears one bit of mstatus and reads the old value; no memory operand, but the compiler must not move
        // accesses across it, so no `nomem`.
        unsafe { core::arch::asm!("csrrci {0}, mstatus, 8", out(reg) old, options(nostack)) };
        old & MIE != 0
    }

    unsafe fn release(was_on: RawRestoreState) {
        if was_on {
            // SAFETY: interrupts were on when the section began; as above for `nomem`.
            unsafe { core::arch::asm!("csrsi mstatus, 8", options(nostack)) };
        }
    }
}
