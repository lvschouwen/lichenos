extern crate std;
use super::*;
use std::vec::Vec;

const SLOT: u32 = 0x20_000;

/// A NOR slot (erase sets 0xFF, program clears bits) that loses power after `budget` erase or program operations:
/// every later one fails and changes nothing. Records the highest byte any write touched.
struct Nor {
    mem: Vec<u8>,
    ops: usize,
    budget: Option<usize>,
    high: u32,
}

impl Nor {
    fn new(old: u8) -> Nor {
        Nor { mem: std::vec![old; SLOT as usize], ops: 0, budget: None, high: 0 }
    }
    fn spend(&mut self) -> Result<(), IoError> {
        if self.budget.is_some_and(|b| self.ops >= b) {
            return Err(IoError);
        }
        self.ops += 1;
        Ok(())
    }
}

impl SlotIo for Nor {
    fn erase(&mut self, off: u32) -> Result<(), IoError> {
        assert_eq!(off % SECTOR, 0, "unaligned erase");
        self.spend()?;
        self.mem[off as usize..(off + SECTOR) as usize].fill(0xFF);
        self.high = self.high.max(off + SECTOR);
        Ok(())
    }
    fn program(&mut self, off: u32, data: &[u8]) -> Result<(), IoError> {
        assert_eq!(off / SECTOR, (off + data.len() as u32 - 1) / SECTOR, "a program across sectors");
        let at = off as usize;
        assert!(self.mem[at..at + data.len()].iter().all(|&b| b == 0xFF), "a program over unerased bytes");
        self.spend()?;
        for (m, d) in self.mem[at..at + data.len()].iter_mut().zip(data) {
            *m &= d;
        }
        self.high = self.high.max(off + data.len() as u32);
        Ok(())
    }
    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
        buf.copy_from_slice(&self.mem[off as usize..off as usize + buf.len()]);
        Ok(())
    }
}

/// A slot image: an ESP32-P4 header with the hash flag, then pseudo-random bytes.
fn image(len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| (i as u32).wrapping_mul(2_654_435_761).rotate_left(7) as u8).collect();
    v[0] = 0xE9;
    v[1] = 3;
    v[12..14].copy_from_slice(&18u16.to_le_bytes());
    v[23] = 1;
    v
}

fn expect(img: &[u8]) -> Expect {
    Expect { len: img.len() as u32, sha256: Sha256::digest(img).into() }
}

/// Run the writer to its end, the source handing windows of `win` bytes from wherever it is asked.
fn run(w: &mut Writer, nor: &mut Nor, src: &[u8], win: usize) -> Step {
    let mut held: Option<u32> = None;
    let mut head = [0u8; SECTOR as usize];
    for _ in 0..100_000 {
        let window = held.map(|at| {
            let a = at as usize;
            (at, &src[a.min(src.len())..(a + win).min(src.len())])
        });
        match w.step(nor, window, &mut head) {
            Step::Need(at) if held == Some(at) => return Step::Failed(Error::Short), // the source has no more
            Step::Need(at) => held = Some(at),
            Step::Busy => {}
            end => return end,
        }
    }
    panic!("the writer never ended");
}

#[test]
fn an_image_is_written_read_back_and_nothing_past_it_is_touched() {
    for (len, win) in [(3 * SECTOR as usize + 100, 0x1000), (5000, 700), (100, 64), (0x1_2345, 0x4_0000), (8192, 4096)]
    {
        let img = image(len);
        let mut nor = Nor::new(0x5A);
        let mut w = Writer::new(expect(&img), SLOT).unwrap();
        assert_eq!(run(&mut w, &mut nor, &img, win), Step::Written, "len {len} window {win}");
        assert_eq!(&nor.mem[..len], &img[..], "len {len}");
        assert!(nor.high <= (len as u32).next_multiple_of(SECTOR), "wrote past the image's last sector");
        assert!(nor.mem[nor.high as usize..].iter().all(|&b| b == 0x5A));
    }
}

