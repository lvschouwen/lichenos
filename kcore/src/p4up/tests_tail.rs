//! The radio chip's bundle in the slot's tail (#989): the writer over a tail, the old bundle's header that goes before the
//! old kernel's, and one progress. The whole update, with the radio chip and a cut at every action, is in
//! `c6mgr::tests_update`.
extern crate std;
use super::tests::{expect, image, run, Nor};
use super::*;
use std::vec::Vec;

const ROOM: u32 = 0x8000;

/// A bundle of a header sector, a stage and a kernel, and where the two lie.
fn bundle() -> (Vec<u8>, Span, Span) {
    let mut b = image(5 * SECTOR as usize + 200);
    b[0] = b'C'; // no P4 image: the writer must not ask for one
    let part = |at: u32, len: u32| Span { at, want: expect(&b[at as usize..(at + len) as usize]) };
    let (stage, kernel) = (part(SECTOR, 3000), part(2 * SECTOR, 3 * SECTOR + 200));
    (b, stage, kernel)
}

#[test]
fn a_bundle_is_written_header_last_and_read_back() {
    let (b, stage, kernel) = bundle();
    for win in [700, 0x1000, 0x1_0000] {
        let mut nor = Nor::new(0x5A);
        let mut w = Writer::bundle(b.len() as u32, stage, kernel, ROOM).unwrap();
        assert_eq!(run(&mut w, &mut nor, &b, win), Step::Written, "window {win}");
        assert_eq!((&nor.mem[..b.len()], w.taken(), w.total()), (&b[..], b.len() as u32, b.len() as u32));
        let total = nor.ops;
        for cut in 1..total {
            let mut nor = Nor::new(0);
            nor.budget = Some(cut);
            let mut w = Writer::bundle(b.len() as u32, stage, kernel, ROOM).unwrap();
            assert_eq!(run(&mut w, &mut nor, &b, win), Step::Failed(Error::Flash));
            assert!(
                nor.mem[..SECTOR as usize].iter().all(|&x| x == 0xFF),
                "cut {cut}: a header before the last program"
            );
        }
    }
}

#[test]
fn a_part_that_is_not_the_signed_one_leaves_no_header() {
    let (b, stage, kernel) = bundle();
    for at in [stage.at + 10, kernel.at, b.len() as u32 - 1] {
        let mut bad = b.clone();
        bad[at as usize] ^= 1;
        let mut nor = Nor::new(0);
        let mut w = Writer::bundle(b.len() as u32, stage, kernel, ROOM).unwrap();
        assert_eq!(run(&mut w, &mut nor, &bad, 4096), Step::Failed(Error::Digest), "byte {at}");
        assert_eq!(nor.mem[0], 0xFF);
    }
}

#[test]
fn a_bundle_without_room_or_with_parts_out_of_place_is_refused_before_an_erase() {
    let (b, stage, kernel) = bundle();
    let len = b.len() as u32;
    let new = |len, s, k, room| Writer::bundle(len, s, k, room).err();
    assert_eq!(new(len, stage, kernel, len), None);
    assert_eq!(new(len, stage, kernel, len - 1), Some(Error::TooLong));
    assert_eq!(new(len - 1, stage, kernel, ROOM), Some(Error::Short), "the kernel ends past the bundle");
    assert_eq!(new(len, Span { at: 0, ..stage }, kernel, ROOM), Some(Error::Short), "a part in the header's sector");
    assert_eq!(new(len, kernel, stage, ROOM), Some(Error::Short), "out of order");
    let far = Span { at: u32::MAX, ..kernel };
    assert_eq!(new(len, stage, far, ROOM), Some(Error::Short));
}

/// The old bundle's header is the first thing to go, but not for a file that is refused, nor under an image that reaches
/// the tail; and a sector that does not erase stops no update.
#[test]
fn the_old_bundle_goes_before_the_old_kernel_does() {
    const TAIL: u32 = 0x1_0000;
    let img = image(9000);
    let writer = |e| Writer::new(e, 0x2_0000).unwrap().erasing_tail(TAIL);
    let mut nor = Nor::new(0);
    nor.budget = Some(1);
    let mut w = writer(expect(&img));
    assert_eq!(run(&mut w, &mut nor, &img, 4096), Step::Failed(Error::Flash));
    assert_eq!((nor.mem[0], nor.mem[TAIL as usize], w.touched()), (0, 0xFF, false), "the tail first");

    let mut bad = img.clone();
    bad[0] = 0;
    let mut nor = Nor::new(0x11);
    assert_eq!(run(&mut writer(expect(&bad)), &mut nor, &bad, 4096), Step::Failed(Error::NotImage));
    assert_eq!(nor.ops, 0);

    let long = image(TAIL as usize + 1);
    let mut nor = Nor::new(0);
    nor.budget = Some(1);
    assert_eq!(run(&mut writer(expect(&long)), &mut nor, &long, 4096), Step::Failed(Error::Flash));
    assert_eq!((nor.mem[0], nor.mem[TAIL as usize]), (0xFF, 0), "it is written over as part of the image");

    struct Worn(Nor);
    impl SlotIo for Worn {
        fn erase(&mut self, off: u32) -> Result<(), IoError> {
            if off == TAIL {
                Err(IoError)
            } else {
                self.0.erase(off)
            }
        }
        fn program(&mut self, off: u32, data: &[u8]) -> Result<(), IoError> {
            self.0.program(off, data)
        }
        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
            self.0.read(off, buf)
        }
    }
    let mut worn = Worn(Nor::new(0));
    assert_eq!(run(&mut writer(expect(&img)), &mut worn, &img, 4096), Step::Written);
}

#[test]
fn one_progress_never_goes_back_and_ends_at_the_whole() {
    let (k, r) = (1_581_056, 563_000);
    let steps = (0..=k).step_by(50_000).map(Done::Kernel).chain([Done::Kernel(k)]);
    let steps = steps.chain((0..=r).step_by(50_000).map(Done::Copy)).chain([Done::Copy(r), Done::Copy(r + 9000)]);
    let steps = steps.chain((0..=r).step_by(50_000).map(Done::Radio)).chain([Done::Radio(r), Done::Radio(r + 1)]);
    let all: Vec<u16> = steps.map(|d| permille(k, r, d)).collect();
    assert!(all.is_sorted(), "{all:?}");
    assert_eq!((all[0], all.last()), (0, Some(&1000)));
    assert!(permille(k, r, Done::Kernel(k)) < 600, "the kernel is not all of it");
    // a copy that is given up: on to the radio chip
    assert!(permille(k, r, Done::Copy(100_000)) < permille(k, r, Done::Radio(0)));
    assert_eq!(permille(0, 0, Done::Kernel(0)), 0);
}
