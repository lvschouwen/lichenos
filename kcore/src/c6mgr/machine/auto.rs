//! The repair from the card (#938): a C6 that ends up on c6rec although the booted P4 slot names a full image (the P4
//! slot was written without its C6 pair, or the C6 slot lost it) gets that image back without a console word. The P4
//! holds no C6 image, so the kernel reads the bundle from the card (`card_path`, the pair's fw_id in its name) and
//! starts the same repair `c6up` does (`install` of the working pair's own target). The bundle must match the
//! manifest inside the verified P4 slot (`plan::matches`) before anything is erased, so the card can offer only the
//! image the P4 slot already names.
//!
//! Once per boot, whatever the outcome: a missing file, a mismatch or a failed write leaves the C6 on c6rec with the
//! reason on the console, and nothing retries before the next boot (where a mismatch costs one header read and no
//! erase; the install record's session bounds hold across boots as for any repair). While the repair is still to come
//! or runs, the P4's GOOD gate waits for it instead of closing on c6rec.
use super::{Manager, Phase};
use crate::c6mgr::plan::Target;

/// Where the repair stands this boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Auto {
    /// The kernel cannot read the card (no fs in this image): no repair, the gate closes on c6rec as before.
    Off,
    /// The kernel can: the first rest on c6rec starts one.
    Armed,
    /// Started (`auto_repair` gave the target): its end (`auto_over`) is still to come.
    Running,
    /// Done this boot, or never possible.
    Over,
}

/// The card file holding the bundle for fw_id `fw_id`: `/c6/<fw_id, 8 lower-case hex digits>.c6img`.
pub fn card_path(fw_id: u32) -> [u8; CARD_PATH_LEN] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut p = *b"/c6/00000000.c6img";
    for (i, b) in p[4..12].iter_mut().enumerate() {
        *b = HEX[(fw_id >> (28 - 4 * i) & 0xF) as usize];
    }
    p
}
/// `card_path`'s length.
pub const CARD_PATH_LEN: usize = 18;

impl Manager {
    /// The kernel can read the pair's bundle from the card this boot (#938): the first rest on c6rec repairs once.
    pub fn arm_auto(&mut self) {
        if self.auto == Auto::Off {
            self.auto = Auto::Armed;
        }
    }

    /// At rest on c6rec with a pair of its own and the repair allowed (`may_install`): the target to fetch from the
    /// card (`card_path(t.fw_id)`) and repair with (`install`), once per boot. None otherwise; a repair that is not
    /// allowed now never comes this boot.
    pub fn auto_repair(&mut self) -> Option<Target> {
        if self.auto != Auto::Armed || self.phase != Phase::Running || !self.diag.rescue {
            return None;
        }
        let t = self.target?;
        if self.may_install(t.slot).is_err() {
            self.auto = Auto::Over;
            return None;
        }
        self.auto = Auto::Running;
        Some(t)
    }

    /// The card repair ended, whatever the outcome (the kernel's install end): the gate decides from here.
    pub fn auto_over(&mut self) {
        if self.auto == Auto::Running {
            self.auto = Auto::Over;
        }
    }

    /// The GOOD gate waits: on c6rec with the repair still to come (and allowed) or running.
    pub(super) fn auto_waits(&self) -> bool {
        let allowed = || self.target.is_some_and(|t| self.may_install(t.slot).is_ok());
        self.diag.rescue
            && match self.auto {
                Auto::Running => true,
                Auto::Armed => allowed(),
                Auto::Off | Auto::Over => false,
            }
    }
}