/// #640: a cut at any flash operation leaves sector 0's first byte erased, so the stage refuses the slot; only the
/// last program (sector 0 itself) makes the image whole.
#[test]
fn a_cut_at_any_point_leaves_no_bootable_header() {
    let img = image(3 * SECTOR as usize + 300);
    let total = {
        let mut nor = Nor::new(0);
        let mut w = Writer::new(expect(&img), SLOT).unwrap();
        assert_eq!(run(&mut w, &mut nor, &img, 1000), Step::Written);
        nor.ops
    };
    for cut in 0..total {
        let mut nor = Nor::new(0);
        nor.budget = Some(cut);
        let mut w = Writer::new(expect(&img), SLOT).unwrap();
        assert_eq!(run(&mut w, &mut nor, &img, 1000), Step::Failed(Error::Flash), "cut {cut}");
        if cut == 0 {
            assert!(nor.mem.iter().all(|&b| b == 0), "nothing erased before the first op");
        } else {
            assert_eq!(nor.mem[0], 0xFF, "cut {cut}: the header is there before the last program");
        }
    }
}

#[test]
fn a_stream_that_differs_from_the_announced_digest_is_refused_after_the_read_back() {
    let img = image(9000);
    let mut bad = img.clone();
    bad[5000] ^= 1;
    let mut nor = Nor::new(0);
    let mut w = Writer::new(expect(&img), SLOT).unwrap();
    assert_eq!(run(&mut w, &mut nor, &bad, 4096), Step::Failed(Error::Digest));
    // no header: the stage refuses the slot (a rejected upload never becomes bootable)
    assert_eq!(nor.mem[0], 0xFF);
    // a difference in sector 0 itself (hashed from the held copy) is refused the same way
    let mut bad0 = img.clone();
    bad0[100] ^= 1;
    let mut nor0 = Nor::new(0);
    let mut w0 = Writer::new(expect(&img), SLOT).unwrap();
    assert_eq!(run(&mut w0, &mut nor0, &bad0, 4096), Step::Failed(Error::Digest));
    assert_eq!(nor0.mem[0], 0xFF);
    // the writer stays failed
    assert_eq!(w.step(&mut nor, None, &mut [0; SECTOR as usize]), Step::Failed(Error::Digest));
}

#[test]
fn a_source_that_ends_early_never_reaches_the_header_program() {
    let img = image(9000);
    let mut nor = Nor::new(0);
    let mut w = Writer::new(expect(&img), SLOT).unwrap();
    assert_eq!(run(&mut w, &mut nor, &img[..7000], 1024), Step::Failed(Error::Short));
    assert_eq!(nor.mem[0], 0xFF);
}

#[test]
fn a_window_that_does_not_hold_the_next_byte_is_not_used() {
    let img = image(6000);
    let mut nor = Nor::new(0);
    let mut w = Writer::new(expect(&img), SLOT).unwrap();
    let mut head = [0u8; SECTOR as usize];
    assert_eq!(w.step(&mut nor, Some((0, &img[..4096])), &mut head), Step::Busy); // precheck, erase 0
    assert_eq!(w.step(&mut nor, Some((0, &img[..4096])), &mut head), Step::Busy); // sector 0 into the copy
                                                                                  // a window from too far on, or one that ends where the next byte is
    assert_eq!(w.step(&mut nor, Some((5000, &img[5000..])), &mut head), Step::Need(4096));
    assert_eq!(w.step(&mut nor, Some((0, &img[..4096])), &mut head), Step::Need(4096));
    assert_eq!(w.taken(), 4096);
}

#[test]
fn nothing_is_erased_for_a_file_that_is_not_a_p4_image_or_does_not_fit() {
    let img = image(5000);
    for (i, v) in [(0usize, 0xFFu8), (1, 0), (1, 17), (12, 13), (23, 0)] {
        let mut bad = img.clone();
        bad[i] = v;
        let mut nor = Nor::new(0x11);
        let mut w = Writer::new(expect(&bad), SLOT).unwrap();
        assert!(!w.touched());
        assert_eq!(run(&mut w, &mut nor, &bad, 4096), Step::Failed(Error::NotImage), "byte {i} = {v:#x}");
        assert!(nor.mem.iter().all(|&b| b == 0x11) && nor.ops == 0 && !w.touched());
    }
    let e = |len| Expect { len, sha256: [0; 32] };
    assert!(matches!(Writer::new(e(SLOT + 1), SLOT), Err(Error::TooLong)));
    assert!(matches!(Writer::new(e(HEADER_LEN - 1), SLOT), Err(Error::Short)));
    assert!(Writer::new(e(SLOT), SLOT).is_ok());
}

