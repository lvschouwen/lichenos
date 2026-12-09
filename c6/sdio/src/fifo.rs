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
    pub fn clear(&mut self) {
        *self = Self::new();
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
}
