//! The raise the clock screensaver asks of the compositor (#948), kept apart from the one hold-Esc and the pocket lock
//! ask, so that taking it back on a key cannot swallow theirs. One word the kernel's resident code and cold code share.
use core::sync::atomic::{AtomicU32, Ordering::*};

/// Asked for, and gfx has not taken it.
const PENDING: u32 = 1;
/// gfx took it and the shell has not asked about the screensaver since.
const UNSEEN: u32 = 2;

#[derive(Debug, Default)]
pub struct SaverRaise(AtomicU32);

impl SaverRaise {
    pub const fn new() -> Self {
        SaverRaise(AtomicU32::new(0))
    }

    pub fn request(&self) {
        self.0.fetch_or(PENDING, Release);
    }

    /// A key ended the clock: a raise still waiting would reach the shell with nothing to show and look like hold-Esc.
    pub fn cancel(&self) {
        self.0.fetch_and(!PENDING, Release);
    }

    /// gfx asks for a raise that is due.
    pub fn take(&self) -> bool {
        let due = self.0.fetch_and(!PENDING, AcqRel) & PENDING != 0;
        if due {
            self.0.fetch_or(UNSEEN, Release);
        }
        due
    }

    /// Whether the shell was raised for a clock it has not heard of, once. Only the shell's question uses it up: any
    /// other app may ask about the screen too.
    pub fn unseen(&self, shell: bool) -> bool {
        shell && self.0.fetch_and(!UNSEEN, AcqRel) & UNSEEN != 0
    }

    /// The compositor went: nothing is owed to its next life.
    pub fn clear(&self) {
        self.0.store(0, Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raise_taken_back_before_gfx_asked_is_not_made() {
        let r = SaverRaise::new();
        r.request();
        r.cancel();
        assert!(!r.take() && !r.unseen(true));
    }

    #[test]
    fn a_raise_gfx_took_is_told_to_the_shell_once_whoever_else_asks() {
        let r = SaverRaise::new();
        r.request();
        assert!(r.take());
        assert!(!r.take(), "one raise");
        r.cancel();
        assert!(!r.unseen(false), "an app's question");
        assert!(r.unseen(true), "the key came late: the shell still hears why it was raised");
        assert!(!r.unseen(true));
    }

    #[test]
    fn a_compositor_that_ended_is_owed_nothing() {
        let r = SaverRaise::new();
        r.request();
        r.take();
        r.request();
        r.clear();
        assert!(!r.take() && !r.unseen(true));
    }
}
