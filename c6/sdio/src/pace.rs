//! How long the radio thread rests between two looks at the station's frames (#986). Pure state, host-tested.
//!
//! A transfer has pauses of a few milliseconds of its own: each side waits for the other's answer. Going back to the slow look at
//! the first empty one costs up to [`IDLE_MS`] in every round trip, so the quick look goes on for [`QUICK_FOR_MS`] after a
//! frame, as the P4's side of the link does.

/// Between two looks while frames move, and while none do.
pub const QUICK_MS: u32 = 1;
pub const IDLE_MS: u32 = 10;
/// How long the quick look outlives the last frame.
pub const QUICK_FOR_MS: u32 = 50;

pub struct Pace {
    /// When the last frame moved (ms, wrapping), while that is less than [`QUICK_FOR_MS`] ago.
    last: Option<u32>,
}

impl Pace {
    pub const fn new() -> Pace {
        Pace { last: None }
    }

    /// The rest after a look at `now_ms` that moved a frame or did not.
    pub fn rest_ms(&mut self, moved: bool, now_ms: u32) -> u32 {
        if moved {
            self.last = Some(now_ms);
        } else if self.last.is_some_and(|t| now_ms.wrapping_sub(t) >= QUICK_FOR_MS) {
            self.last = None;
        }
        if self.last.is_some() { QUICK_MS } else { IDLE_MS }
    }
}

impl Default for Pace {
    fn default() -> Pace {
        Pace::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quick_look_outlives_a_pause_within_a_transfer() {
        let mut p = Pace::new();
        // the clock may wrap in the middle
        let t = u32::MAX - 20;
        assert_eq!(p.rest_ms(false, t), IDLE_MS, "nothing yet");
        assert_eq!(p.rest_ms(true, t), QUICK_MS);
        assert_eq!(p.rest_ms(false, t.wrapping_add(1)), QUICK_MS, "one empty look is no end");
        assert_eq!(p.rest_ms(false, t.wrapping_add(QUICK_FOR_MS - 1)), QUICK_MS);
        assert_eq!(p.rest_ms(true, t.wrapping_add(QUICK_FOR_MS - 1)), QUICK_MS, "a frame starts it again");
        assert_eq!(p.rest_ms(false, t.wrapping_add(QUICK_FOR_MS + 10)), QUICK_MS);
        assert_eq!(p.rest_ms(false, t.wrapping_add(2 * QUICK_FOR_MS - 1)), IDLE_MS, "and it ends");
        // an idle station stays slow however long it lasts, a wrapped clock included
        assert_eq!(p.rest_ms(false, t.wrapping_add(QUICK_FOR_MS - 1)), IDLE_MS);
    }
}
