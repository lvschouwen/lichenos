//! Syscall forwarding from core 1 to core 0 (#619). Pure logic: the kernel's `forward` (core 1) and `services`
//! (core 0) glue it to the mailbox and the console.
//!
//! The rules it encodes:
//! - A U pointer is checked against the caller's own regions on core 1 (`in_region`, overflow-safe) and its bytes are
//!   copied into a kernel bounce buffer there; core 0 only ever sees the copy and a length, never a U address.
//! - At most one call in flight per process (`Calls`): the caller is blocked until its reply, so a flooding process
//!   can never queue more than one request and never fill the mailbox. Replies are matched by process *and* sequence
//!   number, so a late reply to a call that was cancelled (the process ended, the stage ended) is dropped and counted.
//! - Core 0 prints a forwarded WRITE only when the console ring has room for it on top of a reserve kept for the
//!   kernel's own rows (`fits`); otherwise it holds the reply, which keeps the caller blocked: back-pressure at the
//!   UART's rate instead of dropped log lines. `Lines` puts each process's output on lines of its own.

/// `[ptr, ptr + len)` lies inside `[base, base + size)`, with no overflow anywhere (an empty range must still start
/// inside, or at the end of, the region).
pub fn in_region(ptr: usize, len: usize, base: usize, size: usize) -> bool {
    match (ptr.checked_add(len), base.checked_add(size)) {
        (Some(end), Some(top)) => ptr >= base && end <= top,
        _ => false,
    }
}

/// Which way a syscall moves bytes between an app and the kernel (#624 decision 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// The kernel reads app memory: the source must be readable, its text (R+X) or its data (R+W).
    In,
    /// The kernel writes app memory: the target must be writable app data, never text, so no syscall can patch an
    /// app's code (W^X holds for the kernel's writes too).
    Out,
}

/// `[ptr, ptr + len)` lies inside a region process `s` may move bytes through in direction `dir`. Every copy-in and
/// copy-out checks this first, with the exact length it then copies. `heap` is the process's heap block (#750,
/// `heap::Heap::block`), R+W like its data place; None for an in-place heap.
pub fn user_range(s: &crate::image::Slot, heap: Option<(usize, usize)>, ptr: usize, len: usize, dir: Dir) -> bool {
    let data = in_region(ptr, len, s.data, s.data_len) || heap.is_some_and(|(b, n)| in_region(ptr, len, b, n));
    match dir {
        Dir::In => data || in_region(ptr, len, s.text, s.len),
        Dir::Out => data,
    }
}

/// `user_range` for a syscall buffer that may be empty (#625, rev-627-abi H1): a length of 0 means the pointer is
/// ignored and never checked (an empty Rust slice's pointer is dangling, e.g. 1), since nothing is ever copied.
pub fn user_buf(s: &crate::image::Slot, heap: Option<(usize, usize)>, ptr: usize, len: usize, dir: Dir) -> bool {
    len == 0 || user_range(s, heap, ptr, len, dir)
}

/// A bounded forward (WRITE, SHM_CREATE) still unanswered this long is lost: the caller counts as hung and core 1 stops
/// beating (#676 L3). Past the longest legitimate hold (console back-pressure at the UART's rate: a full ring is about
/// 1.4 s), and well inside what a user would sit through; the watch then needs `crash::HANG_MS` more to reset.
pub const FORWARD_STALL_MS: u64 = 10_000;

/// Whether the oldest bounded call (`Calls::oldest_bounded`) has waited past `FORWARD_STALL_MS` at `now_ms`.
pub const fn stalled(oldest: Option<u64>, now_ms: u64) -> bool {
    match oldest {
        Some(t) => now_ms.saturating_sub(t) >= FORWARD_STALL_MS,
        None => false,
    }
}

/// One process's slot in `Calls`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Free,
    /// A call is in flight with this seq; the caller waits for it.
    Waiting(u32),
    /// The caller is gone (`cancel`) but core 0 may still read its bounce buffer for call `seq`: the slot stays lent
    /// until that call's reply comes back (stale) or the stage ends (`carry`).
    Lent(u32),
}

