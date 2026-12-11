//! The pause between tries at a peer that may be dead (#794: the C6's card): it doubles with every failure up to a
//! cap and starts over only when the caller saw real progress, so a peer that answers a little and then fails (a card
//! that enumerates but stalls its data) is tried less and less too.

#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    base_us: u64,
    max_doublings: u8,
    fails: u8,
}

impl Backoff {
    pub const fn new(base_us: u64, max_doublings: u8) -> Self {
        Backoff { base_us, max_doublings, fails: 0 }
    }
    /// A try failed: how long to wait before the next.
    pub fn failed(&mut self) -> u64 {
        let pause = self.base_us << self.fails.min(self.max_doublings);
        self.fails = self.fails.saturating_add(1);
        pause
    }
    /// The peer did its job: the next failure starts from the short pause.
    pub fn healthy(&mut self) {
        self.fails = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_doubles_to_the_cap_and_only_progress_resets_it() {
        let mut b = Backoff::new(700, 4);
        let pauses: [u64; 7] = core::array::from_fn(|_| b.failed());
        assert_eq!(pauses, [700, 1400, 2800, 5600, 11200, 11200, 11200]);
        b.healthy();
        assert_eq!(b.failed(), 700);
    }
}
