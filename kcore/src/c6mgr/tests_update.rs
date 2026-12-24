//! A whole update on the A/B model (#989): the other P4 slot's flash with its tail (`p4up`'s writer over a NOR), the
//! radio chip (`sim`) and TRIAL, in the order the kernel takes (`kernel/src/p4up/cold.rs`), cut at every action. The
//! badge runs pair T from slot a; the update brings pair N into slot b, whose tail still holds the bundle of pair O.
extern crate std;
use super::sim::*;
use super::tests_source::{boot, runs, Lies};
use super::*;
use crate::p4up::tests::{expect, image, run, Nor};
use crate::p4up::{Error, IoError, SlotIo, Span, Step, Writer, SECTOR};
use sha2::{Digest, Sha256};
use std::vec::Vec;

const TAIL: u32 = 0x1_0000;
const ROOM: u32 = 0x1_0000;
/// Windows as the card brings them, and as a USB upload does.
const CARD: usize = 0x2000;
const USB: usize = 0x1400;

/// A slot's tail, as the writer sees it. `broken`: its flash takes no program.
struct Tail<'a> {
    nor: &'a mut Nor,
    broken: bool,
}

impl SlotIo for Tail<'_> {
    fn erase(&mut self, off: u32) -> Result<(), IoError> {
        self.nor.erase(TAIL + off)
    }
    fn program(&mut self, off: u32, data: &[u8]) -> Result<(), IoError> {
        if self.broken {
            Err(IoError)
        } else {
            self.nor.program(TAIL + off, data)
        }
    }
    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
        self.nor.read(TAIL + off, buf)
    }
}

/// The bundle of pair `fw`: a header that names it, its length and its body's digest under a digest of its own (the CRC
/// of the real one), then the stage and the kernel.
fn bundle(fw: u32) -> Vec<u8> {
    let mut b = image(4 * SECTOR as usize + 500);
    b[SECTOR as usize..].iter_mut().for_each(|x| *x ^= fw as u8);
    b[..SECTOR as usize].fill(0);
    b[..4].copy_from_slice(&fw.to_le_bytes());
    let len = b.len() as u32;
    b[4..8].copy_from_slice(&len.to_le_bytes());
    let body = Sha256::digest(&b[SECTOR as usize..]);
    b[8..40].copy_from_slice(&body);
    let head = Sha256::digest(&b[..4000]);
    b[4000..4032].copy_from_slice(&head);
    b
}

fn parts(b: &[u8]) -> (Span, Span) {
    let part = |at: u32, end: usize| Span { at, want: expect(&b[at as usize..end]) };
    (part(SECTOR, 2 * SECTOR as usize), part(2 * SECTOR, b.len()))
}

/// What a repair finds in a slot's tail: the header first, then the body (the pre-read).
fn lies(nor: &Nor) -> Lies {
    let t = &nor.mem[TAIL as usize..];
    if Sha256::digest(&t[..4000])[..] != t[4000..4032] {
        return Lies::Nothing;
    }
    let word = |at: usize| u32::from_le_bytes(t[at..at + 4].try_into().unwrap());
    let body = &t[SECTOR as usize..word(4) as usize];
    if Sha256::digest(body)[..] == t[8..40] {
        Lies::Bundle(word(0))
    } else {
        Lies::Damaged(word(0))
    }
}

struct Badge {
    /// Slot b of the P4 (slot a's flash is not in reach of any step here: the writer has no way to name it).
    b: Nor,
    s: Sim,
    m: Manager,
    trial: bool,
}

impl Badge {
    fn new() -> Badge {
        let mut b = Nor::new(0x33);
        b.mem[TAIL as usize..TAIL as usize + bundle(O).len()].copy_from_slice(&bundle(O));
        assert_eq!(lies(&b), Lies::Bundle(O));
        let mut s = Sim::new(Cell::Whole(T), Cell::Whole(O), Some(0), 0);
        s.new_boot();
        let mut m = Manager::new(s.record());
        let a = s.start(&mut m);
        drive(&mut m, &mut s, a, 200);
        Badge { b, s, m, trial: false }
    }

