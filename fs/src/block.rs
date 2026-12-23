//! The block device the filesystem sits on. The SDMMC driver implements it; host tests use a RAM disk.

/// Bytes per sector. FAT volumes with larger logical sectors are read in pieces by the engine.
pub const SECTOR: usize = 512;

/// Why a block transfer failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// The device failed or timed out.
    Io,
    /// The request reaches past the last sector.
    OutOfRange,
    /// The device refuses writes.
    ReadOnly,
}

impl core::fmt::Display for BlockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Io => "block I/O error",
            Self::OutOfRange => "block out of range",
            Self::ReadOnly => "block device is read-only",
        })
    }
}

impl core::error::Error for BlockError {}

/// Which medium a device is on and how often it was written, to tell whether anything happened to it in between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// Changes when a card comes up, the same one or another.
    pub generation: u32,
    /// Sector writes through any handle on the device, tried ones included (wrapping).
    pub writes: u32,
}

/// A device of 512-byte sectors. Buffers are a whole number of sectors; the driver decides how to DMA them (the
/// kernel's internal-RAM bounce buffer, never straight into PSRAM, #121).
pub trait BlockDevice {
    /// Number of addressable sectors.
    fn sector_count(&self) -> u64;
    /// Reads `buf.len() / SECTOR` sectors from `lba`.
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    /// Writes `buf.len() / SECTOR` sectors to `lba`.
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;
    /// Makes earlier writes durable.
    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
    /// False for a write-protected card: the volume then mounts read-only.
    fn writable(&self) -> bool {
        true
    }
    /// The medium as it is now; `None` when the device cannot tell, or the card is not up. Whoever must know that the
    /// medium is still the one it looked at treats `None` as "no" (#960).
    fn stamp(&self) -> Option<Stamp> {
        None
    }
}

/// A window of another device: a partition. All addresses are relative to `start`.
pub(crate) struct Window<D> {
    pub dev: D,
    pub start: u64,
    pub count: u64,
}

impl<D: BlockDevice> Window<D> {
    fn check(&self, lba: u64, len: usize) -> Result<(), BlockError> {
        let sectors = (len / SECTOR) as u64;
        let end = lba.checked_add(sectors).ok_or(BlockError::OutOfRange)?;
        if !len.is_multiple_of(SECTOR) || end > self.count {
            return Err(BlockError::OutOfRange);
        }
        Ok(())
    }
}

impl<D: BlockDevice> BlockDevice for Window<D> {
    fn sector_count(&self) -> u64 {
        self.count
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.check(lba, buf.len())?;
        self.dev.read_sectors(self.start + lba, buf)
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.check(lba, buf.len())?;
        self.dev.write_sectors(self.start + lba, buf)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        self.dev.flush()
    }
    fn writable(&self) -> bool {
        self.dev.writable()
    }
    fn stamp(&self) -> Option<Stamp> {
        self.dev.stamp()
    }
}