/// The calls in flight on one hart, one slot per process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calls<const N: usize> {
    seq: u32,
    slots: [Slot; N],
    /// When each bounded call began (`begin_bounded`, ms + 1; 0 for none): the calls core 0 always answers promptly.
    since: [u64; N],
    /// Replies that matched no call in flight (a lent slot's reply included).
    pub stale: u32,
}

impl<const N: usize> Calls<N> {
    pub const fn new() -> Self {
        Self { seq: 0, slots: [Slot::Free; N], since: [0; N], stale: 0 }
    }

    /// Start a call for `proc`: its fresh sequence number, or None when `proc`'s slot is not free (a call in flight,
    /// the limit is one, or lent) or out of range. Sequence numbers are never reused within the table's life (they
    /// wrap at 2^32).
    pub fn begin(&mut self, proc: usize) -> Option<u32> {
        let w = self.slots.get_mut(proc)?;
        if *w != Slot::Free {
            return None;
        }
        self.seq = self.seq.wrapping_add(1);
        *w = Slot::Waiting(self.seq);
        self.since[proc] = 0;
        Some(self.seq)
    }

    /// `begin` for a call that core 0 always answers within moments (WRITE, SHM_CREATE): its start is kept, so a caller
    /// still blocked on it after `FORWARD_STALL_MS` counts as a hang (#676 L3). An IPC call is not one: a parent's WAIT
    /// on its child is allowed to block for good, and the calls that may time out do so on their own.
    pub fn begin_bounded(&mut self, proc: usize, now_ms: u64) -> Option<u32> {
        let seq = self.begin(proc)?;
        self.since[proc] = now_ms.saturating_add(1);
        Some(seq)
    }

    /// The start of the oldest bounded call still in flight (ms), if any.
    pub fn oldest_bounded(&self) -> Option<u64> {
        let mut oldest = None;
        for (w, &t) in self.slots.iter().zip(&self.since) {
            if t != 0 && matches!(w, Slot::Waiting(_)) {
                oldest = Some(oldest.map_or(t - 1, |o: u64| o.min(t - 1)));
            }
        }
        oldest
    }

    /// A reply for `proc` with `seq` arrived: true if it answers that process's call in flight (which is then done).
    /// Anything else is stale and counted; the reply a lent slot waits for frees it.
    pub fn complete(&mut self, proc: usize, seq: u32) -> bool {
        let Some(w) = self.slots.get_mut(proc) else {
            self.stale = self.stale.saturating_add(1);
            return false;
        };
        match *w {
            Slot::Waiting(s) if s == seq => {
                *w = Slot::Free;
                true
            }
            Slot::Lent(s) if s == seq => {
                *w = Slot::Free;
                self.stale = self.stale.saturating_add(1);
                false
            }
            _ => {
                self.stale = self.stale.saturating_add(1);
                false
            }
        }
    }

    /// A reply for `proc` with `seq` arrived (#625): `Some(true)` if it answers that process's call in flight,
    /// `Some(false)` if it answers the call of a process that ended (the slot was lent: it is free again now, and
    /// whatever the reply carries must be let go), None for anything else (stale, counted).
    pub fn finish(&mut self, proc: usize, seq: u32) -> Option<bool> {
        let lent = matches!(self.slots.get(proc), Some(Slot::Lent(s)) if *s == seq);
        if self.complete(proc, seq) {
            Some(true)
        } else {
            lent.then_some(false)
        }
    }

    /// `proc` ended: its call answers nobody now, but core 0 may still be reading its bounce buffer, so the slot is
    /// lent (not free) until that call's reply or the stage end.
    pub fn cancel(&mut self, proc: usize) {
        if let Some(w) = self.slots.get_mut(proc)
            && let Slot::Waiting(s) = *w
        {
            *w = Slot::Lent(s);
        }
    }

