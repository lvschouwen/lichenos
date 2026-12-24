//! The stack of a U process (#978): a block of its own at the very bottom of the data place, below the static data and
//! the heap. A stack that runs over leaves the place downwards, where nothing is granted to the process, so it faults
//! at once instead of writing over the process's own data. Its size is fixed when the image is linked.
//!
//! The kernel enters every image with `sp` at the top of the data place; `_start` moves it to `_stack_top`, which the
//! linker script puts at the end of the `.stack` section. An image from before this has its own `_start` and keeps its
//! stack at the top of the place. The section takes no room in the file.
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;

/// The smallest stack an image may ask for (the linker scripts check it too: none declared is an error at the link).
pub const STACK_MIN: usize = 1024;

/// `N` bytes for the `.stack` section; `stack!` declares the one static of this type.
#[repr(C, align(16))]
pub struct Stack<const N: usize>(UnsafeCell<MaybeUninit<[u8; N]>>);

// SAFETY: nothing refers to the bytes through this type; only the stack pointer goes there.
unsafe impl<const N: usize> Sync for Stack<N> {}

impl<const N: usize> Stack<N> {
    #[allow(clippy::new_without_default)] // `new` checks the size at compile time, only `stack!` calls it
    pub const fn new() -> Self {
        assert!(N >= STACK_MIN, "a stack of at least STACK_MIN bytes");
        assert!(N.is_multiple_of(16), "a stack is a multiple of 16 bytes");
        Stack(UnsafeCell::new(MaybeUninit::uninit()))
    }
}

/// The size of this image's stack in bytes: `lichen_abi::stack!(8 * 1024);`, once per image. Only for images linked with
/// a script that knows `.stack` (`apps/sys.ld.in`, the SDK's): the others keep their stack at the top of the place.
#[macro_export]
macro_rules! stack {
    ($bytes:expr) => {
        #[cfg(target_os = "none")]
        #[used]
        #[unsafe(link_section = ".stack")]
        static LICHEN_STACK: $crate::stack::Stack<{ $bytes }> = $crate::stack::Stack::new();
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stack_is_exactly_its_size_and_aligned_for_sp() {
        assert_eq!((size_of::<Stack<1024>>(), align_of::<Stack<1024>>()), (1024, 16));
        assert_eq!(size_of::<Stack<{ 22 * 1024 }>>(), 22 * 1024);
        let _ = Stack::<STACK_MIN>::new();
    }

    #[test]
    #[should_panic(expected = "STACK_MIN")]
    fn a_stack_below_the_minimum_is_refused() {
        let _ = Stack::<1008>::new();
    }

    #[test]
    #[should_panic(expected = "multiple of 16")]
    fn an_odd_size_is_refused() {
        let _ = Stack::<1032>::new();
    }
}
