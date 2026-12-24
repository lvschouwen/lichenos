//! When the radio thread gives up what it is doing (#638). A join and a scan end with an event of the Wi-Fi driver; the
//! radio must not stay on for one that nobody waits for any more, nor for an event that never comes. The thread asks
//! [`stop`] at every look at the running attempt (every 10 ms); on `Some` it drops the attempt and the controller with it.

/// The longest a join may take. On the bench the slowest of 51 took 3.1 s; a failed one is tried again after its backoff.
pub const JOIN_LIMIT_MS: u32 = 10_000;
/// The longest a scan may take. On the bench a scan of all channels took about 2.2 s.
pub const SCAN_LIMIT_MS: u32 = 10_000;
/// How long the driver has to confirm a disconnect. After that the controller is dropped all the same, which stops Wi-Fi.
pub const LEAVE_LIMIT_MS: u32 = 1_000;

/// Why an attempt was given up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    /// A LEAVE waits: the host wants no radio, or it is gone.
    Unwanted,
    /// It took longer than its limit.
    TimeUp,
}

/// Whether an attempt that began at `began` goes on. `leave_waits`: [`crate::engine::Engine::leave_waits`].
pub fn stop(began: u32, now: u32, limit_ms: u32, leave_waits: bool) -> Option<Stop> {
    if leave_waits {
        Some(Stop::Unwanted)
    } else if now.wrapping_sub(began) >= limit_ms {
        Some(Stop::TimeUp)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attempt_ends_at_a_leave_or_at_its_limit() {
        let t0 = u32::MAX - 5;
        assert_eq!(stop(t0, t0, 100, false), None);
        assert_eq!(stop(t0, t0.wrapping_add(99), 100, false), None, "the clock wraps");
        assert_eq!(stop(t0, t0.wrapping_add(100), 100, false), Some(Stop::TimeUp));
        assert_eq!(stop(t0, t0, 100, true), Some(Stop::Unwanted));
    }
}
