//! A bounded ring of `Copy` values: the queues of the SDIO path never grow, they refuse.

#[derive(Clone, Copy, Debug)]
pub struct Fifo<T: Copy, const N: usize> {
    items: [Option<T>; N],
    head: usize,
    len: usize,
}

impl<T: Copy, const N: usize> Fifo<T, N> {
    pub const fn new() -> Self {
        Fifo { items: [None; N], head: 0, len: 0 }
    }
    pub const fn len(&self) -> usize {
        self.len
    }
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub const fn is_full(&self) -> bool {
        self.len >= N
    }
    /// Refuses (gives the value back) when full.
    pub fn push(&mut self, v: T) -> Result<(), T> {
        if self.is_full() {
            return Err(v);
        }
        let at = self.head.wrapping_add(self.len).checked_rem(N).unwrap_or(0);
        match self.items.get_mut(at) {
            Some(slot) => *slot = Some(v),
            None => return Err(v),
        }
        self.len = self.len.wrapping_add(1);
        Ok(())
    }
    /// Queues a value built in the slot itself: `blank` is copied from static memory and `fill` edits it there, so a
    /// large item never exists on the caller's stack (the SDIO thread's is 4 KiB, #897). Refuses when full.
    pub fn push_with(&mut self, blank: &'static T, fill: impl FnOnce(&mut T)) -> bool {
        if self.is_full() {
            return false;
        }
        let at = self.head.wrapping_add(self.len).checked_rem(N).unwrap_or(0);
        let Some(slot) = self.items.get_mut(at) else { return false };
        fill(slot.insert(*blank));
        self.len = self.len.wrapping_add(1);
        true
    }
    /// The oldest item by reference: `peek` copies it, which a 1.5 KiB net slot must not do on the SDIO stack.
    pub fn peek_ref(&self) -> Option<&T> {
        if self.is_empty() {
            return None;
        }
        self.items.get(self.head)?.as_ref()
    }
    pub fn peek(&self) -> Option<T> {
        if self.is_empty() {
            return None;
        }
        self.items.get(self.head).copied().flatten()
    }
    pub fn pop(&mut self) -> Option<T> {
        let v = self.peek()?;
        if let Some(slot) = self.items.get_mut(self.head) {
            *slot = None;
        }
        self.head = self.head.wrapping_add(1).checked_rem(N).unwrap_or(0);
        self.len = self.len.wrapping_sub(1);
        Some(v)
    }
    /// Slot by slot: `*self = Self::new()` builds a whole queue on the stack first, and the net queue's is larger than
    /// the SDIO thread's stack (#897). Not `fill(None)` either: it takes a whole slot by value.
    #[allow(clippy::manual_slice_fill)]
    pub fn clear(&mut self) {
        for slot in &mut self.items {
            *slot = None;
        }
        self.head = 0;
        self.len = 0;
    }
}

impl<T: Copy, const N: usize> Default for Fifo<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_wrap_and_refusal() {
        let mut f = Fifo::<u8, 3>::new();
        assert!(f.push(1).is_ok() && f.push(2).is_ok() && f.push(3).is_ok());
        assert_eq!(f.push(4), Err(4), "a full ring refuses, it never overwrites");
        assert_eq!(f.pop(), Some(1));
        assert!(f.push(5).is_ok());
        assert_eq!((f.pop(), f.pop(), f.pop(), f.pop()), (Some(2), Some(3), Some(5), None));
        assert!(f.is_empty());
    }

    #[test]
    fn clear_empties() {
        let mut f = Fifo::<u8, 2>::new();
        let _ = f.push(1);
        f.clear();
        assert_eq!((f.len(), f.peek()), (0, None));
    }

    /// The SDIO thread has a 4 KiB stack and the net queues hold 1.5 KiB frames: `clear` must not build a queue there
    /// (#897). Here the queue is 64 KiB and the thread has 48.
    #[test]
    fn push_with_fills_in_place_and_refuses_when_full() {
        static BLANK: [u8; 4] = [0; 4];
        let mut f = Fifo::<[u8; 4], 2>::new();
        assert!(f.push_with(&BLANK, |v| v[0] = 7));
        assert!(f.push_with(&BLANK, |v| v[1] = 8));
        assert!(!f.push_with(&BLANK, |v| v[2] = 9));
        assert_eq!((f.pop(), f.pop(), f.pop()), (Some([7, 0, 0, 0]), Some([0, 8, 0, 0]), None));
    }

    #[test]
    fn clearing_a_large_queue_takes_no_stack_for_it() {
        let mut f = std::boxed::Box::new(Fifo::<[u8; 16 * 1024], 4>::new());
        let _ = f.push([1; 16 * 1024]);
        let t = std::thread::Builder::new().stack_size(48 * 1024).spawn(move || {
            f.clear();
            f.len()
        });
        assert_eq!(t.unwrap().join().unwrap(), 0);
    }
}