    /// The request never left (the mailbox was full): nobody reads the buffer, the slot is free again at once.
    pub fn withdraw(&mut self, proc: usize) {
        if let Some(w) = self.slots.get_mut(proc)
            && matches!(*w, Slot::Waiting(_))
        {
            *w = Slot::Free;
        }
    }

    /// `proc`'s slot holds a call in flight or is lent: nothing may load a new process there or begin a call.
    pub fn busy(&self, proc: usize) -> bool {
        self.slots.get(proc).is_some_and(|w| *w != Slot::Free)
    }

    /// An empty table for the next stage that goes on from this one's sequence numbers, so a late reply from this
    /// stage can never match a call of the next one.
    pub const fn carry(&self) -> Self {
        Self { seq: self.seq, slots: [Slot::Free; N], since: [0; N], stale: 0 }
    }

    pub fn in_flight(&self, proc: usize) -> bool {
        self.slots.get(proc).is_some_and(|w| matches!(w, Slot::Waiting(_)))
    }

    pub fn outstanding(&self) -> usize {
        self.slots.iter().filter(|w| matches!(w, Slot::Waiting(_))).count()
    }
}

impl<const N: usize> Default for Calls<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// What core 0's console prints of a forwarded WRITE: the printable ASCII bytes and newlines, nothing else.
pub fn printable(b: u8) -> bool {
    b == b'\n' || (0x20..0x7F).contains(&b)
}

/// Per-process line state of the forwarded console: a prefix at the start of each of a process's lines, so its bytes
/// never run into another process's line or into a kernel row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lines<const N: usize> {
    open: [bool; N],
}

impl<const N: usize> Lines<N> {
    pub const fn new() -> Self {
        Self { open: [false; N] }
    }

    /// Console bytes that `render` would queue for `bytes` from `proc` with a `prefix_len`-byte prefix: a newline
    /// counts two (the console sends CR LF), and printing another process's bytes first closes its open line.
    pub fn cost(&self, proc: usize, bytes: &[u8], prefix_len: usize) -> usize {
        let others = self.open.iter().enumerate().any(|(i, &o)| o && i != proc);
        let mut open = self.open.get(proc).copied().unwrap_or(false);
        let mut n = if others { 2 } else { 0 };
        for &b in bytes.iter().filter(|&&b| printable(b)) {
            if !open {
                n += prefix_len;
                open = true;
            }
            if b == b'\n' {
                n += 2;
                open = false;
            } else {
                n += 1;
            }
        }
        n
    }

    /// The longest prefix of `bytes` whose `cost` stays within `budget`: a WRITE larger than the console can ever take
    /// is cut to this and reports the shorter length, like a partial POSIX write.
    pub fn fit_len(&self, proc: usize, bytes: &[u8], prefix_len: usize, budget: usize) -> usize {
        let others = self.open.iter().enumerate().any(|(i, &o)| o && i != proc);
        let mut open = self.open.get(proc).copied().unwrap_or(false);
        let mut n = if others { 2 } else { 0 };
        for (i, &b) in bytes.iter().enumerate() {
            let step = match (printable(b), open, b == b'\n') {
                (false, _, _) => 0,
                (true, o, nl) => (if o { 0 } else { prefix_len }) + if nl { 2 } else { 1 },
            };
            if n + step > budget {
                return i;
            }
            n += step;
            if printable(b) {
                open = b != b'\n';
            }
        }
        bytes.len()
    }

    /// Emit `bytes` from `proc`: `prefix()` before each of its lines, `emit(b)` for each printable byte. If another
    /// process has a line open, it is ended first (`emit(b'\n')`). Returns the bytes `emit` saw.
    pub fn render(&mut self, proc: usize, bytes: &[u8], mut prefix: impl FnMut(), mut emit: impl FnMut(u8)) -> usize {
        if proc >= N {
            return 0;
        }
        let mut n = 0;
        if self.open.iter().enumerate().any(|(i, &o)| o && i != proc) {
            emit(b'\n');
            n += 1;
            self.open = [false; N];
        }
        for &b in bytes.iter().filter(|&&b| printable(b)) {
            if !self.open[proc] {
                prefix();
                self.open[proc] = true;
            }
            emit(b);
            n += 1;
            if b == b'\n' {
                self.open[proc] = false;
            }
        }
        n
    }

