//! Adapter from [`BlockDevice`] to the engine's device trait: the only place engine device types appear.

use crate::block::{BlockDevice, BlockError, SECTOR};
use hadris_io::{Error, ErrorKind, ErrorType};
use hadris_storage::sync::BlockDevice as EngineDevice;
use hadris_storage::{BlockIndex, BlockSize};

pub(crate) struct Adapter<D>(pub D);

impl<D> ErrorType for Adapter<D> {
    type Error = BlockError;
}

pub(crate) fn map(e: BlockError) -> Error<BlockError> {
    let kind = match e {
        BlockError::Io => ErrorKind::Io,
        BlockError::OutOfRange => ErrorKind::InvalidInput,
        BlockError::ReadOnly => ErrorKind::ReadOnly,
    };
    Error::device(e, "block device").with_kind(kind)
}

impl<D: BlockDevice> EngineDevice for Adapter<D> {
    fn block_size(&self) -> BlockSize {
        BlockSize::new(SECTOR as u32).unwrap_or_else(|| unreachable!())
    }
    fn block_count(&self) -> u64 {
        self.0.sector_count()
    }
    fn writable(&self) -> bool {
        self.0.writable()
    }
    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<BlockError>> {
        self.0.read_sectors(first.get(), buf).map_err(map)
    }
    fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<BlockError>> {
        self.0.write_sectors(first.get(), buf).map_err(map)
    }
    fn flush(&mut self) -> Result<(), Error<BlockError>> {
        self.0.flush().map_err(map)
    }
}
