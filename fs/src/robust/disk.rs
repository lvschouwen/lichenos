//! The fault device: a RAM disk behind a shared handle, so a test can cut the power under a mounted volume and look
//! at the bytes afterwards.

use crate::{BlockDevice, BlockError, Stamp, SECTOR};
use std::cell::RefCell;
use std::rc::Rc;
use std::vec::Vec;

/// Sector transfers (reads plus writes) one device may do before the test calls it a loop.
const RUNAWAY: u64 = 3_000_000;

#[derive(Default)]
struct State {
    data: Vec<u8>,
    writes: usize,
    reads: usize,
    ops: u64,
    runaway: bool,
    powered: bool,
    /// Sector writes that succeed before the power goes (`None`: never).
    cut_after: Option<usize>,
    /// The sector write with this index lands half new, half old, then the power goes.
    tear_at: Option<usize>,
    /// `cut_after` leaves any part of the write call it falls in, by this seed: a card programs a run in its own order (#830).
    mix: Option<u64>,
    /// The write call that holds this sector write lands, and answers `Io` all the same. The power stays on.
    no_answer_at: Option<usize>,
    /// The write call that holds this sector write fails and lands in part: which sectors, by a seed.
    part_at: Option<(usize, u64)>,
    /// The read call with this index fails once with `Io`.
    read_err_at: Option<usize>,
    /// The read call with this index returns with one bit flipped: (call, byte, mask).
    flip_at: Option<(usize, usize, u8)>,
    /// Bumped by `swap`: another card (or the same one again) came up.
    generation: u32,
    /// `None` in `stamp`: a device that cannot tell.
    mute: bool,
    read_only: bool,
}

#[derive(Clone)]
pub struct Disk(Rc<RefCell<State>>);

impl Disk {
    pub fn blank(sectors: usize) -> Self {
        Self::of(std::vec![0; sectors * SECTOR])
    }

    fn of(data: Vec<u8>) -> Self {
        Disk(Rc::new(RefCell::new(State { data, powered: true, ..State::default() })))
    }

    /// Same bytes, a new device with no faults and fresh counters: what a reset (or another test point) starts from.
    pub fn fork(&self) -> Self {
        Self::of(self.image())
    }

    pub fn image(&self) -> Vec<u8> {
        self.0.borrow().data.clone()
    }

    pub fn writes(&self) -> usize {
        self.0.borrow().writes
    }

    pub fn reads(&self) -> usize {
        self.0.borrow().reads
    }

    pub fn runaway(&self) -> bool {
        self.0.borrow().runaway
    }

    pub fn cut_after(&self, n: usize) {
        self.0.borrow_mut().cut_after = Some(n);
    }

    /// `cut_after` for a run: each of its sectors is new, old or half of both, whatever the ones before it are.
    pub fn cut_in_run(&self, n: usize, seed: u64) {
        let mut s = self.0.borrow_mut();
        (s.cut_after, s.mix) = (Some(n), Some(seed));
    }

    pub fn tear_at(&self, n: usize) {
        self.0.borrow_mut().tear_at = Some(n);
    }

    pub fn no_answer_at(&self, n: usize) {
        self.0.borrow_mut().no_answer_at = Some(n);
    }

    /// The write call that holds sector write `n` answers an error, once: all of it landed, none, or some sectors, by `seed`.
    pub fn fail_in_part_at(&self, n: usize, seed: u64) {
        self.0.borrow_mut().part_at = Some((n, seed));
    }

    pub fn fail_read(&self, call: usize) {
        self.0.borrow_mut().read_err_at = Some(call);
    }

    pub fn flip_on_read(&self, call: usize, byte: usize, mask: u8) {
        self.0.borrow_mut().flip_at = Some((call, byte, mask));
    }

    /// The card went and one came up: the same bytes, another generation.
    pub fn swap(&self) {
        self.0.borrow_mut().generation += 1;
    }

    pub fn mute(&self) {
        self.0.borrow_mut().mute = true;
    }

    pub fn protect(&self) {
        self.0.borrow_mut().read_only = true;
    }

    /// Test-side poke at the medium (metadata corruption).
    pub fn poke(&self, at: usize, f: impl FnOnce(&mut [u8])) {
        let mut s = self.0.borrow_mut();
        let end = (at + SECTOR).min(s.data.len());
        f(&mut s.data[at..end]);
    }

    /// The part of a run that is on the card when the power goes in the middle of it.
    fn land_mixed(s: &mut State, at: usize, buf: &[u8], seed: u64) {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for (dst, chunk) in s.data[at..].chunks_mut(SECTOR).zip(buf.chunks(SECTOR)) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = match x >> 33 & 7 {
                0..=3 => SECTOR,
                4 => SECTOR / 2,
                _ => 0,
            };
            dst[..len].copy_from_slice(&chunk[..len]);
        }
    }

    fn tick(s: &mut State) -> Result<(), BlockError> {
        s.ops += 1;
        if s.ops > RUNAWAY {
            s.runaway = true;
            return Err(BlockError::Io);
        }
        Ok(())
    }
}

impl BlockDevice for Disk {
    fn sector_count(&self) -> u64 {
        (self.0.borrow().data.len() / SECTOR) as u64
    }

    fn writable(&self) -> bool {
        !self.0.borrow().read_only
    }