#[test]
fn every_step_is_one_flash_operation_at_most() {
    let img = image(0x9000);
    let mut nor = Nor::new(0);
    let mut w = Writer::new(expect(&img), SLOT).unwrap();
    let mut held = None;
    let mut head = [0u8; SECTOR as usize];
    loop {
        let before = nor.ops;
        let window = held.map(|at: u32| (at, &img[at as usize..]));
        let s = w.step(&mut nor, window, &mut head);
        assert!(nor.ops - before <= 1);
        match s {
            Step::Need(at) => held = Some(at),
            Step::Busy => {}
            s => {
                assert_eq!(s, Step::Written);
                break;
            }
        }
    }
}

/// A header that does not read back as programmed (a stuck bit) is not `Written`.
#[test]
fn a_header_that_reads_back_wrong_is_refused() {
    struct Stuck(Nor);
    impl SlotIo for Stuck {
        fn erase(&mut self, off: u32) -> Result<(), IoError> {
            self.0.erase(off)
        }
        fn program(&mut self, off: u32, data: &[u8]) -> Result<(), IoError> {
            self.0.program(off, data)?;
            if off == 0 {
                self.0.mem[30] &= 0xF0;
            }
            Ok(())
        }
        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
            self.0.read(off, buf)
        }
    }
    let mut img = image(5000);
    img[30] = 0xFF;
    let mut w = Writer::new(expect(&img), SLOT).unwrap();
    let mut io = Stuck(Nor::new(0));
    let mut head = [0u8; SECTOR as usize];
    let end = loop {
        match w.step(&mut io, Some((0, &img[..])), &mut head) {
            Step::Busy => {}
            s => break s,
        }
    };
    assert_eq!(end, Step::Failed(Error::ReadBack));
}

#[test]
fn trial_follows_only_the_install_of_the_same_slot_and_firmware() {
    assert_eq!(pair_ok(Ok((0x1234, 1)), 0x1234, 1), Ok(()));
    assert_eq!(pair_ok(Ok((0x1234, 0)), 0x1234, 1), Err("c6_pair"));
    assert_eq!(pair_ok(Ok((0x9999, 1)), 0x1234, 1), Err("c6_pair"));
    assert_eq!(pair_ok(Err("upload_timeout"), 0x1234, 1), Err("upload_timeout"));
}

/// #864 review MEDIUM-1: an abort during the manifest read never blanks a slot (none was chosen).
#[test]
fn an_abort_blanks_a_slot_only_when_this_update_wrote_to_it() {
    assert_eq!(abort_plan(Stage::Manifest), Abort::Drop);
    assert_eq!(abort_plan(Stage::Writing { touched: false }), Abort::Drop);
    assert_eq!(abort_plan(Stage::Writing { touched: true }), Abort::Blank);
    assert_eq!(abort_plan(Stage::Written), Abort::Blank);
    assert_eq!(abort_plan(Stage::Idle), Abort::Refuse("idle"));
    assert_eq!(abort_plan(Stage::Pairing), Abort::Refuse("c6_installing"));
}

/// #861: an update that failed or was cut off erased the header first; the record's old GOOD is no way back then.
#[test]
fn a_slot_that_does_not_begin_with_an_image_is_shown_empty_whatever_the_record_says() {
    use lichen_abi::svc::updater::SlotState::{Bad, Empty, Good, Trial, Unknown};
    let mut head = [0u8; HEADER_LEN as usize];
    head.copy_from_slice(&image(5000)[..HEADER_LEN as usize]);
    for recorded in [Empty, Trial, Good, Bad, Unknown] {
        assert_eq!(slot_shown(recorded, Some(&head)), recorded);
        assert_eq!(slot_shown(recorded, Some(&[0xFF; HEADER_LEN as usize])), Empty, "an erased header");
        assert_eq!(slot_shown(recorded, None), Unknown, "the flash did not answer");
    }
    // the header an update leaves when it fails after its first erase
    let img = image(9000);
    let (mut w, mut io) = (Writer::new(expect(&img), SLOT).unwrap(), Nor::new(0));
    let mut copy = [0u8; SECTOR as usize];
    io.mem[..img.len()].copy_from_slice(&img);
    while !w.touched() {
        assert_eq!(w.step(&mut io, Some((0, &img[..])), &mut copy), Step::Busy);
    }
    head.copy_from_slice(&io.mem[..HEADER_LEN as usize]);
    assert_eq!(slot_shown(Good, Some(&head)), Empty);
}
