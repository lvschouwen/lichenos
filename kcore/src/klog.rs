//! The kernel log's history (#863): the last bytes the console wrote, kept so the Logs app can show them. The UART ring
//! (`ring`) only holds what has not left the wire yet; this one keeps the newest `N` bytes whatever the UART did, and
//! numbers every byte since boot, so a reader that asks again from where it stopped gets the next bytes, or learns that
//! the ones it wanted were overwritten. Single context only (no atomics): the owner wraps it in a `Global`.
pub struct History<const N: usize> {
    buf: [u8; N],
    /// Bytes ever pushed (wrapping at 4 GiB, which a log of this badge never reaches in a boot).
    total: u32,
}

impl<const N: usize> History<N> {
    pub const fn new() -> Self {
        Self { buf: [0; N], total: 0 }
    }

    /// Bytes ever pushed.
    pub const fn total(&self) -> u32 {
        self.total
    }

    /// The index of the oldest byte still held.
    pub const fn start(&self) -> u32 {
        self.total.saturating_sub(N as u32)
    }

    pub fn push(&mut self, b: u8) {
        if N == 0 {
            return;
        }
        self.buf[self.total as usize % N] = b;
        self.total = self.total.wrapping_add(1);
    }

    /// Up to `out.len()` bytes from index `from` (cut up to the oldest byte held when it was overwritten): the index of
    /// the first byte given and how many. A `from` past the end gives none.
    pub fn read(&self, from: u32, out: &mut [u8]) -> (u32, usize) {
        let at = from.max(self.start());
        let n = (self.total.saturating_sub(at) as usize).min(out.len());
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = self.buf[(at as usize + i) % N];
        }
        (at, n)
    }
}

impl<const N: usize> Default for History<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill<const N: usize>(h: &mut History<N>, s: &str) {
        s.bytes().for_each(|b| h.push(b));
    }

    #[test]
    fn a_reader_gets_what_was_written_and_then_nothing_until_more_comes() {
        let mut h = History::<16>::new();
        fill(&mut h, "boot ok\n");
        let mut out = [0u8; 32];
        assert_eq!(h.read(0, &mut out), (0, 8));
        assert_eq!(&out[..8], b"boot ok\n");
        assert_eq!(h.read(8, &mut out), (8, 0), "caught up");
        fill(&mut h, "x");
        assert_eq!(h.read(8, &mut out), (8, 1));
        assert_eq!(h.read(99, &mut out), (99, 0), "past the end");
    }

    #[test]
    fn overwritten_bytes_are_skipped_and_the_reader_is_told_where_it_resumes() {
        let mut h = History::<8>::new();
        fill(&mut h, "0123456789AB");
        assert_eq!((h.total(), h.start()), (12, 4));
        let mut out = [0u8; 4];
        assert_eq!(h.read(0, &mut out), (4, 4), "bytes 0..4 are gone: it starts at 4");
        assert_eq!(&out, b"4567");
        assert_eq!(h.read(8, &mut out), (8, 4));
        assert_eq!(&out, b"89AB");
        let mut small = [0u8; 2];
        assert_eq!(h.read(10, &mut small), (10, 2), "a short buffer takes a part");
    }

    #[test]
    fn an_empty_history_reads_nothing_and_a_zero_size_one_never_panics() {
        let h = History::<4>::new();
        assert_eq!(h.read(0, &mut [0u8; 4]), (0, 0));
        let mut z = History::<0>::new();
        z.push(1);
        assert_eq!(z.read(0, &mut [0u8; 4]), (0, 0));
    }
}
