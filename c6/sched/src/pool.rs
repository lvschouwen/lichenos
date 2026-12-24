//! Run-time resources for esp-radio (#735): the stack pool its `task_create` draws from and the wait-queue ids its
//! semaphores get. Both are fixed tables sized up front and fail loudly when full: a stack is PMP-guarded once at boot
//! (guards are locked until reset, #754), so it can only come from a pool that exists before the first thread runs.

/// Stack-pool slots for esp-radio's threads: the Wi-Fi driver task and the Compat timer task, one spare; the Bluetooth
/// controller's task in its test build (#873).
pub const RADIO_SLOTS: usize = if cfg!(feature = "ble") { 4 } else { 3 };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    /// The request is larger than a slot's usable size.
    TooBig,
    /// Every slot is in use.
    Full,
}

/// Which pool slot each thread holds, and the largest request seen (the bench sizes the slots from it).
#[derive(Debug, Clone, Copy)]
pub struct StackPool<const N: usize> {
    owner: [Option<u8>; N],
    /// Usable bytes per slot (above its guard).
    slot_bytes: usize,
    pub largest_request: usize,
    pub in_use_peak: usize,
}

impl<const N: usize> StackPool<N> {
    pub const fn new(slot_bytes: usize) -> Self {
        StackPool { owner: [None; N], slot_bytes, largest_request: 0, in_use_peak: 0 }
    }

    /// A free slot for thread slot `tid`, for a stack of `bytes`.
    pub fn take(&mut self, tid: u8, bytes: usize) -> Result<usize, PoolError> {
        self.largest_request = self.largest_request.max(bytes);
        if bytes > self.slot_bytes {
            return Err(PoolError::TooBig);
        }
        let i = self.owner.iter().position(Option::is_none).ok_or(PoolError::Full)?;
        self.owner[i] = Some(tid);
        self.in_use_peak = self.in_use_peak.max(self.in_use());
        Ok(i)
    }

    /// Give back the slot thread `tid` held, if any (its thread ended); returns the slot.
    pub fn release(&mut self, tid: u8) -> Option<usize> {
        let i = self.owner.iter().position(|o| *o == Some(tid))?;
        self.owner[i] = None;
        Some(i)
    }

    /// The thread holding slot `i`.
    pub fn owner(&self, i: usize) -> Option<u8> {
        self.owner.get(i).copied().flatten()
    }

    pub fn in_use(&self) -> usize {
        self.owner.iter().filter(|o| o.is_some()).count()
    }
}

/// Wait-queue ids `FIRST..crate::MAX_QUEUES` handed out at run time (the kernel's own fixed ids lie below `FIRST`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Ids {
    used: u128,
    pub peak: u32,
}

pub const FIRST_DYNAMIC_QUEUE: u16 = 8;

impl Ids {
    pub const fn new() -> Self {
        Ids { used: 0, peak: 0 }
    }

    /// The lowest free id, or `None` when all are taken.
    pub fn take(&mut self) -> Option<u16> {
        let id = (FIRST_DYNAMIC_QUEUE..crate::MAX_QUEUES).find(|&i| self.used & (1 << i) == 0)?;
        self.used |= 1 << id;
        self.peak = self.peak.max(self.in_use());
        Some(id)
    }

    /// Free `id`; false when it was not taken (a double delete or a foreign id).
    pub fn release(&mut self, id: u16) -> bool {
        if !(FIRST_DYNAMIC_QUEUE..crate::MAX_QUEUES).contains(&id) || self.used & (1 << id) == 0 {
            return false;
        }
        self.used &= !(1 << id);
        true
    }

    pub fn in_use(&self) -> u32 {
        self.used.count_ones()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stack_slot_is_refused_when_too_big_or_all_taken_and_comes_back_on_release() {
        let mut p = StackPool::<2>::new(8192);
        assert_eq!(p.take(5, 8193), Err(PoolError::TooBig));
        assert_eq!(p.largest_request, 8193);
        assert_eq!(p.take(5, 6656), Ok(0));
        assert_eq!(p.take(6, 8192), Ok(1));
        assert_eq!(p.take(7, 100), Err(PoolError::Full));
        assert_eq!(p.owner(1), Some(6));
        assert_eq!(p.release(5), Some(0));
        assert_eq!(p.release(5), None);
        assert_eq!(p.take(7, 100), Ok(0));
        assert_eq!(p.in_use_peak, 2);
    }

    #[test]
    fn queue_ids_start_above_the_kernels_own_run_out_loudly_and_refuse_a_double_release() {
        let mut ids = Ids::new();
        let first = ids.take();
        assert_eq!(first, Some(FIRST_DYNAMIC_QUEUE));
        let n = (crate::MAX_QUEUES - FIRST_DYNAMIC_QUEUE) as u32;
        for _ in 1..n {
            assert!(ids.take().is_some());
        }
        assert_eq!(ids.take(), None);
        assert_eq!(ids.peak, n);
        assert!(ids.release(FIRST_DYNAMIC_QUEUE));
        assert!(!ids.release(FIRST_DYNAMIC_QUEUE));
        assert!(!ids.release(3), "a kernel id is never released");
        assert_eq!(ids.take(), Some(FIRST_DYNAMIC_QUEUE));
    }
}
