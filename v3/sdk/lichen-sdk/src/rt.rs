//! The app runtime: entry, exit and panic.
//!
//! The kernel enters at `_start` with a0..a3 = the app's arguments and sp = the top of its data region. `_start` (target
//! only) copies `.data` from the image, zeroes `.bss`, calls `app_main` (defined by `entry!`) and exits with its result.
//! `entry!(main)` takes `fn main(Args) -> T` where `T: Termination`: `()` exits 0, an `isize` is the exit code, and a
//! `Result<(), Error>` prints the error to the console and exits with its code.
use crate::os::Error;

/// The four argument words the kernel passes at entry. The ABI does not define their meaning yet (an ABI gap), so
/// they are raw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Args(pub [usize; 4]);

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
    main(args).report()
}

/// Ends the app with `code`; never returns.
pub fn exit(code: isize) -> ! {
    crate::abi::exit(code)
}

/// Declares the app's entry point: `lichen_sdk::entry!(main);` with `fn main(args: Args) -> impl Termination`.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        // Names `_start` so the linker takes the SDK's runtime object (and its panic handler) even when nothing else in
        // the app refers to it.
        #[cfg(all(target_arch = "riscv32", target_os = "none"))]
        extern "C" {
            fn _start();
        }
        #[cfg(all(target_arch = "riscv32", target_os = "none"))]
        #[used]
        static LICHEN_START: unsafe extern "C" fn() = _start;

        #[no_mangle]
        pub extern "C" fn app_main(a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
            $crate::rt::run($main, $crate::rt::Args([a0, a1, a2, a3]))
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
    fn code_main(a: Args) -> isize {
        a.0[0] as isize + 1
    }
    fn err_main(_: Args) -> Result<(), Error> {
        Err(Error::NOENT)
    }

    #[test]
    fn termination_maps_to_exit_codes() {
        assert_eq!(run(ok_main, Args::default()), 0);
        assert_eq!(run(code_main, Args([6, 0, 0, 0])), 7);
        assert_eq!(run(err_main, Args::default()), crate::abi::err::ENOENT);
        assert_eq!(Ok::<isize, Error>(3).report(), 3);
    }
}
