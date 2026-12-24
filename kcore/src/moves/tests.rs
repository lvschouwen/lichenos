//! #756: hostile tables, the second link, and the choice of a place.
extern crate std;
use super::*;
use crate::elf::{load_installed, manifest_of, AppError, CardError, ElfError};
use crate::life::{link_slot, Book, Reap, PLACES};
use crate::sched::End;
use proptest::prelude::*;
use std::vec::Vec;

/// `fixture_moves.rs`, linked for place 8, with the table lichen-pack made; and the same app linked for place 11.
const APP: &[u8] = include_bytes!("../elf/moves-place8.elf");
const AT_11: &[u8] = include_bytes!("../elf/moves-place11.bin");

fn admit(f: &[u8]) -> Result<(Vec<u8>, Option<Vec<u8>>), CardError> {
    let mut out = std::vec![0u8; 0x1_0000];
    let (place, app) = load_installed(f, b"moves", &mut out)?;
    assert_eq!(place, 8);
    let (n, t) = (app.image_len, app.moves.map(<[u8]>::to_vec));
    out.truncate(n);
    Ok((out, t))
}

/// A table of steps, each already LEB128 when it is one byte.
fn table(count: u32, steps: &[u8]) -> Vec<u8> {
    [&VERSION.to_le_bytes()[..], &count.to_le_bytes()[..], steps].concat()
}

#[test]
fn the_moved_image_is_the_image_linked_at_that_place() {
    let (img, t) = admit(APP).unwrap();
    let t = t.expect("the packer made a table");
    let mut there = img.clone();
    assert!(apply(&t, &mut there, 8, 11));
    assert_eq!(there, AT_11);
    // and back, below where it came from
    assert!(apply(&t, &mut there, 11, 8));
    assert_eq!(there, img);
    // the loader takes it as an image of that place, and of no other
    assert!(crate::image::validate(AT_11, &link_slot(11).unwrap()).is_ok());
    assert!(crate::image::validate(AT_11, &link_slot(8).unwrap()).is_err());
}

#[test]
fn text_and_data_lie_the_same_distance_apart_at_every_place() {
    let d = |i| link_slot(i).map(|s| s.data - s.text).unwrap();
    assert!((0..PLACES).all(|i| d(i) == d(0)));
    assert!(LINK_STRIDE.is_multiple_of(4096), "the low 12 bits of an address never change");
}

const TEXT: usize = 0x4840_0000;
/// Two segments with a hole of 8 bytes between them, and one without bytes in the file.
fn segs() -> [Segment; 3] {
    let s = |at: usize, filesz: u32| Segment { paddr: (TEXT + at) as u32, filesz, memsz: 64, ..Segment::default() };
    [s(0, 40), s(48, 20), s(0x30_0000, 0)]
}

#[test]
fn a_table_names_whole_words_of_the_file_behind_the_header_only() {
    let ok = |t: &[u8]| check(t, &segs(), TEXT, 24);
    assert!(ok(&table(0, &[])));
    assert!(ok(&table(1, &[24])));
    assert!(ok(&table(2, &[36, 12])), "the last word of one segment, the first of the next");
    assert!(ok(&table(1, &[64])), "the image's last word");
    assert!(ok(&table(1, &[26])), "an instruction of 4 bytes may lie at any even address");
    for (why, t) in [
        ("in the header", table(1, &[20])),
        ("half in the header", table(1, &[23])),
        ("at the start", table(1, &[0])),
        ("half past a segment", table(1, &[38])),
        ("in the hole", table(1, &[42])),
        ("half in the hole", table(1, &[46])),
        ("half past the end", table(1, &[66])),
        ("past the end", table(1, &[68])),
        ("far past the end", table(1, &[0xFF, 0xFF, 0x7F])),
        ("the same word twice", table(2, &[24, 0])),
        ("words that overlap", table(2, &[24, 3])),
        ("a bad word after a good one", table(2, &[24, 20])),
        ("fewer than it says", table(2, &[24])),
        ("more than it says", table(1, &[24, 4])),
        ("a count no file can hold", table(u32::MAX, &[24])),
        ("a step that does not end", table(1, &[0x98])),
        ("a step of four bytes", table(1, &[0x98, 0x80, 0x80, 0x00])),
        ("cut in its header", table(0, &[])[..7].to_vec()),
        ("empty", Vec::new()),
        ("another version", [&2u32.to_le_bytes()[..], &0u32.to_le_bytes()[..]].concat()),
    ] {
        assert!(!ok(&t), "{why}");
    }
}

