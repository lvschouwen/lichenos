//! CTZ skip lists: block `n` stores pointers to blocks `n - 2^k` for every
//! `k <= ctz(n)`, giving O(log n) seeks and O(1) appends.

use crate::bd::{self, Cache};
use crate::tag::NULL;
use crate::{Result, Storage};

/// Each set bit contributes one four-byte CTZ pointer.
#[inline(never)]
fn pointer_bytes(mut bits: u32) -> u32 {
    let mut bytes = 0;
    while bits != 0 {
        bits &= bits - 1;
        bytes += 4;
    }
    bytes
}

/// Bytes reserved for pointers in the block after `index`. Its link
/// count is one plus the number of trailing one bits in the previous index.
/// Incrementing the index toggles exactly those low bits.
pub(crate) fn next_header_size(index: u32) -> u32 {
    pointer_bytes(index ^ (index + 1))
}

/// Map a file offset to (block index, offset in that block).
#[inline]
pub(crate) fn index<S: Storage>(off: &mut u32) -> u32 {
    let size = *off;
    let block = S::BLOCK_SIZE;
    if size < block { return 0; }
    let b = block - 8;
    let (estimate, remainder) = if cfg!(any(armv6m, test)) {
        let Some(ceiling) = b.checked_next_power_of_two() else {
            // The divisor exceeds half the word and size is at least one block.
            *off = size - b - 4;
            return 1;
        };
        let (mut count, mut remainder) = bd::divide_in_groups(size, b, ceiling);
        // For a power-of-two block, the final excess is less than eight bytes.
        // Rounding up would be reversed by the CTZ pointer correction.
        if !block.is_power_of_two() && remainder >= b {
            remainder -= b;
            count += 1;
        }
        (count, remainder)
    } else {
        (size / b, size % b)
    };
    // The correction is smaller than one payload: B >= 128 limits the
    // estimate to u32::MAX / 120 and its predecessor to at most 25 set bits.
    let previous = estimate - 1;
    let previous_pointers = pointer_bytes(previous);
    if remainder < previous_pointers + 8 {
        *off = remainder + b - previous_pointers;
        previous
    } else {
        *off = remainder - pointer_bytes(estimate);
        estimate
    }
}

/// Find the block holding file offset `*pos`, reading pointers through `rc`;
/// `*pos` becomes the offset inside that block.
pub(crate) fn find<S: Storage>(
    dev: &mut bd::Media<'_, S>,
    rc: &mut Cache<S::Cache>,
    mut head: u32,
    size: u32,
    pos: &mut u32,
) -> Result<u32> {
    if size == 0 {
        *pos = 0;
        return Ok(NULL);
    }
    let mut current = index::<S>(&mut (size - 1));
    let target = index::<S>(pos);
    while current > target {
        // The low set bit is the longest available link. Shorten it only
        // when it would overshoot; a link of length 2^k occupies word k.
        let distance = current - target;
        let available = current & current.wrapping_neg();
        let (step, word_offset) = if cfg!(armv6m) {
            // ARMv6-M has no count-leading-zeros instruction.
            let mut step = available;
            while step > distance { step >>= 1; }
            (step, pointer_bytes(step - 1))
        } else {
            let level = 31 - available.min(distance).leading_zeros();
            (1 << level, 4 * level)
        };
        let mut b = [0; 4];
        bd::read(dev, None, rc, 4, head, word_offset, &mut b)?;
        head = u32::from_le_bytes(b);
        current -= step;
    }
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Materialize only the pointer word being read. Physical block numbers
    /// equal logical block indices, so the correct destination is observable.
    struct Links(u32);
    impl Storage for Links {
        const READ_SIZE: u32 = 4;
        const PROG_SIZE: u32 = 4;
        const BLOCK_SIZE: u32 = 128;
        type Cache = [u8; 4];
        type Lookahead = [u8; 8];

        fn block_count(&self) -> u32 { (1 << 23) + 1 }
        fn read(&mut self, block: u32, off: u32, dst: &mut [u8]) -> Result<()> {
            assert!(block != 0 && off.is_multiple_of(4) && off / 4 <= block.trailing_zeros());
            self.0 += 1;
            dst.copy_from_slice(&(block - (1 << (off / 4))).to_le_bytes());
            Ok(())
        }
        fn prog(&mut self, _: u32, _: u32, _: &[u8]) -> Result<()> { unreachable!() }
        fn erase(&mut self, _: u32) -> Result<()> { unreachable!() }
    }

    #[test]
    fn ctz_positions_match_native_division_at_block_boundaries() {
        use crate::ram::RamStorage;

        fn check<const B: u32>() {
            let divisor = B - 8;
            let verify = |n: u32| {
                let estimate = n / divisor;
                let expected = if estimate == 0 { 0 } else {
                    (n - 4 * ((estimate - 1).count_ones() + 2)) / divisor
                };
                let mut offset = n;
                assert_eq!(index::<RamStorage<'_, B>>(&mut offset), expected, "B={B}, pos={n}");
                assert_eq!(offset, n - divisor * expected - 4 * expected.count_ones());
            };
            for quotient in [0, 1, 2, 63, 127, 65535, u32::MAX / divisor] {
                let start = i64::from(quotient) * i64::from(divisor);
                for delta in -9i64..=9 {
                    if let Ok(n) = u32::try_from(start + delta) { verify(n); }
                }
            }
            verify(u32::MAX);
            let mut n = 37u32;
            for _ in 0..1024 {
                n = n.wrapping_mul(1664525).wrapping_add(1013904223);
                verify(n);
            }
        }
        check::<128>();
        check::<129>();
        check::<136>();
        check::<192>();
        check::<384>();
        check::<512>();
        check::<768>();
        check::<769>();
        check::<4096>();
        check::<{ 1 << 31 }>();
        check::<{ (1 << 31) + 4 }>();
        check::<{ (1 << 31) + 16 }>();
        check::<{ u32::MAX }>();
    }

    #[test]
    fn seeks_across_skip_levels_and_payload_boundaries() {
        fn header(index: u32) -> u32 {
            if index == 0 { 0 } else { 4 * (1 + index.trailing_zeros()) }
        }
        fn start(index: u32) -> u32 {
            // Each level k has one pointer in each earlier positive block
            // divisible by 2^k. Sum their on-disk bytes independently.
            let mut bytes = index * Links::BLOCK_SIZE;
            let mut previous = index.saturating_sub(1);
            while previous != 0 {
                bytes -= 4 * previous;
                previous >>= 1;
            }
            bytes
        }
        let mut dev = Links(0);
        let count = dev.block_count();
        let head = count - 1;
        let size = start(head) + Links::BLOCK_SIZE - header(head);
        for power in 0..=23 {
            let pivot = 1 << power;
            for index in [pivot - 1, pivot, (pivot + 1).min(head)] {
                assert_eq!(next_header_size(index), header(index + 1));
                for physical in [header(index), Links::BLOCK_SIZE - 1] {
                    let mut pos = start(index) + physical - header(index);
                    dev.0 = 0;
                    assert_eq!(find(&mut bd::Media::new(&mut dev), &mut Cache::new(), head, size, &mut pos), Ok(index));
                    assert_eq!(pos, physical);
                    assert!(dev.0 <= 46, "excessive pointer reads: {}", dev.0);
                }
            }
        }
    }
}
