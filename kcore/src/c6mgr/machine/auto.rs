//! The repair from the card (#938): a C6 that ends up on c6rec although the booted P4 slot names a full image (the P4
//! slot was written without its C6 pair, or the C6 slot lost it) gets that image back without a console word. The P4
//! holds no C6 image, so the kernel reads the bundle from the card (`card_path`, the pair's fw_id in its name) and
//! starts the same repair `c6up` does (`install` of the working pair's own target). The bundle must match the
//! manifest inside the verified P4 slot (`plan::matches`) before anything is erased, so the card can offer only the
//! image the P4 slot already names.
//!
//! Once per boot, whatever the outcome: a missing file, a mismatch or a failed write leaves the C6 on c6rec with the
//! reason on the console, and nothing retries before the next boot. The kernel reads the whole kernel part once and
//! checks it against the manifest before the first erase, so a bundle whose body does not match its header costs a read,
//! never an erase. A repair that fails past its erase anyway is counted in the install record (`Record::card_tries`):
//! whatever failed, later boots try again, `SESSIONS_PER_FW` times in all, then put c6rec back and never try the card
//! for that fw_id again until a verified repair (`c6up`) or a boot check that finds the pair's kernel. While the repair is still to come or runs, the P4's GOOD gate waits for
//! it instead of closing on c6rec.
use super::{Manager, Phase};
use crate::c6mgr::plan::Target;
use crate::c6mgr::SESSIONS_PER_FW;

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

/// The card file holding the bundle for fw_id `fw_id`: `/sys/c6/<fw_id, 8 lower-case hex digits>.c6img`, in the system
/// tree (the LittleFS partition, review-938 M2), which the Files role can never write.
pub fn card_path(fw_id: u32) -> [u8; CARD_PATH_LEN] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut p = *b"/sys/c6/00000000.c6img";
    for (i, b) in p[8..16].iter_mut().enumerate() {
        *b = HEX[(fw_id >> (28 - 4 * i) & 0xF) as usize];
    }
    p
}
/// `card_path`'s length.
pub const CARD_PATH_LEN: usize = 22;

impl Manager {
    /// The kernel can read the pair's bundle from the card this boot (#938): the first rest on c6rec repairs once.
    pub fn arm_auto(&mut self) {
        if self.auto == Auto::Off {
            self.auto = Auto::Armed;
        }
    }

    /// Whether `auto_repair` has something to say now (asking spends nothing).
    pub fn auto_due(&self) -> bool {
        self.auto == Auto::Armed && self.phase == Phase::Running && self.diag.rescue && self.target.is_some()
    }

    /// At rest on c6rec with a pair of its own and the repair allowed (`may_install`): the pair's fw_id, whose bundle
    /// the kernel fetches from the card (`card_path`) and repairs the working slot with (`install`), once per boot. None while not at rest on c6rec;
    /// Some(Err) once when it will not come this boot (`card_failed`: the card's tries of this fw_id are used up; or
    /// `may_install`'s refusal).
    pub fn auto_repair(&mut self) -> Option<Result<u32, &'static str>> {
        if !self.auto_due() {
            return None;
        }
        let t = self.target?;
        let why = self.auto_refusal(&t);
        self.auto = if why.is_some() { Auto::Over } else { Auto::Running };
        Some(why.map_or(Ok(t.fw_id), Err))
    }

    fn auto_refusal(&self, t: &Target) -> Option<&'static str> {
        if self.card.is_some_and(|(fw, n)| fw == t.fw_id && n >= SESSIONS_PER_FW) {
            return Some("card_failed");
        }
        self.may_install(t.slot).err()
    }

    pub(super) fn auto_running(&self) -> bool {
        self.auto == Auto::Running
    }

    /// The card repair ended, whatever the outcome (the kernel's install end): the gate decides from here.
    pub fn auto_over(&mut self) {
        if self.auto == Auto::Running {
            self.auto = Auto::Over;
        }
    }

    /// The GOOD gate waits: on c6rec with the repair still to come (and allowed) or running.
    pub(super) fn auto_waits(&self) -> bool {
        let allowed = || self.target.is_some_and(|t| self.auto_refusal(&t).is_none());
        self.diag.rescue
            && match self.auto {
                Auto::Running => true,
                Auto::Armed => allowed(),
                Auto::Off | Auto::Over => false,
            }
    }
}