#[test]
fn a_file_with_a_bad_table_is_refused_whole() {
    let (_, t) = admit(APP).unwrap();
    let t = t.unwrap();
    let at = APP.windows(t.len()).position(|w| w == t).unwrap();
    let with = |i: usize, v: u8| {
        let mut f = APP.to_vec();
        f[at + i] = v;
        admit(&f).map(|_| ())
    };
    let bad = Err(CardError::App(AppError::Moves));
    assert_eq!(with(0, 9), bad, "a version from later");
    assert_eq!(with(4, t[4] - 1), bad, "a word too few");
    assert_eq!(with(8, 8), bad, "a header word");
    assert_eq!(with(t.len() - 1, 0x80), bad, "cut in the last step");
    // the table must stay out of the memory of the app, like the manifest
    let mut f = APP.to_vec();
    let shoff = u32::from_le_bytes(f[32..36].try_into().unwrap()) as usize;
    let sh = (0..8).map(|i| shoff + 40 * i).find(|&s| f[s + 16..s + 20] == (at as u32).to_le_bytes()).unwrap();
    f[sh + 8] |= 2;
    assert_eq!(admit(&f).map(|_| ()), Err(CardError::App(AppError::Elf(ElfError::Manifest))));
    // and it may not lie past the file
    let mut f = APP.to_vec();
    f[sh + 20..sh + 24].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(admit(&f).map(|_| ()), Err(CardError::App(AppError::Elf(ElfError::Section))));
    assert!(manifest_of(&f).is_err());
}

#[test]
fn an_app_from_before_the_table_has_none() {
    let mut out = std::vec![0u8; 0x1_0000];
    let (_, app) = load_installed(include_bytes!("../elf/hello-place8.elf"), b"hello", &mut out).unwrap();
    assert!(app.moves.is_none());
}

proptest! {
    /// Whatever the bytes: no panic, and an accepted table changes only words of the segments and the header's three.
    #[test]
    fn any_table_is_refused_or_stays_in_the_segments(
        count in 0u32..12,
        steps in proptest::collection::vec(any::<u8>(), 0..12),
        to in 8usize..16,
    ) {
        let t = table(count, &steps);
        let mut img = std::vec![0u8; 68];
        if check(&t, &segs(), TEXT, 24) {
            prop_assert!(apply(&t, &mut img, 8, to));
            let holes = (0..8).chain(20..24).chain(40..48);
            prop_assert!(holes.into_iter().all(|i| img[i] == 0));
        } else {
            let _ = apply(&t, &mut img, 8, to);
        }
    }
}

// ---- the place ----

/// A book with apps of `(first place, log2 of places)` running.
fn running(apps: &[(usize, u32)]) -> Book<PROC_SLOTS> {
    let mut b = Book::new();
    for &(i, k) in apps {
        b.begin_group(i, k).unwrap();
        b.started_at_boot(i).unwrap();
    }
    b
}

fn choose(b: &Book<PROC_SLOTS>, own: usize, k: u32, can_move: bool) -> Pick {
    pick(own, k, can_move, |i| b.held(i))
}

#[test]
fn an_app_goes_to_its_own_place_first_and_else_to_the_first_free_one() {
    assert_eq!(choose(&running(&[]), 11, 0, true), Pick::At(11));
    assert_eq!(choose(&running(&[(11, 0)]), 11, 0, true), Pick::At(8));
    assert_eq!(choose(&running(&[(8, 0)]), 8, 0, true), Pick::At(9));
    assert_eq!(choose(&running(&[(8, 0), (9, 0)]), 8, 0, true), Pick::At(10));
    // linked for a group in which it has no place at all: a group's inner places are taken too
    assert_eq!(choose(&running(&[(12, 2)]), 14, 0, true), Pick::At(8));
    // the places of the system are not looked at, free as they are
    let full: Vec<_> = (8..16).map(|i| (i, 0)).collect();
    assert_eq!(choose(&running(&full), 8, 0, true), Pick::Taken);
    assert_eq!(choose(&running(&[]), 3, 0, false), Pick::Taken, "nor when it is linked for one");
}

