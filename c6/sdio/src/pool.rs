//! Buffer ownership. Every frame buffer is in exactly one state: free, held by the software (`App`) or handed to the
//! SDIO DMA (`Hw`). Every move between them is a method that refuses a buffer in the wrong state, so a buffer can never
//! be armed twice, released while the hardware still owns it, or given to two users: the zero-copy rule of #736 as
//! a checked invariant, not a convention.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Owner {
    Free,
    App,
    Hw,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PoolError {
    /// No such buffer.
    Index,
    /// The buffer is in another state than the move needs (the one it is in).
    State(Owner),
}

#[derive(Clone, Copy, Debug)]
pub struct Pool<const N: usize> {
    owner: [Owner; N],
    low_water: u8,
    /// `take` calls that found no free buffer.
    denied: u32,
}

impl<const N: usize> Pool<N> {
    pub const fn new() -> Self {
        assert!(N <= 255);
        Pool { owner: [Owner::Free; N], low_water: N as u8, denied: 0 }
    }

    pub fn owner(&self, i: u8) -> Option<Owner> {
        self.owner.get(usize::from(i)).copied()
    }

    pub fn count(&self, o: Owner) -> usize {
        self.owner.iter().filter(|x| **x == o).count()
    }

    /// Fewest free buffers seen since the start.
    pub fn low_water(&self) -> u8 {
        self.low_water
    }

    pub fn denied(&self) -> u32 {
        self.denied
    }

    fn moves(&mut self, i: u8, from: Owner, to: Owner) -> Result<(), PoolError> {
        let slot = self.owner.get_mut(usize::from(i)).ok_or(PoolError::Index)?;
        if *slot != from {
            return Err(PoolError::State(*slot));
        }
        *slot = to;
        Ok(())
    }

    fn note_low(&mut self) {
        let free = self.count(Owner::Free).min(255) as u8;
        self.low_water = self.low_water.min(free);
    }

    /// Free -> App: the lowest free buffer, or none (counted).
    pub fn take(&mut self) -> Option<u8> {
        let Some(i) = self.owner.iter().position(|o| *o == Owner::Free) else {
            self.denied = self.denied.saturating_add(1);
            return None;
        };
        if let Some(o) = self.owner.get_mut(i) {
            *o = Owner::App;
        }
        self.note_low();
        Some(i as u8)
    }

    /// App -> Hw: the DMA owns the buffer from here until it hands it back.
    pub fn give_hw(&mut self, i: u8) -> Result<(), PoolError> {
        self.moves(i, Owner::App, Owner::Hw)
    }

    /// Hw -> App: the DMA is done with the buffer.
    pub fn take_hw(&mut self, i: u8) -> Result<(), PoolError> {
        self.moves(i, Owner::Hw, Owner::App)
    }

    /// App -> Free.
    pub fn release(&mut self, i: u8) -> Result<(), PoolError> {
        self.moves(i, Owner::App, Owner::Free)
    }

    /// Every buffer back to free (the hardware was reset, so it owns nothing).
    pub fn reset(&mut self) {
        self.owner = [Owner::Free; N];
    }
}

impl<const N: usize> Default for Pool<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_move_checks_the_state() {
        let mut p = Pool::<2>::new();
        let a = p.take().unwrap();
        assert_eq!(p.take_hw(a), Err(PoolError::State(Owner::App)), "not with the hardware");
        assert_eq!(p.give_hw(a), Ok(()));
        assert_eq!(p.give_hw(a), Err(PoolError::State(Owner::Hw)), "armed twice");
        assert_eq!(p.release(a), Err(PoolError::State(Owner::Hw)), "released under the DMA");
        assert_eq!(p.take_hw(a), Ok(()));
        assert_eq!(p.release(a), Ok(()));
        assert_eq!(p.release(a), Err(PoolError::State(Owner::Free)), "double release");
        assert_eq!(p.give_hw(9), Err(PoolError::Index));
    }

    #[test]
    fn conserved_and_counted() {
        let mut p = Pool::<3>::new();
        let (a, b, c) = (p.take().unwrap(), p.take().unwrap(), p.take().unwrap());
        assert_eq!(p.take(), None);
        assert_eq!((p.denied(), p.low_water()), (1, 0));
        p.give_hw(a).unwrap();
        p.release(b).unwrap();
        assert_eq!((p.count(Owner::Free), p.count(Owner::App), p.count(Owner::Hw)), (1, 1, 1));
        assert_eq!(p.take(), Some(b), "the lowest free index");
        let _ = c;
        p.reset();
        assert_eq!(p.count(Owner::Free), 3);
    }
}
