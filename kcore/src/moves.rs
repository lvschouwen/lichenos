//! An app from the card at any free place (#756): the table that says which words of an image move with it, and the
//! choice of the place. Pure logic; `elf::load` checks a table, the kernel's `sdapps` chooses and applies it.
//!
//! - **Why adding is enough:** text place n and data place n lie the same distance apart for every n (`palloc`: both
//!   windows step by `LINK_STRIDE`), so whatever is relative to the program counter is right at every place. What is
//!   left are absolute addresses: 32-bit words, and the upper 20 bits in a `lui`. A move is a multiple of `LINK_STRIDE`,
//!   so the low 12 bits never change, and for both the same operation is right: add the distance to the word.
//! - **The table** (`SECTION`, not loaded, written by lichen-pack from the linker's relocations): `VERSION` and the
//!   number of words, u32 each, then for each word its distance from the one before (the first: from the image's start)
//!   as LEB128, at most three bytes. The header's own addresses are not in it: the linker script writes them without a
//!   relocation, so `apply` moves them itself.
//! - **It comes from a file nobody trusts.** `check` walks all of it before anything is changed: every word lies whole
//!   inside the file bytes of one segment, behind the header, and starts at least 4 bytes after the one before. What a
//!   table can do then is spoil its own app: the words are in the kernel's copy of that image, and nothing else.
use crate::elf::Segment;
use crate::life::{link_group, Phase, GROUP_FIRST};
use crate::palloc::LINK_STRIDE;
use crate::procman::{sd_place, PROC_SLOTS};

pub const SECTION: &[u8] = b".lichen.move";
pub const VERSION: u32 = 1;
/// The header words with an address in them, by offset: entry, heap start, image end.
const HEADER_WORDS: [usize; 3] = [8, 12, 16];

/// Hands the offset of each word to `f`, in rising order. False when the table is malformed or `f` says no.
fn walk(table: &[u8], f: &mut dyn FnMut(usize) -> bool) -> bool {
    let Some((head, mut rest)) = table.split_first_chunk::<8>() else { return false };
    let [v0, v1, v2, v3, n0, n1, n2, n3] = *head;
    let count = u32::from_le_bytes([n0, n1, n2, n3]) as usize;
    // a word takes at least one byte, so the count is bounded by the file
    if u32::from_le_bytes([v0, v1, v2, v3]) != VERSION || count > rest.len() {
        return false;
    }
    let mut at = 0usize;
    for _ in 0..count {
        let (mut step, mut shift) = (0usize, 0);
        loop {
            let Some((&b, tail)) = rest.split_first() else { return false };
            rest = tail;
            step |= usize::from(b & 0x7F) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
            if shift == 21 {
                return false;
            }
        }
        at = at.saturating_add(step);
        if step < 4 || !f(at) {
            return false;
        }
    }
    rest.is_empty()
}

/// Whether every word of `table` may be moved in the image that `segs` make at `text`, whose header is `header` bytes.
pub fn check(table: &[u8], segs: &[Segment], text: usize, header: usize) -> bool {
    walk(table, &mut |at| {
        // at is at most the image's length plus one step here: the first word outside it ends the walk
        let inside = |s: &Segment| {
            let from = (text + at).checked_sub(s.paddr as usize);
            from.is_some_and(|from| from + 4 <= s.filesz as usize)
        };
        at >= header && segs.iter().any(inside)
    })
}

/// Moves `img`, linked for place `from`, to place `to`. False when it could not (a table `check` refuses): the image is
/// then of no use and must not run.
#[must_use]
pub fn apply(table: &[u8], img: &mut [u8], from: usize, to: usize) -> bool {
    let distance = to.wrapping_sub(from).wrapping_mul(LINK_STRIDE) as u32;
    let mut add = |at: usize| {
        let Some(w) = img.get_mut(at..).and_then(|w| w.first_chunk_mut::<4>()) else { return false };
        *w = u32::from_le_bytes(*w).wrapping_add(distance).to_le_bytes();
        true
    };
    HEADER_WORDS.into_iter().all(&mut add) && walk(table, &mut add)
}

/// Where an app from the card goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// The group of places from here on is free.
    At(usize),
    /// Nothing is free yet, but a group it could have is only being cleaned after its last app.
    Later,
    /// Running apps hold every group it could have.
    Taken,
}

/// The group of `2^k` places for an app linked for place `own`: its own when that is free, else, when it can `move`, the
/// first free one. Only places an app from the card may have (`procman::sd_place`). `phase` tells of each place what it
/// is in; one that belongs to an app's group is in that app's phase (`life::Book::held`).
pub fn pick(own: usize, k: u32, can_move: bool, phase: impl Fn(usize) -> Phase) -> Pick {
    let others = if can_move { GROUP_FIRST..PROC_SLOTS } else { 0..0 };
    let mut later = false;
    for i in core::iter::once(own).chain(others) {
        if !sd_place(i) || link_group(i, k).is_err() {
            continue;
        }
        let (mut free, mut held) = (true, false);
        for j in i..i + (1 << k) {
            let p = phase(j);
            free &= p == Phase::Free;
            held |= !matches!(p, Phase::Free | Phase::Reaping);
        }
        if free {
            return Pick::At(i);
        }
        later |= !held;
    }
    if later {
        Pick::Later
    } else {
        Pick::Taken
    }
}

/// An app from the card is being cleaned up after its end: what it had in memory comes back soon. A start that `pick`
/// sent past its place, and that finds no room for its heap block meanwhile, is "not yet" and no refusal.
pub fn cleaning(phase: impl Fn(usize) -> Phase) -> bool {
    (0..PROC_SLOTS).any(|i| sd_place(i) && phase(i) == Phase::Reaping)
}

#[cfg(test)]
mod tests;
