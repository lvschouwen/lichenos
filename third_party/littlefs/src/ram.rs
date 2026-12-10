//! A RAM-backed [`Storage`] that behaves like NOR flash (programming can only
//! clear bits) and counts device operations.

use crate::{Error, Result, Storage};

/// RAM flash simulator over a caller-provided buffer.
///
/// Const parameters: block size, read size, program size, cache size,
/// lookahead size (bytes), block cycles (0 = no wear levelling) and
/// maximum name length in bytes.
pub struct RamStorage<
    'a,
    const BLOCK: u32,
    const READ: u32 = 16,
    const PROG: u32 = 16,
    const CACHE: usize = 64,
    const LOOKAHEAD: usize = 16,
    const CYCLES: u32 = 0,
    const NAMES: u32 = 255,
> {
    data: &'a mut [u8],
    /// Device operation counters.
    pub stats: Stats,
}

/// Device operation counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stats {
    /// Read calls.
    pub reads: u64,
    /// Bytes read.
    pub read_bytes: u64,
    /// Program calls.
    pub progs: u64,
    /// Bytes programmed.
    pub prog_bytes: u64,
    /// Erase calls.
    pub erases: u64,
    /// Sync calls.
    pub syncs: u64,
}

impl<'a, const B: u32, const R: u32, const P: u32, const C: usize, const L: usize, const Y: u32, const N: u32>
    RamStorage<'a, B, R, P, C, L, Y, N>
{
    /// Wrap `data` (its length must be a multiple of the block size); the
    /// buffer is erased.
    pub fn new(data: &'a mut [u8]) -> Self {
        data.fill(0xff);
        Self::from_image(data)
    }

    /// Wrap an existing image without erasing it.
    pub fn from_image(data: &'a mut [u8]) -> Self {
        RamStorage { data, stats: Stats::default() }
    }

    /// The raw image.
    pub fn image(&self) -> &[u8] {
        self.data
    }

    /// Mutable raw image (for fault injection).
    pub fn image_mut(&mut self) -> &mut [u8] {
        self.data
    }

    fn range(&self, block: u32, off: u32, len: usize, align: u32) -> Result<::core::ops::Range<usize>> {
        if off > B || len > (B - off) as usize || !off.is_multiple_of(align) || !len.is_multiple_of(align as usize) {
            return Err(Error::Io);
        }
        let start = (block as usize)
            .checked_mul(B as usize)
            .and_then(|base| base.checked_add(off as usize))
            .ok_or(Error::Io)?;
        let end = start.checked_add(len).filter(|&end| end <= self.data.len()).ok_or(Error::Io)?;
        Ok(start..end)
    }
}

impl<const B: u32, const R: u32, const P: u32, const C: usize, const L: usize, const Y: u32, const N: u32> Storage
    for RamStorage<'_, B, R, P, C, L, Y, N>
{
    const READ_SIZE: u32 = R;
    const PROG_SIZE: u32 = P;
    const BLOCK_SIZE: u32 = B;
    const BLOCK_CYCLES: u32 = Y;
    const NAME_MAX: u32 = N;
    type Cache = [u8; C];
    type Lookahead = [u8; L];

    fn block_count(&self) -> u32 {
        (self.data.len() / B as usize) as u32
    }

    fn read(&mut self, block: u32, off: u32, buf: &mut [u8]) -> Result<()> {
        let r = self.range(block, off, buf.len(), R)?;
        buf.copy_from_slice(&self.data[r]);
        self.stats.reads += 1;
        self.stats.read_bytes += buf.len() as u64;
        Ok(())
    }

    fn prog(&mut self, block: u32, off: u32, src: &[u8]) -> Result<()> {
        let r = self.range(block, off, src.len(), P)?;
        let dst = &mut self.data[r];
        if dst.iter().zip(src).any(|(d, s)| d & s != *s) {
            return Err(Error::Corrupt);
        }
        dst.iter_mut().zip(src).for_each(|(d, s)| *d &= s);
        self.stats.progs += 1;
        self.stats.prog_bytes += src.len() as u64;
        Ok(())
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        let r = self.range(block, 0, B as usize, B)?;
        self.data[r].fill(0xff);
        self.stats.erases += 1;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.stats.syncs += 1;
        Ok(())
    }
}