    /// End every open line (before a kernel row). True if a newline is needed.
    pub fn close(&mut self) -> bool {
        let any = self.open.iter().any(|&o| o);
        self.open = [false; N];
        any
    }
}

impl<const N: usize> Default for Lines<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Requests held in arrival order (core 0's console): the oldest is served first and nothing overtakes it.
#[derive(Clone, Copy, Debug)]
pub struct Fifo<T: Copy, const N: usize> {
    buf: [Option<T>; N],
    head: usize,
    len: usize,
}

impl<T: Copy, const N: usize> Fifo<T, N> {
    pub const fn new() -> Self {
        Self { buf: [None; N], head: 0, len: 0 }
    }
    /// Append `v`; gives it back when full.
    pub fn push(&mut self, v: T) -> Result<(), T> {
        if self.len == N {
            return Err(v);
        }
        self.buf[(self.head + self.len) % N] = Some(v);
        self.len += 1;
        Ok(())
    }
    pub fn front(&self) -> Option<T> {
        if self.len == 0 {
            None
        } else {
            self.buf[self.head]
        }
    }
    pub fn pop(&mut self) -> Option<T> {
        let v = self.front()?;
        self.buf[self.head] = None;
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(v)
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Offer every held entry to `f` once, oldest first; it stays, in its place, where `f` returns false.
    pub fn sweep(&mut self, mut f: impl FnMut(T) -> bool) {
        for _ in 0..self.len {
            if let Some(v) = self.pop()
                && !f(v)
            {
                let _ = self.push(v); // the slot it just left
            }
        }
    }
    /// Any held entry matches `f`.
    pub fn any(&self, f: impl Fn(&T) -> bool) -> bool {
        (0..self.len).any(|i| self.buf[(self.head + i) % N].as_ref().is_some_and(&f))
    }
}

impl<T: Copy, const N: usize> Default for Fifo<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// A forwarded write of `cost` bytes may go into a console ring with `free` bytes free only if `reserve` bytes stay
/// free after it: the kernel's own rows always find room, whatever an app floods.
pub fn fits(cost: usize, free: usize, reserve: usize) -> bool {
    cost.checked_add(reserve).is_some_and(|need| need <= free)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// #967: creates that wait for clean memory: each is offered once per sweep, and those that stay keep their order.
    #[test]
    fn a_sweep_offers_each_once_and_keeps_the_order_of_the_rest() {
        let mut q: Fifo<u32, 4> = Fifo::new();
        // so the entries lie across the end of the buffer
        q.push(0).unwrap();
        q.push(0).unwrap();
        assert_eq!((q.pop(), q.pop()), (Some(0), Some(0)));
        (1..=4).for_each(|v| q.push(v).unwrap());
        let mut seen = std::vec::Vec::new();
        q.sweep(|v| {
            seen.push(v);
            v % 2 == 0
        });
        assert_eq!(seen, [1, 2, 3, 4]);
        assert_eq!((q.pop(), q.pop(), q.pop()), (Some(1), Some(3), None));
    }
    use proptest::prelude::*;
    use std::vec::Vec;

    #[test]
    fn a_range_must_lie_inside_the_region() {
        assert!(in_region(0x1000, 0x10, 0x1000, 0x100));
        assert!(in_region(0x10F0, 0x10, 0x1000, 0x100));
        assert!(!in_region(0x10F1, 0x10, 0x1000, 0x100));
        assert!(!in_region(0x0FFF, 0x10, 0x1000, 0x100));
        assert!(in_region(0x1100, 0, 0x1000, 0x100), "an empty range at the end is inside");
        assert!(!in_region(0x1101, 0, 0x1000, 0x100));
    }

    #[test]
    fn a_wrapping_range_or_region_is_refused() {
        assert!(!in_region(usize::MAX - 3, 8, 0, usize::MAX));
        assert!(!in_region(0x1000, 0x10, usize::MAX - 0x10, 0x100));
        assert!(!in_region(4, usize::MAX, 0, 0x100));
    }

    proptest! {
        /// Whatever the numbers, an accepted range is inside the region in exact (u128) arithmetic.
        #[test]
        fn an_accepted_range_is_inside(ptr in any::<u32>(), len in any::<u32>(), base in any::<u32>(), size in any::<u32>()) {
            let (p, l, b, s) = (ptr as usize, len as usize, base as usize, size as usize);
            let exact = p as u128 >= b as u128 && p as u128 + l as u128 <= b as u128 + s as u128;
            if in_region(p, l, b, s) {
                prop_assert!(exact);
            }
        }
    }

    #[test]
    fn one_call_in_flight_per_process() {
        let mut c = Calls::<3>::new();
        let s0 = c.begin(0).unwrap();
        assert_eq!(c.begin(0), None, "a second call while the first is in flight");
        let s1 = c.begin(1).unwrap();
        assert_ne!(s0, s1);
        assert_eq!(c.outstanding(), 2);
        assert!(c.complete(0, s0));
        assert!(!c.in_flight(0));
        assert!(c.begin(0).is_some(), "free again after its reply");
        assert_eq!(c.begin(3), None, "out of range");
    }

    #[test]
    fn a_reply_must_match_process_and_seq() {
        let mut c = Calls::<3>::new();
        let s0 = c.begin(0).unwrap();
        let s1 = c.begin(1).unwrap();
        assert!(!c.complete(1, s0), "another process's seq");
        assert!(!c.complete(0, s0.wrapping_add(7)), "a seq nobody sent");
        assert!(!c.complete(9, s0), "a process out of range");
        assert_eq!(c.stale, 3);
        assert!(c.in_flight(0) && c.in_flight(1), "stale replies leave the calls in flight");
        assert!(c.complete(0, s0) && c.complete(1, s1));
        assert!(!c.complete(0, s0), "a duplicate is stale");
        assert_eq!(c.stale, 4);
    }

    /// Review M2: a cancelled call leaves its slot lent (core 0 may still read the bounce buffer). Only that call's
    /// own reply, or the stage end, frees it; until then no call can begin there.
    #[test]
    fn a_cancelled_call_lends_its_slot_until_its_reply() {
        let mut c = Calls::<2>::new();
        let s = c.begin(1).unwrap();
        c.cancel(1);
        assert!(c.busy(1) && !c.in_flight(1));
        assert_eq!(c.begin(1), None, "a lent slot refuses a new call");
        assert!(!c.complete(1, s.wrapping_add(5)), "another seq does not free it");
        assert!(c.busy(1));
        assert!(!c.complete(1, s), "its own late reply answers nobody ...");
        assert!(!c.busy(1), "... but frees the slot");
        assert_eq!(c.stale, 2);
        let s2 = c.begin(1).unwrap();
        assert!(c.complete(1, s2));
    }

    #[test]
    fn the_stage_end_frees_a_lent_slot() {
        let mut c = Calls::<2>::new();
        c.begin(0).unwrap();
        c.cancel(0);
        assert!(!c.carry().busy(0));
    }

    #[test]
    fn a_request_that_never_left_frees_its_slot_at_once() {
        let mut c = Calls::<2>::new();
        c.begin(0).unwrap();
        c.withdraw(0);
        assert!(!c.busy(0));
    }

    #[test]
    fn a_carried_table_never_reuses_a_seq() {
        let mut c = Calls::<2>::new();
        let old = c.begin(0).unwrap();
        let mut next = c.carry();
        assert!(!next.in_flight(0));
        let new = next.begin(0).unwrap();
        assert_ne!(old, new);
        assert!(!next.complete(0, old), "the old stage's reply is stale in the new one");
    }

    /// #624 decision 7: core 0 never blocks on a slow service op. It holds the request and answers after its serve
    /// iteration, while other processes' calls begin and finish meanwhile; the held caller stays blocked and its late
    /// reply still wakes exactly it. A reply held past the caller's end only frees the lent slot.
    #[test]
    fn a_deferred_reply_wakes_its_caller_after_others_finished() {
        let mut c = Calls::<3>::new();
        let slow = c.begin(0).unwrap();
        for _ in 0..5 {
            let s = c.begin(1).unwrap();
            assert!(c.complete(1, s));
            assert!(c.in_flight(0), "the held call stays in flight");
        }
        assert_eq!(c.begin(0), None, "still one call in flight per process");
        assert!(c.complete(0, slow));
        assert_eq!(c.stale, 0);
        let held = c.begin(2).unwrap();
        c.cancel(2);
        assert!(!c.complete(2, held), "its caller is gone");
        assert!(!c.busy(2));
    }

    fn slot() -> crate::image::Slot {
        crate::image::Slot::new(0x1000, 0x3000, 0x1000)
    }

    /// #624 decision 3: no copy-out syscall may write an app's text.
    /// #625: a reply tells a live call from an ended process's (whose answer must be let go) from a stale one.
    #[test]
    fn finish_tells_live_from_lent_from_stale() {
        let mut c: Calls<3> = Calls::new();
        let a = c.begin(0).unwrap();
        assert_eq!(c.finish(0, a), Some(true));
        let b = c.begin(1).unwrap();
        c.cancel(1);
        assert_eq!(c.finish(1, b + 7), None);
        assert_eq!(c.finish(1, b), Some(false), "the ended process's answer");
        assert!(!c.busy(1), "and its slot is free again");
        assert_eq!(c.finish(1, b), None, "once");
        assert_eq!(c.finish(9, 1), None);
    }

    #[test]
    fn a_copy_out_into_text_is_refused() {
        let s = slot();
        assert!(user_range(&s, None, 0x1000, 48, Dir::In), "text is readable");
        assert!(!user_range(&s, None, 0x1000, 48, Dir::Out), "but never a copy-out target");
        assert!(!user_range(&s, None, 0x1FF0, 0x20, Dir::Out));
        assert!(user_range(&s, None, 0x3000, 0x1000, Dir::Out), "the whole data region");
        assert!(!user_range(&s, None, 0x3001, 0x1000, Dir::Out), "one past it");
        assert!(user_range(&s, None, 0x4000, 0, Dir::Out), "empty, at the end");
        assert!(!user_range(&s, None, 0x2000, 0, Dir::Out), "empty, between the regions");
        assert!(!user_range(&s, None, usize::MAX, 2, Dir::In), "wraps");
        assert!(!user_range(&s, None, 0x3800, usize::MAX, Dir::Out), "wraps");
        // a heap block (#750) is data: both ways, the whole block, not a byte past it
        let h = Some((0x8000, 0x2000));
        assert!(user_range(&s, h, 0x8000, 0x2000, Dir::Out));
        assert!(user_range(&s, h, 0x9FFF, 1, Dir::In));
        assert!(!user_range(&s, h, 0x9FFF, 2, Dir::Out), "one past the block");
        assert!(!user_range(&s, None, 0x8000, 4, Dir::In), "no block, nothing there");
        assert!(!user_range(&s, h, 0x3800, 0x6000, Dir::In), "not across the gap from the data place");
    }

    /// rev-627-abi H1: an empty buffer's pointer is ignored (the SDK's empty slice is dangling pointer 1); a non-empty
    /// one is checked exactly as `user_range`.
    #[test]
    fn an_empty_buffer_is_never_checked() {
        let s = slot();
        assert!(!user_range(&s, None, 1, 0, Dir::Out), "user_range alone refuses it");
        for (ptr, dir) in [(1, Dir::Out), (0, Dir::In), (usize::MAX, Dir::Out), (0x1000, Dir::Out)] {
            assert!(user_buf(&s, None, ptr, 0, dir));
        }
        assert!(!user_buf(&s, None, 1, 1, Dir::In));
        assert!(!user_buf(&s, None, 0x1000, 4, Dir::Out), "text is still never a copy-out target");
        assert!(user_buf(&s, None, 0x3000, 4, Dir::Out));
        // the heap block (#750, rev-750 M1): a syscall buffer there is the app's, both ways, and nothing past its end
        let h = Some((0x8000, 0x2000));
        for dir in [Dir::In, Dir::Out] {
            assert!(user_buf(&s, h, 0x8000, 0x2000, dir));
            assert!(user_buf(&s, h, 0x9FFC, 4, dir));
            assert!(!user_buf(&s, h, 0x9FFD, 4, dir), "one past the block");
            assert!(!user_buf(&s, h, 0xA000, 1, dir));
            assert!(!user_buf(&s, None, 0x8000, 4, dir), "no block, nothing there");
        }
    }

    proptest! {
        #[test]
        fn copy_out_is_data_only(ptr in 0usize..0x5000, len in 0usize..0x2000) {
            let s = slot();
            let out = user_range(&s, None, ptr, len, Dir::Out);
            prop_assert_eq!(out, ptr >= 0x3000 && ptr + len <= 0x4000);
            if out {
                prop_assert!(user_range(&s, None, ptr, len, Dir::In), "what may be written may be read");
            }
            if ptr < 0x2000 && len > 0 {
                prop_assert!(!out);
            }
        }
    }

    #[test]
    fn seqs_stay_unique_across_the_wrap() {
        let mut c = Calls::<1> { seq: u32::MAX - 1, ..Calls::new() };
        let a = c.begin(0).unwrap();
        c.complete(0, a);
        let b = c.begin(0).unwrap();
        assert_eq!((a, b), (u32::MAX, 0));
    }

    fn rendered(l: &mut Lines<3>, proc: usize, s: &[u8]) -> Vec<u8> {
        let out = core::cell::RefCell::new(Vec::new());
        l.render(proc, s, || out.borrow_mut().extend_from_slice(b"[p] "), |b| out.borrow_mut().push(b));
        out.into_inner()
    }

    #[test]
    fn a_prefix_starts_every_line_and_only_lines() {
        let mut l = Lines::<3>::new();
        assert_eq!(rendered(&mut l, 0, b"ab\ncd"), b"[p] ab\n[p] cd");
        assert_eq!(rendered(&mut l, 0, b"e\n"), b"e\n");
        assert!(!l.close());
    }

    #[test]
    fn unprintable_bytes_are_dropped() {
        let mut l = Lines::<3>::new();
        assert_eq!(rendered(&mut l, 1, b"\x1b[2Jx\r\x00\n"), b"[p] [2Jx\n");
        assert_eq!(rendered(&mut l, 1, b"\x07\x7f"), b"", "nothing printable: no prefix either");
    }

    #[test]
    fn another_process_closes_an_open_line() {
        let mut l = Lines::<3>::new();
        assert_eq!(rendered(&mut l, 0, b"..."), b"[p] ...");
        assert_eq!(rendered(&mut l, 2, b"x\n"), b"\n[p] x\n");
        assert_eq!(rendered(&mut l, 0, b"."), b"[p] .");
        assert!(l.close(), "an open line needs its newline before a kernel row");
        assert!(!l.close());
    }

    proptest! {
        /// `cost` is exactly what `render` queues on the console (a newline goes out as CR LF).
        #[test]
        fn cost_is_what_render_emits(steps in proptest::collection::vec((0usize..3, proptest::collection::vec(any::<u8>(), 0..40)), 0..20)) {
            let mut l = Lines::<3>::new();
            for (proc, bytes) in steps {
                let want = l.cost(proc, &bytes, 4);
                let out = rendered(&mut l, proc, &bytes);
                let on_wire = out.len() + out.iter().filter(|&&b| b == b'\n').count();
                prop_assert_eq!(want, on_wire);
            }
        }
    }

    /// The case the console service must refuse instead of holding: a full WRITE of newlines, each with its prefix,
    /// is more than a 4 KB ring can take with a 1 KB reserve, so it would never fit and its caller would never resume.
    #[test]
    fn a_write_of_newlines_can_outgrow_the_ring() {
        let l = Lines::<3>::new();
        let cost = l.cost(0, &[b'\n'; 256], 11);
        assert_eq!(cost, 256 * 13);
        assert!(!fits(cost, 4096, 1024));
        assert!(fits(l.cost(0, &[b'x'; 256], 11), 4096, 1024), "a full line of text does fit");
    }

    proptest! {
        /// `fit_len` is the longest prefix whose cost fits the budget.
        #[test]
        fn fit_len_is_the_longest_prefix_that_fits(open in any::<bool>(), bytes in proptest::collection::vec(any::<u8>(), 0..80), budget in 0usize..300) {
            let mut l = Lines::<3>::new();
            if open {
                rendered(&mut l, 0, b"x");
            }
            let n = l.fit_len(0, &bytes, 4, budget);
            prop_assert!(n <= bytes.len());
            prop_assert!(l.cost(0, &bytes[..n], 4) <= budget);
            if n < bytes.len() {
                prop_assert!(l.cost(0, &bytes[..n + 1], 4) > budget);
            }
        }
    }

    #[test]
    fn a_write_of_newlines_is_cut_to_what_the_console_can_take() {
        let l = Lines::<3>::new();
        let n = l.fit_len(0, &[b'\n'; 256], 11, 3072);
        assert_eq!(n, 3072 / 13);
        assert_eq!(l.fit_len(0, &[b'x'; 256], 11, 3072), 256);
    }

    #[test]
    fn held_requests_leave_in_arrival_order() {
        let mut f = Fifo::<u32, 3>::new();
        for v in [7, 8, 9] {
            f.push(v).unwrap();
        }
        assert_eq!(f.push(10), Err(10));
        assert!(f.any(|&v| v == 8) && !f.any(|&v| v == 10));
        assert_eq!(f.pop(), Some(7));
        f.push(10).unwrap();
        let out: Vec<u32> = core::iter::from_fn(|| f.pop()).collect();
        assert_eq!(out, [8, 9, 10]);
        assert!(f.is_empty() && f.front().is_none());
    }

    #[test]
    fn a_write_must_leave_the_reserve_free() {
        assert!(fits(100, 1124, 1024));
        assert!(!fits(101, 1124, 1024));
        assert!(!fits(usize::MAX, usize::MAX, 1));
        assert!(fits(0, 1024, 1024));
    }

    #[test]
    fn a_bounded_forward_unanswered_past_the_stall_limit_is_a_hang_and_an_answered_one_never_is() {
        let mut c = Calls::<4>::new();
        assert_eq!(c.oldest_bounded(), None);
        let a = c.begin_bounded(1, 1_000).unwrap();
        let _b = c.begin_bounded(2, 4_000).unwrap();
        assert_eq!(c.oldest_bounded(), Some(1_000), "the oldest of the two");
        assert!(!stalled(c.oldest_bounded(), 1_000 + FORWARD_STALL_MS - 1));
        assert!(stalled(c.oldest_bounded(), 1_000 + FORWARD_STALL_MS), "lost: the caller has waited too long");
        // answered: the other one is the oldest now
        assert!(c.complete(1, a));
        assert_eq!(c.oldest_bounded(), Some(4_000));
        // the caller ended (lent), or the request never left: nothing is blocked on it any more
        c.cancel(2);
        assert_eq!(c.oldest_bounded(), None);
        let w = c.begin_bounded(3, 9_000).unwrap();
        c.withdraw(3);
        assert_eq!((c.oldest_bounded(), w > 0), (None, true));
    }

    #[test]
    fn a_plain_call_is_never_counted_whatever_a_slot_held_before() {
        // an IPC call (a parent's WAIT) may block for good: it must not look like a lost forward
        let mut c = Calls::<2>::new();
        let s = c.begin_bounded(0, 100).unwrap();
        assert!(c.complete(0, s));
        let _ = c.begin(0).unwrap();
        assert_eq!(c.oldest_bounded(), None);
        assert!(!stalled(c.oldest_bounded(), u64::MAX));
    }
}
