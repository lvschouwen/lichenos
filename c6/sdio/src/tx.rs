//! The transmit path (slave -> host; the chip's `rx` registers), packet mode: one frame is on the wire at a time. The
//! host reads `PKT_LEN` (a cumulative byte count, modulo 2^20) and fetches `PKT_LEN - got` bytes, so the register is
//! raised to include a frame only when that frame is the one the DMA is about to serve; two frames queued behind
//! each other would look like one longer packet. Frames are sent in the order they were queued (the link's
//! sequence numbers are assigned when a frame is built, and the host refuses a gap).
use crate::fifo::Fifo;
use crate::pool::{Pool, PoolError};

/// PKT_LEN is a 20-bit byte counter.
pub const PKT_MOD: u32 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TxStart {
    pub buf: u8,
    pub len: u16,
    /// The value to write to PKT_LEN before starting the DMA: bytes ever queued for the host, this frame included.
    pub pkt_len: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct TxPath<const N: usize> {
    pool: Pool<N>,
    queued: Fifo<(u8, u16), N>,
    inflight: Option<(u8, u16)>,
    pkt_total: u32,
}

impl<const N: usize> TxPath<N> {
    pub const fn new() -> Self {
        TxPath { pool: Pool::new(), queued: Fifo::new(), inflight: None, pkt_total: 0 }
    }

    pub fn pool(&self) -> &Pool<N> {
        &self.pool
    }

    /// A free buffer to build a frame in (Free -> App).
    pub fn alloc(&mut self) -> Option<u8> {
        self.pool.take()
    }

    /// A buffer that was allocated and not used.
    pub fn discard(&mut self, b: u8) -> Result<(), PoolError> {
        self.pool.release(b)
    }

    /// A built frame of `len` bytes (the caller built it with `Link`, so it must go out).
    pub fn queue(&mut self, b: u8, len: u16) -> Result<(), PoolError> {
        self.queued.push((b, len)).map_err(|_| PoolError::Index)
    }

    pub fn queued(&self) -> usize {
        self.queued.len()
    }

    pub fn busy(&self) -> bool {
        self.inflight.is_some()
    }

    /// The next frame to start, when the DMA is idle (Hw from here on).
    pub fn start(&mut self) -> Option<TxStart> {
        if self.inflight.is_some() {
            return None;
        }
        let (buf, len) = self.queued.peek()?;
        self.pool.give_hw(buf).ok()?;
        self.queued.pop();
        self.inflight = Some((buf, len));
        self.pkt_total = self.pkt_total.wrapping_add(u32::from(len)) % PKT_MOD;
        Some(TxStart { buf, len, pkt_len: self.pkt_total })
    }

    /// The host read the frame in flight (Hw -> Free); its buffer.
    pub fn finish(&mut self) -> Option<u8> {
        let (b, _) = self.inflight.take()?;
        self.pool.take_hw(b).ok()?;
        self.pool.release(b).ok()?;
        Some(b)
    }

    /// Queued frames that never started go back to the free list (a new handshake voids them). The one in flight
    /// stays: the DMA owns it.
    pub fn drop_queued(&mut self) -> usize {
        let mut n = 0usize;
        while let Some((b, _)) = self.queued.pop() {
            let _ = self.pool.release(b);
            n = n.wrapping_add(1);
        }
        n
    }

    /// Counter reset: the hardware was reset; nothing is in flight, PKT_LEN is back at 0.
    pub fn reset(&mut self) {
        self.pool.reset();
        self.queued.clear();
        self.inflight = None;
        self.pkt_total = 0;
    }
}

impl<const N: usize> Default for TxPath<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Owner;

    #[test]
    fn one_frame_at_a_time_and_pkt_len_is_cumulative() {
        let mut t = TxPath::<3>::new();
        let (a, b) = (t.alloc().unwrap(), t.alloc().unwrap());
        t.queue(a, 100).unwrap();
        t.queue(b, 60).unwrap();
        assert_eq!(t.start(), Some(TxStart { buf: a, len: 100, pkt_len: 100 }));
        assert_eq!(t.start(), None, "the second waits until the host read the first");
        assert_eq!(t.finish(), Some(a));
        assert_eq!(t.start(), Some(TxStart { buf: b, len: 60, pkt_len: 160 }));
        assert_eq!(t.finish(), Some(b));
        assert_eq!(t.pool().count(Owner::Free), 3);
    }

    #[test]
    fn pkt_len_wraps_at_2_pow_20() {
        let mut t = TxPath::<1>::new();
        let mut total = 0u32;
        for _ in 0..2000 {
            let b = t.alloc().unwrap();
            t.queue(b, 1536).unwrap();
            let s = t.start().unwrap();
            total = (total + 1536) % PKT_MOD;
            assert_eq!(s.pkt_len, total);
            t.finish().unwrap();
        }
        const { assert!(2000 * 1536 > PKT_MOD) };
    }

    #[test]
    fn drop_queued_keeps_the_frame_the_dma_owns() {
        let mut t = TxPath::<3>::new();
        let (a, b) = (t.alloc().unwrap(), t.alloc().unwrap());
        t.queue(a, 10).unwrap();
        t.queue(b, 10).unwrap();
        t.start().unwrap();
        assert_eq!(t.drop_queued(), 1);
        assert_eq!(t.pool().owner(a), Some(Owner::Hw));
        assert_eq!(t.pool().owner(b), Some(Owner::Free));
        assert_eq!(t.finish(), Some(a));
    }

    #[test]
    fn reset_clears_the_counter() {
        let mut t = TxPath::<2>::new();
        let a = t.alloc().unwrap();
        t.queue(a, 50).unwrap();
        t.start().unwrap();
        t.reset();
        let a = t.alloc().unwrap();
        t.queue(a, 7).unwrap();
        assert_eq!(t.start().map(|s| s.pkt_len), Some(7));
    }
}
