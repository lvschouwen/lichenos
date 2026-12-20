//! Cold kernel code in PSRAM (#793): the call side that every image carries (`NotReady`, the `kcold_fn!` macro) and, in slot-boot
//! images (`feature = "kcold"`), the boot install (`install`: format and install core in `lichen_kcore::kcold`, region
//! `palloc::KCOLD`, lock `pma::kcold_lock`). Without the feature a cold function is an ordinary resident one.

/// A cold call found no installed code: a load-ram boot, a refused install, or a call before the install ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // constructed only where a cold function is defined
pub struct NotReady;

/// Define a cold function and its resident trampoline. `kcold_fn!(ID, symbol, trampoline(args) -> ret { body })`:
/// - with the `kcold` feature the body is the function `symbol` (`extern "C"`, `.kcold.entry`, never inlined) and the
///   trampoline calls it through the table (`Err(NotReady)` before the install);
/// - without it the body is resident and the trampoline calls it directly, so images that boot from RAM are unchanged.
///
/// `symbol` must be `__kcold_entry_<ID>`: `tools/kcold_pack.py` finds the entry offsets by that name. No resident code
/// names the symbol (`check_image` refuses a direct call into KCOLD); only the table's data does.
#[macro_export]
macro_rules! kcold_fn {
    ($id:literal, $sym:ident, $tramp:ident($($a:ident: $t:ty),*) -> $r:ty $body:block) => {
        #[cfg(feature = "kcold")]
        #[unsafe(no_mangle)]
        #[unsafe(link_section = ".kcold.entry")]
        #[inline(never)]
        extern "C" fn $sym($($a: $t),*) -> $r $body
        // A binary crate exports nothing, so LTO would drop an entry nothing names; this `#[used]` pointer keeps it (and its
        // symbol, which `kcold_pack` reads) without any resident code calling the address.
        #[cfg(feature = "kcold")]
        const _: () = {
            #[used]
            static KEEP: extern "C" fn($($t),*) -> $r = $sym;
        };
        // #852: out of line under a fixed name, so tools/stack_depth.py charges entry $id's stack only on the paths
        // that call this trampoline (not the deepest entry on every path).
        #[cfg(feature = "kcold")]
        #[inline(never)]
        #[unsafe(export_name = concat!("__kcold_tramp_", stringify!($id)))]
        pub fn $tramp($($a: $t),*) -> Result<$r, $crate::kcold::NotReady> {
            let at = $crate::kcold::entry($id)?;
            // SAFETY: `entry` only returns an address from an installed, hash-verified and locked blob, whose entry
            // `$id` is this function (`kcold_pack` takes the offset of `$sym`); it is `extern "C"` with this signature.
            let f: extern "C" fn($($t),*) -> $r = unsafe { core::mem::transmute(at) };
            Ok(f($($a),*))
        }
        #[cfg(not(feature = "kcold"))]
        #[allow(dead_code)]
        pub fn $tramp($($a: $t),*) -> Result<$r, $crate::kcold::NotReady> {
            #[allow(clippy::redundant_closure_call)]
            Ok((|| -> $r { $body })())
        }
    };
}

#[cfg(feature = "kcold")]
mod install;
#[cfg(feature = "kcold")]
pub use install::{boot, core1_lock, entry};