    fn stamp(&self) -> Option<Stamp> {
        let s = self.0.borrow();
        (!s.mute).then_some(Stamp { generation: s.generation, writes: s.writes as u32 })
    }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let mut s = self.0.borrow_mut();
        Self::tick(&mut s)?;
        let call = s.reads;
        s.reads += 1;
        if s.read_err_at == Some(call) {
            return Err(BlockError::Io);
        }
        let at = usize::try_from(lba)
            .map_err(|_| BlockError::OutOfRange)?
            .checked_mul(SECTOR)
            .ok_or(BlockError::OutOfRange)?;
        buf.copy_from_slice(s.data.get(at..at + buf.len()).ok_or(BlockError::OutOfRange)?);
        if let Some((c, byte, mask)) = s.flip_at
            && c == call
            && !buf.is_empty()
        {
            let i = byte % buf.len();
            buf[i] ^= mask;
        }
        Ok(())
    }

    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let mut s = self.0.borrow_mut();
        Self::tick(&mut s)?;
        let at = usize::try_from(lba)
            .map_err(|_| BlockError::OutOfRange)?
            .checked_mul(SECTOR)
            .ok_or(BlockError::OutOfRange)?;
        if s.data.get(at..at + buf.len()).is_none() {
            return Err(BlockError::OutOfRange);
        }
        if s.read_only {
            return Err(BlockError::ReadOnly);
        }
        let run = s.writes..s.writes + buf.len() / SECTOR;
        if let (Some(seed), true, Some(cut)) = (s.mix, s.powered, s.cut_after)
            && run.contains(&cut)
        {
            Self::land_mixed(&mut s, at, buf, seed);
            s.powered = false;
            return Err(BlockError::Io);
        }
        if let Some((n, seed)) = s.part_at
            && run.contains(&n)
        {
            s.part_at = None;
            for (i, chunk) in buf.chunks(SECTOR).enumerate() {
                let lands = match seed % 3 {
                    0 => true,
                    1 => false,
                    _ => seed >> (i % 32 + 8) & 1 == 0,
                };
                if lands {
                    s.data[at + i * SECTOR..][..SECTOR].copy_from_slice(chunk);
                }
            }
            s.writes += buf.len() / SECTOR;
            return Err(BlockError::Io);
        }
        for (i, chunk) in buf.chunks(SECTOR).enumerate() {
            if !s.powered {
                return Err(BlockError::Io);
            }
            let w = s.writes;
            if s.cut_after.is_some_and(|n| w >= n) {
                s.powered = false;
                return Err(BlockError::Io);
            }
            let dst = at + i * SECTOR;
            if s.tear_at == Some(w) {
                let half = chunk.len() / 2;
                s.data[dst..dst + half].copy_from_slice(&chunk[..half]);
                s.powered = false;
                return Err(BlockError::Io);
            }
            s.data[dst..dst + chunk.len()].copy_from_slice(chunk);
            s.writes += 1;
        }
        if s.no_answer_at.is_some_and(|n| run.contains(&n)) {
            return Err(BlockError::Io);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_tear_read_error_and_flip_behave_as_documented() {
        let mut d = Disk::blank(8);
        d.cut_after(1);
        assert_eq!(d.write_sectors(0, &[1u8; 2 * SECTOR]), Err(BlockError::Io), "second sector is after the cut");
        assert_eq!(d.writes(), 1);
        assert_eq!(d.write_sectors(4, &[2u8; SECTOR]), Err(BlockError::Io), "stays off");
        let img = d.image();
        assert_eq!(img[..SECTOR], [1u8; SECTOR]);
        assert!(img[SECTOR..].iter().all(|b| *b == 0));

        // in a run: any part of the call the cut falls in, and nothing of the calls behind it
        let mut later_alone = 0;
        for seed in 0..64 {
            let mut m = Disk::blank(8);
            m.cut_in_run(2, seed);
            assert!(m.write_sectors(0, &[1u8; SECTOR]).is_ok(), "before the cut");
            assert_eq!(m.write_sectors(1, &[2u8; 3 * SECTOR]), Err(BlockError::Io));
            assert_eq!(m.write_sectors(4, &[3u8; SECTOR]), Err(BlockError::Io), "stays off");
            let img = m.image();
            assert!(img[..SECTOR] == [1u8; SECTOR] && img[4 * SECTOR..].iter().all(|b| *b == 0));
            later_alone += u32::from(img[SECTOR] == 0 && img[3 * SECTOR] == 2);
        }
        assert!(later_alone > 5, "{later_alone}: a later sector is there without an earlier one");

        let mut t = Disk::blank(8);
        t.write_sectors(0, &[9u8; SECTOR]).unwrap();
        t.tear_at(1);
        assert_eq!(t.write_sectors(0, &[5u8; SECTOR]), Err(BlockError::Io));
        let img = t.image();
        assert_eq!((img[0], img[SECTOR - 1]), (5, 9), "half new, half old");

        let mut r = Disk::blank(8).fork();
        r.fail_read(1);
        r.flip_on_read(2, 3, 0x10);
        let mut b = [0u8; SECTOR];
        assert!(r.read_sectors(0, &mut b).is_ok());
        assert_eq!(r.read_sectors(0, &mut b), Err(BlockError::Io));
        assert!(r.read_sectors(0, &mut b).is_ok());
        assert_eq!(b[3], 0x10);
        assert!(r.read_sectors(0, &mut b).is_ok() && b[3] == 0, "faults are single-shot");
    }
}
