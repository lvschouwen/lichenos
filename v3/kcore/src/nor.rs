//! A RAM model of a NOR flash window (#659 phase 2): the health bench image runs the bootstate writer against it, so
//! `confirm_good` does its real reads, erase, program and read-back without a single flash write. NOR semantics as
//! `bootstate_write::FlashWrite` states them: an erase sets a 4 KB sector to 0xFF, a program can only clear bits.
pub const SECTOR: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfWindow;

/// A flash window over caller-owned RAM (a zeroed `.bss` buffer costs no image bytes): `data.len()` bytes starting at
/// flash offset `base`. Its contents are whatever the buffer holds: `load` the whole window, or `erase_sector` it,
/// before use.
pub struct Nor<'a> {
    base: u32,
    data: &'a mut [u8],
}

impl<'a> Nor<'a> {
    /// None unless the buffer is whole sectors.
    pub fn new(base: u32, data: &'a mut [u8]) -> Option<Self> {
        data.len().is_multiple_of(SECTOR).then_some(Nor { base, data })
    }

    fn range(&self, offset: u32, len: usize) -> Result<core::ops::Range<usize>, OutOfWindow> {
        let start = offset.checked_sub(self.base).ok_or(OutOfWindow)? as usize;
        let end = start.checked_add(len).ok_or(OutOfWindow)?;
        if end > self.data.len() {
            return Err(OutOfWindow);
        }
        Ok(start..end)
    }

    /// The window's contents as a copy of the real flash (the model starts from what the badge holds).
    pub fn load(&mut self, offset: u32, bytes: &[u8]) -> Result<(), OutOfWindow> {
        let r = self.range(offset, bytes.len())?;
        self.data[r].copy_from_slice(bytes);
        Ok(())
    }

    pub fn read(&self, offset: u32, buf: &mut [u8]) -> Result<(), OutOfWindow> {
        let r = self.range(offset, buf.len())?;
        buf.copy_from_slice(&self.data[r]);
        Ok(())
    }

    /// Erase the sector that starts at `offset` (sector-aligned).
    pub fn erase_sector(&mut self, offset: u32) -> Result<(), OutOfWindow> {
        let r = self.range(offset, SECTOR)?;
        if !r.start.is_multiple_of(SECTOR) {
            return Err(OutOfWindow);
        }
        self.data[r].fill(0xFF);
        Ok(())
    }

    /// Program: each byte becomes old & new.
    pub fn program(&mut self, offset: u32, bytes: &[u8]) -> Result<(), OutOfWindow> {
        let r = self.range(offset, bytes.len())?;
        for (d, b) in self.data[r].iter_mut().zip(bytes) {
            *d &= *b;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nor_semantics_inside_the_window_only() {
        assert!(Nor::new(0, &mut [0u8; 100]).is_none(), "not whole sectors");
        let mut ram = [0u8; 8192];
        let mut f = Nor::new(0x9000, &mut ram).unwrap();
        let mut b = [0u8; 4];
        f.erase_sector(0x9000).unwrap();
        f.erase_sector(0xA000).unwrap();
        f.read(0x9000, &mut b).unwrap();
        assert_eq!(b, [0xFF; 4], "erased");
        f.program(0x9001, &[0x0F, 0xF0]).unwrap();
        f.program(0x9001, &[0xFC, 0xFF]).unwrap();
        f.read(0x9000, &mut b).unwrap();
        assert_eq!(b, [0xFF, 0x0C, 0xF0, 0xFF], "a program only clears bits");
        f.erase_sector(0x9000).unwrap();
        f.read(0x9000, &mut b).unwrap();
        assert_eq!(b, [0xFF; 4]);
        assert_eq!(f.erase_sector(0x9800), Err(OutOfWindow), "unaligned");
        assert_eq!(f.read(0x8FFF, &mut b), Err(OutOfWindow));
        assert_eq!(f.program(0xAFFE, &[0, 0, 0]), Err(OutOfWindow));
        assert_eq!(f.read(u32::MAX, &mut b), Err(OutOfWindow));
        f.load(0xA000, &[1, 2]).unwrap();
        f.read(0xA000, &mut b[..2]).unwrap();
        assert_eq!(b[..2], [1, 2]);
    }
}