    /// The update, with `win` bytes a window, its power gone after `cut` actions (the next one done by half). None: it
    /// was cut. Whether the radio chip was installed from the slot's copy.
    fn update(&mut self, win: usize, cut: usize, broken: bool) -> Option<bool> {
        let (img, new) = (image(3 * SECTOR as usize + 100), bundle(N));
        (self.b.budget, self.b.torn) = (Some(cut), true);
        let mut w = Writer::new(expect(&img), 2 * TAIL).unwrap().erasing_tail(TAIL);
        if run(&mut w, &mut self.b, &img, win) != Step::Written {
            return None;
        }
        let (stage, kernel) = parts(&new);
        let mut w = Writer::bundle(new.len() as u32, stage, kernel, ROOM).unwrap();
        let copy = match run(&mut w, &mut Tail { nor: &mut self.b, broken }, &new, win) {
            Step::Written => true,
            Step::Failed(Error::Flash) if self.b.ops < cut => false,
            _ => return None,
        };
        // from here the source is not needed any more when the copy is whole
        assert_eq!(lies(&self.b), if copy { Lies::Bundle(N) } else { Lies::Nothing });
        let mut left = cut - self.b.ops;
        let slot = self.m.update_slot(MAJOR.into()).unwrap();
        let mut a = self.m.install(target_fw(slot, N)).unwrap();
        while !matches!(a, Action::Idle | Action::Hold) {
            if left == 0 {
                self.s.partial(a);
                return None;
            }
            left -= 1;
            let Some(ev) = self.s.exec(a) else { break };
            a = self.m.next(ev);
        }
        assert_eq!(self.m.diag().up, Up::Done);
        if left == 0 {
            return None;
        }
        self.trial = true;
        Some(copy)
    }

    /// The slot-b kernel's first byte is there: the stage could start it.
    fn bootable(&self) -> bool {
        self.b.mem[0] == 0xE9
    }
}

/// A cut anywhere: the old pair starts, the radio chip with it, and no old bundle lies beside the new kernel.
#[test]
fn a_cut_at_any_action_leaves_the_running_pair_and_at_most_a_whole_copy() {
    for win in [CARD, USB] {
        let (mut none, mut whole, mut done) = (0, 0, false);
        for cut in 0..400 {
            let mut b = Badge::new();
            if b.update(win, cut, false).is_some() {
                done = true;
                break;
            }
            assert!(!b.trial, "window {win} cut {cut}");
            match lies(&b.b) {
                Lies::Nothing => none += 1,
                Lies::Bundle(N) => {
                    assert!(b.bootable(), "the copy comes after the kernel");
                    whole += 1;
                }
                l => panic!("window {win} cut {cut}: {l:?}"),
            }
            assert_eq!(b.s.slots[0], Cell::Whole(T), "window {win} cut {cut}: the running pair's slot");
            // the next start: slot a, its pair at once, without a repair and without a card
            assert_eq!(boot(&mut b.s, target_fw(0, T), [Lies::Nothing; 3], None).0, []);
            assert_eq!(runs(&b.s), Some(T), "window {win} cut {cut}");
        }
        assert!(done && none > 10 && whole > 4, "window {win}: {none} without a copy, {whole} with one");
    }
}

/// The point of it all: after an update from the card or over USB the badge mends its radio chip by itself.
#[test]
fn after_an_update_a_damaged_radio_image_is_repaired_without_a_card() {
    for win in [CARD, USB] {
        let mut b = Badge::new();
        assert_eq!(b.update(win, 10_000, false), Some(true));
        let new = target_fw(1, N);
        (b.s.slot, b.s.pair, b.s.p4_trial) = (1, N, true);
        let card = [lies(&b.b), Lies::Nothing, Lies::Nothing];
        assert_eq!(boot(&mut b.s, new, card, None).0, [], "the trial start has its pair");
        assert_eq!(runs(&b.s), Some(N));
        b.s.slots[1] = Cell::Torn;
        assert_eq!(boot(&mut b.s, new, card, None).0, [RepairSource::Slot]);
        assert_eq!((runs(&b.s), b.s.slots), (Some(N), [Cell::Whole(T), Cell::Whole(N)]));
    }
}

/// Nobody loses an update for the sake of the copy: it ends with the new pair, from the source.
#[test]
fn a_tail_that_takes_no_copy_costs_only_the_copy() {
    let mut b = Badge::new();
    assert_eq!(b.update(CARD, 10_000, true), Some(false));
    assert!(b.trial && b.bootable());
    assert_eq!((lies(&b.b), b.s.slots), (Lies::Nothing, [Cell::Whole(T), Cell::Whole(N)]));
}

/// Another link major is refused by the question the updater asks before its first erase, with the words of its own; the
/// refusals that stood before stay first.
#[test]
fn an_update_of_another_link_major_is_refused_before_anything_is_written() {
    let b = Badge::new();
    assert_eq!(b.m.update_slot(MAJOR.into()), Ok(1));
    for major in [0, u16::from(MAJOR) + 1, 0x100 + u16::from(MAJOR)] {
        assert_eq!(b.m.update_slot(major), Err("link_major"), "{major}");
    }
    assert_eq!(Manager::new(None).update_slot(9), Err("no_target"));
}
