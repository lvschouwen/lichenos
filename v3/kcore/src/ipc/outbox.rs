//! The router's answers on their way to the client hart, in order (#625, rev-625b M1). A delivery answers the
//! receiver before the sender, so the client takes the receiver's reference on a moved handle before it drops the
//! sender's; if the queue to the client hart refuses the receiver's answer and a later one got through first, the
//! object could reach 0 references (freed) and then be referenced again. So once one answer waits, every later one
//! waits behind it: answers leave strictly in the order the router gave them.

/// At most `N` answers waiting (the router has one call per place, so N = places suffices).
pub struct Outbox<T: Copy, const N: usize> {
    q: [Option<T>; N],
    head: usize,
    len: usize,
}

impl<T: Copy, const N: usize> Default for Outbox<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> Outbox<T, N> {
    pub const fn new() -> Self {
        Self { q: [None; N], head: 0, len: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Send `m` now if nothing waits and `try_send` takes it; else queue it behind the waiting ones. False only if the
    /// queue is full (cannot happen with one call per place; the caller then holds `m` itself).
    pub fn send(&mut self, m: T, mut try_send: impl FnMut(T) -> bool) -> bool {
        self.flush_with(&mut try_send);
        if self.len == 0 && try_send(m) {
            return true;
        }
        self.push(m)
    }

    /// Queue `m` without trying (the transport is known to refuse, or something waits).
    pub fn push(&mut self, m: T) -> bool {
        if self.len == N {
            return false;
        }
        self.q[(self.head + self.len) % N] = Some(m);
        self.len += 1;
        true
    }

    /// Send the waiting answers, oldest first, as long as `try_send` takes them.
    pub fn flush(&mut self, mut try_send: impl FnMut(T) -> bool) {
        self.flush_with(&mut try_send);
    }

    fn flush_with(&mut self, try_send: &mut impl FnMut(T) -> bool) {
        while self.len != 0 {
            let Some(m) = self.q[self.head] else { return };
            if !try_send(m) {
                return;
            }
            self.q[self.head] = None;
            self.head = (self.head + 1) % N;
            self.len -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    /// Once one answer waits, every later one waits behind it, and they leave in the order given.
    #[test]
    fn answers_leave_in_order_behind_a_refused_one() {
        let mut o: Outbox<u32, 4> = Outbox::new();
        let mut sent = Vec::new();
        assert!(o.send(1, |m| {
            sent.push(m);
            true
        }));
        assert!(o.send(2, |_| false), "refused: queued");
        // the transport has room again, but 3 must not overtake 2
        assert!(o.send(3, |m| {
            sent.push(m);
            m != 3 // takes 2 (flushed first), refuses 3 once
        }));
        assert_eq!(sent, [1, 2, 3]);
        assert!(!o.is_empty(), "3 waits after its refusal");
        o.flush(|m| {
            sent.push(m);
            true
        });
        assert_eq!(sent, [1, 2, 3, 3]);
        assert!(o.is_empty());
        for m in 0..4 {
            assert!(o.push(m));
        }
        assert!(!o.push(9), "full");
    }
}