#[test]
fn an_app_without_a_table_has_one_place() {
    assert_eq!(choose(&running(&[(9, 0)]), 8, 0, false), Pick::At(8));
    assert_eq!(choose(&running(&[(8, 0)]), 8, 0, false), Pick::Taken);
    assert_eq!(choose(&running(&[(8, 2)]), 10, 0, false), Pick::Taken, "inside another app's group");
}

#[test]
fn a_group_needs_its_neighbours_and_its_alignment() {
    assert_eq!(choose(&running(&[(8, 0)]), 8, 2, true), Pick::At(12));
    assert_eq!(choose(&running(&[(9, 0)]), 8, 1, true), Pick::At(10));
    // seven places are free, and no four of them in a row that a group may have
    assert_eq!(choose(&running(&[(10, 0), (12, 0)]), 8, 2, true), Pick::Taken);
    // 9, 10 and 11 are free, a hole of three: a pair fits at 10
    assert_eq!(choose(&running(&[(8, 0), (12, 2)]), 8, 1, true), Pick::At(10));
    assert_eq!(choose(&running(&[(15, 0)]), 8, 3, true), Pick::Taken);
    assert_eq!(choose(&running(&[]), 8, 3, true), Pick::At(8));
}

#[test]
fn a_place_that_is_being_cleaned_is_waited_for_only_when_nothing_else_is_free() {
    let mut b = running(&[(8, 2), (12, 2)]);
    b.ended(8, End::Exit(0)).unwrap();
    assert_eq!(choose(&b, 8, 0, false), Pick::Later);
    assert_eq!(choose(&b, 10, 0, false), Pick::Later, "its group is cleaned as a whole");
    assert_eq!(choose(&b, 12, 0, true), Pick::Later);
    assert_eq!(choose(&b, 12, 0, false), Pick::Taken);
    b.reaped(8, Reap::Done { zeroed: true }).unwrap();
    assert_eq!(choose(&b, 12, 2, true), Pick::At(8));
    assert!(!cleaning(|i| b.held(i)));
    let mut b = running(&[(8, 0)]);
    b.ended(8, End::Exit(0)).unwrap();
    assert_eq!(choose(&b, 8, 0, true), Pick::At(9));
    // the app that moves on may miss the memory the last one still holds: until that place is free, "no room" is early
    assert!(cleaning(|i| b.held(i)));
    b.begin_start(9).unwrap();
    b.start_failed(9).unwrap();
    assert!(cleaning(|i| b.held(i)));
    b.reaped(8, Reap::Done { zeroed: true }).unwrap();
    assert!(!cleaning(|i| b.held(i)), "a refused start leaves nothing to clean: the next refusal is final");
    // an app that is still starting holds its place
    let mut b = running(&[]);
    b.begin_start(8).unwrap();
    assert_eq!(choose(&b, 8, 0, false), Pick::Taken);
}

proptest! {
    /// Whatever runs: the book takes every place that is picked.
    #[test]
    fn the_book_takes_what_is_picked(
        apps in proptest::collection::vec((8usize..16, 0u32..4), 0..6),
        own in 0usize..20, k in 0u32..4, can_move: bool,
    ) {
        let mut b: Book<PROC_SLOTS> = Book::new();
        for (i, k) in apps {
            if link_group(i, k).is_ok() && b.begin_group(i, k).is_ok() {
                b.started_at_boot(i).unwrap();
            }
        }
        if let Pick::At(i) = choose(&b, own, k, can_move) {
            prop_assert!(sd_place(i) && link_group(i, k).is_ok());
            prop_assert!(can_move || i == own);
            prop_assert!(b.begin_group(i, k).is_ok());
        }
    }
}
