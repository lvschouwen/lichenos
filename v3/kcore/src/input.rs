//! The raw input event queue on core 0 (#629): what the keyboard driver produces and #633's input service consumes.
//! Fixed size, no allocation. A full queue drops the newest event and counts it: the consumer reads `take_overflow` and
//! resynchronises (releases every key it believes held), because a dropped release would leave a key down for good.

/// Where an event came from. Only `Hand` (the TCA8418 matrix) counts for hand-only consumers (factory-reset combo,
/// developer-mode taps, DANGER confirms): `Injected` keys never satisfy them (`is_hand`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Hand,
    /// Remote or injected (a console command, a test): reaches the focused app like a key, never a hand-only consumer.
    Injected,
}

impl Origin {
    pub const fn is_hand(self) -> bool {
        matches!(self, Origin::Hand)
    }
}

/// One key edge as the chip reported it: the matrix code 1..=80 (the chip's numbering, row * 10 + column + 1), not a
/// keymap value. Mapping to key names belongs to #633.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u8,
    pub pressed: bool,
    pub origin: Origin,
    /// Milliseconds since boot when the driver read it (not when it was pressed: up to one poll period later).
    pub t_ms: u32,
}

/// Whether a retry is still being held off: `backoff` is set on a failure (with `retry_at` = failure time + the delay) and
/// cleared on success. Explicit, so a clock past 2^31 ms with no failure never reads as backing off; the time check is a
/// signed difference, wrap-safe for delays under 2^31 ms.
pub const fn backing_off(backoff: bool, retry_at: u32, now_ms: u32) -> bool {
    backoff && (retry_at.wrapping_sub(now_ms) as i32) > 0
}

/// A touch edge. RESERVED (#629): the carrier has no touch controller; the variant exists so #633's consumers match on
/// it from the start and a later part adds a producer, not a new queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchEvent {
    pub x: u16,
    pub y: u16,
    pub pressed: bool,
    pub t_ms: u32,
}

/// What the queue carries: raw input before any keymap, focus or origin policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Raw {
    Key(KeyEvent),
    /// Never produced today (see `TouchEvent`).
    Touch(TouchEvent),
}

pub struct Queue<const N: usize> {
    buf: [Option<Raw>; N],
    head: usize,
    len: usize,
    dropped: u32,
    overflowed: bool,
}

impl<const N: usize> Queue<N> {
    pub const fn new() -> Self {
        Self { buf: [None; N], head: 0, len: 0, dropped: 0, overflowed: false }
    }
    pub const fn len(&self) -> usize {
        self.len
    }
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Events lost since boot.
    pub const fn dropped(&self) -> u32 {
        self.dropped
    }
    pub fn push(&mut self, e: KeyEvent) {
        self.push_raw(Raw::Key(e));
    }
    pub fn push_raw(&mut self, e: Raw) {
        if self.len == N {
            self.dropped = self.dropped.saturating_add(1);
            self.overflowed = true;
            return;
        }
        self.buf[(self.head + self.len) % N] = Some(e);
        self.len += 1;
    }
    pub fn pop(&mut self) -> Option<Raw> {
        if self.len == 0 {
            return None;
        }
        let e = self.buf[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        e
    }
    /// The producer knows events were lost outside the queue (the chip's own FIFO overflowed).
    pub fn flag_overflow(&mut self) {
        self.overflowed = true;
    }
    /// Empty the queue: events from before a stop must not be fed after a restart. The loss count stays.
    pub fn clear(&mut self) {
        self.buf = [None; N];
        self.head = 0;
        self.len = 0;
        self.overflowed = false;
    }
    /// True once after events were dropped: the consumer's key state is suspect.
    pub fn take_overflow(&mut self) -> bool {
        core::mem::take(&mut self.overflowed)
    }
}

impl<const N: usize> Default for Queue<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(r: Option<Raw>) -> u8 {
        match r {
            Some(Raw::Key(k)) => k.code,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_backoff_never_reads_as_active_without_a_failure_and_survives_the_clock_wrap() {
        for now in [0, 1000, u32::MAX / 2, u32::MAX / 2 + 1, u32::MAX - 5, u32::MAX] {
            assert!(!backing_off(false, 0, now), "no failure at {now}");
        }
        let fail = u32::MAX - 100;
        let retry = fail.wrapping_add(1000);
        assert!(backing_off(true, retry, fail));
        assert!(backing_off(true, retry, u32::MAX));
        assert!(backing_off(true, retry, 5));
        assert!(!backing_off(true, retry, retry));
        assert!(!backing_off(true, retry, retry.wrapping_add(10)));
    }

    #[test]
    fn clear_empties_the_queue_and_the_overflow_flag_but_keeps_the_count() {
        let mut q = Queue::<2>::new();
        (1..=3).for_each(|c| q.push(ev(c)));
        q.clear();
        assert_eq!((q.pop(), q.take_overflow(), q.dropped()), (None, false, 1));
        q.push(ev(9));
        assert_eq!(code(q.pop()), 9);
    }

    #[test]
    fn a_touch_event_passes_through_untouched() {
        let mut q = Queue::<2>::new();
        let e = TouchEvent { x: 3, y: 4, pressed: true, t_ms: 9 };
        q.push_raw(Raw::Touch(e));
        assert_eq!(q.pop(), Some(Raw::Touch(e)));
    }

    fn ev(code: u8) -> KeyEvent {
        KeyEvent { code, pressed: true, origin: Origin::Hand, t_ms: code as u32 }
    }

    #[test]
    fn first_in_first_out() {
        let mut q = Queue::<4>::new();
        (1..=3).for_each(|c| q.push(ev(c)));
        assert_eq!([code(q.pop()), code(q.pop()), code(q.pop())], [1, 2, 3]);
        assert!(q.pop().is_none() && q.is_empty());
    }

    #[test]
    fn overflow_drops_the_newest_counts_and_flags_once() {
        let mut q = Queue::<2>::new();
        (1..=5).for_each(|c| q.push(ev(c)));
        assert_eq!((q.len(), q.dropped()), (2, 3));
        assert_eq!(code(q.pop()), 1, "the oldest events survive");
        assert!(q.take_overflow());
        assert!(!q.take_overflow());
    }

    #[test]
    fn wraps_around_the_buffer() {
        let mut q = Queue::<3>::new();
        for c in 1..=20u8 {
            q.push(ev(c));
            assert_eq!(code(q.pop()), c);
        }
        assert_eq!(q.dropped(), 0);
    }
}
