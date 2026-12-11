//! The install source's bytes as the ROM write asks for them (#734, #640): a full image's kernel part lies at
//! `data_at` in its bundle (an SD file, an upload), and the kernel holds one window of the bundle at a time in its
//! staging memory. `range` says where a block of the part is in the window, or which window to fetch. Transport
//! independent: SD and USB fill windows alike.
use core::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Feed {
    data_at: u32,
    len: u32,
    /// The window held: bundle bytes `at..at + len`, at the start of the staging memory.
    win: Option<(u32, u32)>,
}

impl Feed {
    pub const fn new(data_at: u32, len: u32) -> Feed {
        Feed { data_at, len, win: None }
    }

    /// The window the kernel holds now (None while it holds none).
    pub fn set_window(&mut self, win: Option<(u32, u32)>) {
        self.win = win;
    }

    /// The staging range of the part's `n` bytes from `pos`, or the bundle offset the window that holds them must
    /// start at. A block outside the part is the caller's bug: it gets an empty range that no read fits.
    pub fn range(&self, pos: u32, n: u32) -> Result<Range<usize>, u32> {
        let (Some(start), Some(end)) = (self.data_at.checked_add(pos), pos.checked_add(n)) else { return Ok(0..0) };
        if end > self.len {
            return Ok(0..0);
        }
        match self.win {
            Some((at, len)) if start >= at && start - at + n <= len => {
                let from = (start - at) as usize;
                Ok(from..from + n as usize)
            }
            _ => Err(start),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_come_from_the_window_that_holds_them_and_the_next_is_named() {
        // the kernel part from bundle byte 0x5000, 0x9000 long; windows of 0x4000
        let mut f = Feed::new(0x5000, 0x9000);
        assert_eq!(f.range(0, 0x400), Err(0x5000), "no window yet");
        f.set_window(Some((0, 0x4000)));
        assert_eq!(f.range(0, 0x400), Err(0x5000), "the header's window does not reach the part");
        f.set_window(Some((0x5000, 0x4000)));
        assert_eq!(f.range(0, 0x400), Ok(0..0x400));
        assert_eq!(f.range(0x3C00, 0x400), Ok(0x3C00..0x4000));
        assert_eq!(f.range(0x4000, 0x400), Err(0x9000), "past the window: the next starts at that block");
        // a window that ends inside a block (an upload's short last window, a short SD read)
        f.set_window(Some((0x9000, 0x4200)));
        assert_eq!(f.range(0x4000, 0x400), Ok(0..0x400));
        assert_eq!(f.range(0x8000, 0x400), Err(0xD000));
        f.set_window(Some((0xD000, 0x1000)));
        assert_eq!(f.range(0x8C00, 0x400), Ok(0xC00..0x1000), "the part's last block");
        assert_eq!(f.range(0x8C00, 0x800), Ok(0..0), "past the part");
        assert_eq!(Feed::new(u32::MAX, 8).range(4, 4), Ok(0..0));
    }
}
