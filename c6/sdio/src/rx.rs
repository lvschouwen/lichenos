//! The receive path (host -> slave; the chip's `tx` registers). One descriptor is one whole frame buffer, so one frame is
//! one descriptor, one slave token and one contiguous slice (the P4's `essl::Link::new(FRAME_BUF)`: a packet costs
//! `len.div_ceil(FRAME_BUF)` = 1 token). The hardware fills the armed buffers in the order they were linked, so the
//! software's `armed` queue is the same order and a completion always belongs to its head.
use crate::fifo::Fifo;
use crate::pool::{Pool, PoolError};

/// TOKEN_RDATA's buffer counter is 12 bits (the host reads it modulo 4096).
pub const TOKEN_MOD: u16 = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ready {
    pub buf: u8,
    /// Bytes the DMA wrote (the host sends whole words, so possibly a few more than the frame).
    pub len: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RxError {
    /// A completion with no armed buffer: the hardware and the books disagree.
    Spurious,
    Pool(PoolError),
}

#[derive(Clone, Copy, Debug)]
pub struct RxPath<const N: usize> {
    pool: Pool<N>,
    armed: Fifo<u8, N>,
    ready: Fifo<Ready, N>,
    /// Buffers armed since the last counter reset, modulo [`TOKEN_MOD`]: what the slave's TOKEN counter shows.
    tokens: u16,
    /// A packet too long for one buffer is being skipped: its remaining buffers are dropped up to its end.
    skipping: bool,
    /// Packets dropped because they overran one buffer.
    pub oversize: u32,
}

impl<const N: usize> RxPath<N> {
    pub const fn new() -> Self {
        RxPath { pool: Pool::new(), armed: Fifo::new(), ready: Fifo::new(), tokens: 0, skipping: false, oversize: 0 }
    }

    pub fn pool(&self) -> &Pool<N> {
        &self.pool
    }

    pub fn tokens(&self) -> u16 {
        self.tokens
    }

    /// Take a free buffer and hand it to the DMA: the caller links its descriptor and bumps the hardware counter.
    pub fn arm(&mut self) -> Option<u8> {
        if self.armed.is_full() {
            return None;
        }
        let b = self.pool.take()?;
        if self.pool.give_hw(b).is_err() || self.armed.push(b).is_err() {
            // unreachable by construction (a fresh buffer, room checked); give it back rather than leak it
            let _ = self.pool.take_hw(b).and_then(|_| self.pool.release(b));
            return None;
        }
        self.tokens = self.tokens.wrapping_add(1) % TOKEN_MOD;
        Some(b)
    }

    /// The DMA finished the head buffer with `len` bytes; `eof` says the packet ended in it. A packet that did not
    /// end in one buffer is longer than any frame the link agreed to: it is dropped whole.
    pub fn complete(&mut self, len: u16, eof: bool) -> Result<Option<u8>, RxError> {
        let b = self.armed.pop().ok_or(RxError::Spurious)?;
        self.pool.take_hw(b).map_err(RxError::Pool)?;
        if self.skipping || !eof {
            if !self.skipping {
                self.oversize = self.oversize.saturating_add(1);
            }
            self.skipping = !eof;
            self.pool.release(b).map_err(RxError::Pool)?;
            return Ok(None);
        }
        // the ready queue holds at most as many entries as there are buffers, so a full one cannot happen
        if self.ready.push(Ready { buf: b, len }).is_err() {
            self.pool.release(b).map_err(RxError::Pool)?;
            return Err(RxError::Spurious);
        }
        Ok(Some(b))
    }

    pub fn peek_ready(&self) -> Option<Ready> {
        self.ready.peek()
    }

    pub fn pop_ready(&mut self) -> Option<Ready> {
        self.ready.pop()
    }

    /// Software is done with a frame buffer (it was `Ready`, popped): back to the free list, to be armed again.
    pub fn release(&mut self, b: u8) -> Result<(), PoolError> {
        self.pool.release(b)
    }

    /// The buffer the DMA fills next (the oldest armed one): a completion always belongs to it.
    pub fn head(&self) -> Option<u8> {
        self.armed.peek()
    }

    /// Armed buffers waiting for a packet.
    pub fn armed(&self) -> usize {
        self.armed.len()
    }

    /// Counter reset: the hardware was reset, so it owns nothing and the token counter is back at 0.
    pub fn reset(&mut self) {
        self.pool.reset();
        self.armed.clear();
        self.ready.clear();
        self.tokens = 0;
        self.skipping = false;
    }
}

impl<const N: usize> Default for RxPath<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Owner;

    #[test]
    fn arm_complete_release_cycle_keeps_the_books() {
        let mut r = RxPath::<3>::new();
        let (a, b) = (r.arm().unwrap(), r.arm().unwrap());
        assert_eq!((r.armed(), r.tokens()), (2, 2));
        assert_eq!(r.complete(40, true), Ok(Some(a)), "completions are in arming order");
        assert_eq!(r.pool().owner(a), Some(Owner::App));
        assert_eq!(r.pop_ready(), Some(Ready { buf: a, len: 40 }));
        r.release(a).unwrap();
        assert_eq!(r.release(a), Err(PoolError::State(Owner::Free)));
        assert_eq!(r.complete(8, true), Ok(Some(b)));
        assert_eq!(r.complete(8, true), Err(RxError::Spurious), "no armed buffer left");
    }

    #[test]
    fn token_counter_wraps_at_4096() {
        let mut r = RxPath::<2>::new();
        for _ in 0..5000u32 {
            let b = r.arm().unwrap();
            assert_eq!(r.complete(1, true), Ok(Some(b)));
            r.pop_ready();
            r.release(b).unwrap();
        }
        assert_eq!(r.tokens(), (5000 % 4096) as u16);
    }

    #[test]
    fn a_packet_longer_than_one_buffer_is_dropped_whole() {
        let mut r = RxPath::<4>::new();
        for _ in 0..3 {
            r.arm().unwrap();
        }
        assert_eq!(r.complete(1536, false), Ok(None), "no eof: it continues in the next buffer");
        assert_eq!(r.complete(1536, false), Ok(None), "still the same packet");
        assert_eq!(r.complete(10, true), Ok(None), "its last buffer");
        assert_eq!(r.oversize, 1, "one packet, counted once");
        assert_eq!(r.pool().count(Owner::Free), 4, "all three buffers are free again");
        let b = r.arm().unwrap();
        assert_eq!(r.complete(10, true), Ok(Some(b)), "the next packet is taken normally");
    }

    #[test]
    fn reset_returns_everything() {
        let mut r = RxPath::<2>::new();
        let a = r.arm().unwrap();
        r.arm().unwrap();
        r.complete(4, true).unwrap();
        r.reset();
        assert_eq!((r.armed(), r.tokens(), r.peek_ready()), (0, 0, None));
        assert_eq!(r.pool().owner(a), Some(Owner::Free));
    }
}
