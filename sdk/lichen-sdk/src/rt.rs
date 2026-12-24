//! The app runtime: entry, exit and panic.
//!
//! The kernel enters at `_start` with a0..a3 reserved (zero for every app: docs/abi.md, #627) and sp = the top of its data
//! region. `_start` (target only) moves sp to the app's own stack at the bottom of that region (`lichen_abi::stack`, #978),
//! copies `.data` from the image, zeroes `.bss`, calls `app_main` (defined by `entry!`) and exits with its result.
//! `entry!(main)` takes `fn main(Args) -> T` where `T: Termination`: `()` exits 0, an `isize` is the exit code, and a
//! `Result<(), Error>` prints the error to the console and exits with its code.
use crate::os::Error;

/// The entry arguments a0..a3. **Reserved, and zero**: the ABI gives them no meaning for an app (a kernel that starts
/// a process with a non-zero one refuses it, #841), so there is nothing to read. `main` takes `Args` so that a meaning
/// can be added later without changing every signature. A system service's a0 is its receive endpoint (ADR-001); a
/// service has its own entry and does not use `entry!`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Args {
    words: [usize; 4],
}

impl Args {
    /// The words as the kernel passed them; `entry!` builds the value, nothing else should.
    #[doc(hidden)]
    pub const fn from_entry(a0: usize, a1: usize, a2: usize, a3: usize) -> Self {
        Self { words: [a0, a1, a2, a3] }
    }

    /// Whether all four are zero, as the ABI says they are.
    pub const fn reserved_zero(&self) -> bool {
        self.words[0] | self.words[1] | self.words[2] | self.words[3] == 0
    }
}

/// What `main` may return.
pub trait Termination {
    /// The exit code (a result in [-4095, -1] reads as an error to a parent; an app's own codes should not use it).
    fn report(self) -> isize;
}

impl Termination for () {
    fn report(self) -> isize {
        0
    }
}
impl Termination for isize {
    fn report(self) -> isize {
        self
    }
}
impl Termination for i32 {
    fn report(self) -> isize {
        self as isize
    }
}
impl<T: Termination> Termination for Result<T, Error> {
    fn report(self) -> isize {
        match self {
            Ok(t) => t.report(),
            Err(e) => {
                crate::println!("error: {e}");
                e.code()
            }
        }
    }
}

/// Runs `main`; the body of the generated `app_main`.
pub fn run<T: Termination>(main: fn(Args) -> T, args: Args) -> isize {
    // A debug build says so when the kernel breaks the reserved-zero rule; release builds carry no check.
    debug_assert!(args.reserved_zero(), "entry arguments a0..a3 are reserved and must be zero");
    main(args).report()
}

/// Ends the app with `code`; never returns.
pub fn exit(code: isize) -> ! {
    crate::abi::exit(code)
}

/// The stack of an app that does not say how much it wants: twice what the deepest of the SDK's examples needs, and in the
/// smallest data place (64 KiB) it leaves 44 KiB for static data and heap.
pub const STACK_DEFAULT: usize = 16 * 1024;

/// Declares the app's entry point: `lichen_sdk::entry!(main);` with `fn main(args: Args) -> impl Termination`. The app gets a
/// stack of `STACK_DEFAULT` bytes, or of its own size with `entry!(main, stack = 24 * 1024);` (a multiple of 16). One
/// that is too small ends the app with a fault; `tools/image_stack.py app <elf>` computes what the app needs.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        $crate::entry!($main, stack = $crate::rt::STACK_DEFAULT);
    };
    ($main:path, stack = $stack:expr) => {
        $crate::abi::stack!($stack);

        // Names `_start` so the linker takes the SDK's runtime object (and its panic handler) even when nothing else in
        // the app refers to it.
        #[cfg(all(target_arch = "riscv32", target_os = "none"))]
        unsafe extern "C" {
            fn _start();
        }
        #[cfg(all(target_arch = "riscv32", target_os = "none"))]
        #[used]
        static LICHEN_START: unsafe extern "C" fn() = _start;

        #[unsafe(no_mangle)]
        pub extern "C" fn app_main(a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
            $crate::rt::run($main, $crate::rt::Args::from_entry(a0, a1, a2, a3))
        }
    };
}

#[cfg(all(target_arch = "riscv32", target_os = "none"))]
mod target {
    use core::fmt::Write;

    core::arch::global_asm!(
        ".section .text.start, \"ax\"",
        ".global _start",
        "_start:",
        "  la sp, _stack_top",
        "  la t0, _sidata",
        "  la t1, _sdata",
        "  la t2, _edata",
        "1: bgeu t1, t2, 2f",
        "  lw t3, 0(t0)",
        "  sw t3, 0(t1)",
        "  addi t0, t0, 4",
        "  addi t1, t1, 4",
        "  j 1b",
        "2: la t1, _sbss",
        "  la t2, _ebss",
        "3: bgeu t1, t2, 4f",
        "  sw zero, 0(t1)",
        "  addi t1, t1, 4",
        "  j 3b",
        "4: call app_main",
        "  li a7, 0",
        "  ecall",
        "  unimp",
    );

    /// Prints the panic to the console, then ends the app with -99 (the kernel ends only this process).
    #[panic_handler]
    fn panic(info: &core::panic::PanicInfo) -> ! {
        let mut c = crate::log::Console::new(crate::os::Sys);
        let _ = writeln!(c, "panic: {info}");
        drop(c);
        super::exit(-99)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_main(_: Args) {}
    fn code_main(_: Args) -> isize {
        7
    }
    fn err_main(_: Args) -> Result<(), Error> {
        Err(Error::NOENT)
    }

    #[test]
    fn termination_maps_to_exit_codes() {
        assert_eq!(run(ok_main, Args::default()), 0);
        assert_eq!(run(code_main, Args::default()), 7);
        assert_eq!(run(err_main, Args::default()), crate::abi::err::ENOENT);
        assert_eq!(Ok::<isize, Error>(3).report(), 3);
    }

    #[test]
    fn entry_arguments_are_reserved_and_zero() {
        assert!(Args::default().reserved_zero());
        assert!(Args::from_entry(0, 0, 0, 0).reserved_zero());
        for i in 0..4 {
            let mut w = [0usize; 4];
            w[i] = 1;
            assert!(!Args::from_entry(w[0], w[1], w[2], w[3]).reserved_zero(), "a{i}");
        }
    }

    #[test]
    #[should_panic(expected = "reserved and must be zero")]
    fn a_debug_build_rejects_a_non_zero_entry_argument() {
        run(ok_main, Args::from_entry(0, 0, 5, 0));
    }
}
