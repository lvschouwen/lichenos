//! A window over one place of sysdata (`lichen_kcore::sysdata`) as the pure stores read and write it: offsets inside the
//! place, nothing outside it, the flash handle taken per operation so that others find it free between two.
use crate::global::Global;
use crate::platform::hw::flash::SpiFlash;
use boot_core::layout;
use lichen_kcore::settings::{Error, Flash, SECTOR};
use lichen_kcore::sysdata::Place;
use lichen_kcore::wifistore;

/// The working memory of the sealed stores (saved Wi-Fi networks, app secrets): one, because internal SRAM is scarce. In
/// internal SRAM so that the flash driver can read it while it writes. Core 0's serve pass only, where one store
/// operation ends before the next request is taken.
pub(crate) static SCRATCH: Global<wifistore::Scratch> = Global::new(wifistore::new_scratch());

pub(crate) struct PlaceFlash(pub Place);

impl PlaceFlash {
    fn at(&self, offset: u32, len: usize) -> Result<u32, Error> {
        let end = offset.checked_add(len as u32).ok_or(Error::Flash)?;
        if end > self.0.bytes() {
            return Err(Error::Flash);
        }
        Ok(layout::SYSDATA.offset + self.0.offset() + offset)
    }

    fn with<T>(f: impl FnOnce(&mut SpiFlash) -> Result<T, boot_core::flash::FlashError>) -> Result<T, Error> {
        let mut spi = SpiFlash::take().ok_or(Error::Flash)?;
        f(&mut spi).map_err(|_| Error::Flash)
    }
}

impl Flash for PlaceFlash {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Error> {
        use boot_core::flash::FlashRead;
        let at = self.at(offset, buf.len())?;
        Self::with(|f| f.read(at, buf))
    }
    fn erase(&mut self, offset: u32) -> Result<(), Error> {
        use boot_core::bootstate_write::FlashWrite;
        let at = self.at(offset, SECTOR as usize)?;
        Self::with(|f| f.erase_sector(at))
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), Error> {
        use boot_core::bootstate_write::FlashWrite;
        let at = self.at(offset, data.len())?;
        Self::with(|f| f.program(at, data))
    }
}
