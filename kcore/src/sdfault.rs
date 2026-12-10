//! The SD fault injector's decisions (#831, bench images only): which probe outcome and which read faults a bench build fakes in
//! the card driver, so the real boot, block service, fs service and health window run over a card that is absent or unresponsive.
//! Pure logic; the kernel's `blkdrv` (cold code, behind the `sd-fault-*` features) applies it and stalls like a real timeout.
//! Never in prod: check.sh keeps the kernel's marker text out of every other image.

/// Which fault the image fakes (one per image).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Card detect reports nothing: every probe ends `Absent`.
    Absent,
    /// The card never answers during init: every probe ends `NotReady` (ACMD41 never completes).
    HangInit,
    /// The card mounts, then stops answering: reads fault after `MOUNT_READS` clean ones.
    HangRead,
}

/// What a faked probe reports instead of the hardware's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeFault {
    Absent,
    NotReady,
}

/// Clean reads let through in `HangRead` before the card stops answering: enough for fs to mount (boot sector, tables, the
/// first directory) and have touched the medium. The bench row sets the expectation; a mount that needs more shows as
/// "mount failed" rather than as a fault after the mount.
pub const MOUNT_READS: u32 = 8;

#[derive(Clone, Copy, Debug)]
pub struct Injector {
    mode: Mode,
    reads: u32,
}

impl Injector {
    pub const fn new(mode: Mode) -> Self {
        Injector { mode, reads: 0 }
    }

    /// The fault a probe step reports, None when the real step runs.
    pub const fn probe(&self) -> Option<ProbeFault> {
        match self.mode {
            Mode::Absent => Some(ProbeFault::Absent),
            Mode::HangInit => Some(ProbeFault::NotReady),
            Mode::HangRead => None,
        }
    }

    /// Whether the read about to run hangs (the caller stalls like a command timeout and fails it). Counts clean reads.
    pub fn read_hangs(&mut self) -> bool {
        if self.mode != Mode::HangRead {
            return false;
        }
        if self.reads < MOUNT_READS {
            self.reads += 1;
            return false;
        }
        true
    }

    /// A new card generation (fs asked for a reset and the card came up again): the mount reads clean again, as a card
    /// that was power-cycled would.
    pub fn card_up(&mut self) {
        self.reads = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_and_hung_init_fake_every_probe_and_never_a_read() {
        let mut a = Injector::new(Mode::Absent);
        assert_eq!(a.probe(), Some(ProbeFault::Absent));
        let mut h = Injector::new(Mode::HangInit);
        assert_eq!(h.probe(), Some(ProbeFault::NotReady));
        assert!(!a.read_hangs() && !h.read_hangs());
    }

    #[test]
    fn a_hung_read_lets_the_mount_through_then_never_answers() {
        let mut i = Injector::new(Mode::HangRead);
        assert_eq!(i.probe(), None, "the card comes up for real");
        for _ in 0..MOUNT_READS {
            assert!(!i.read_hangs());
        }
        assert!(i.read_hangs() && i.read_hangs());
        i.card_up();
        assert!(!i.read_hangs(), "a power-cycled card mounts again");
    }
}
