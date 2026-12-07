//! Notification bits. SVC_CONNECT binds one of the 24 bits of a notification to a connection, and no two connections
//! of one app may share a bit (EBUSY), so the SDK hands the bits out: a `Hub` owns the app's notification and gives
//! each service connection and each timer its own bit.
use crate::abi::calls::{NOTIFY_BIT_COUNT, TIMEOUT_FOREVER};
use crate::abi::err;
use crate::handle::{Notify, Timer};
use crate::os::{Error, Os, Result, Sys};

/// Which of a notification's bits are taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BitSet(u32);

impl BitSet {
    pub const fn new() -> Self {
        BitSet(0)
    }
    /// The lowest free bit, now taken; None when all 24 are.
    pub fn alloc(&mut self) -> Option<u32> {
        let bit = (!self.0).trailing_zeros();
        if bit >= NOTIFY_BIT_COUNT {
            return None;
        }
        self.0 |= 1 << bit;
        Some(bit)
    }
    pub fn free(&mut self, bit: u32) {
        self.0 &= !(1 << bit);
    }
    pub fn is_taken(&self, bit: u32) -> bool {
        self.0 >> bit & 1 != 0
    }
}

/// An app's event hub: one notification, many sources.
#[derive(Debug)]
pub struct Hub<O: Os = Sys> {
    notify: Notify<O>,
    bits: BitSet,
}

impl<O: Os> Hub<O> {
    pub fn new(os: O) -> Result<Self> {
        Ok(Hub { notify: Notify::new(os)?, bits: BitSet::new() })
    }
    pub fn notify(&self) -> &Notify<O> {
        &self.notify
    }
    /// A bit for a new source (a service connection: pass it to `Client::connect`).
    pub fn alloc_bit(&mut self) -> Result<u32> {
        self.bits.alloc().ok_or(Error(err::EMFILE))
    }
    pub fn free_bit(&mut self, bit: u32) {
        self.bits.free(bit);
    }
    /// A timer that signals its own bit; returns it with the bit. Give both back with `drop_timer`, or the bit stays
    /// taken (24 per hub).
    pub fn timer(&mut self) -> Result<(Timer<O>, u32)> {
        let bit = self.alloc_bit()?;
        match Timer::new(&self.notify, 1 << bit) {
            Ok(t) => Ok((t, bit)),
            Err(e) => {
                self.free_bit(bit);
                Err(e)
            }
        }
    }
    /// Closes a timer from `timer` and frees its bit (rev-627-abi L1).
    pub fn drop_timer(&mut self, t: Timer<O>, bit: u32) {
        drop(t);
        self.free_bit(bit);
    }
    /// Blocks until some bit is signalled (or the timeout runs out: 0); takes and returns the bits.
    pub fn wait(&self, timeout_us: u32) -> Result<u32> {
        self.notify.wait(timeout_us)
    }
    pub fn wait_forever(&self) -> Result<u32> {
        self.wait(TIMEOUT_FOREVER)
    }
}

/// Whether `bits` (from `Hub::wait`) include source `bit`.
pub const fn fired(bits: u32, bit: u32) -> bool {
    bits >> bit & 1 != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockOs;
    use std::vec::Vec;

    #[test]
    fn bits_are_unique_and_run_out_at_24() {
        let mut b = BitSet::new();
        let all: Vec<u32> = (0..24).map(|_| b.alloc().unwrap()).collect();
        assert_eq!(all, (0..24).collect::<Vec<u32>>());
        assert_eq!(b.alloc(), None);
        b.free(5);
        assert_eq!(b.alloc(), Some(5));
        assert!(b.is_taken(5) && !fired(0b10, 0));
    }

    #[test]
    fn dropped_timers_give_their_bit_back() {
        let os = MockOs::new();
        let mut hub = Hub::new(&os).unwrap();
        for _ in 0..100 {
            let (t, bit) = hub.timer().unwrap();
            hub.drop_timer(t, bit);
        }
        assert!(hub.timer().is_ok(), "100 timers made and dropped never ran the hub out");
    }

    #[test]
    fn a_timer_signals_its_own_bit() {
        let os = MockOs::new();
        let mut hub = Hub::new(&os).unwrap();
        let (_t0, b0) = hub.timer().unwrap();
        let (_t1, b1) = hub.timer().unwrap();
        assert_ne!(b0, b1);
        assert_eq!(hub.wait(0), Ok(0));
        _t1.set(500, 0).unwrap();
        os.advance(499);
        assert_eq!(hub.wait(0), Ok(0), "not yet");
        os.advance(1);
        let bits = hub.wait(0).unwrap();
        assert!(fired(bits, b1) && !fired(bits, b0), "only the timer that expired, on its own bit");
    }
}
