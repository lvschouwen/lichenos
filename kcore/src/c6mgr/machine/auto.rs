//! The manager's own repair (#938, #984): a C6 that ends up on c6rec although the booted P4 slot names a full image (a
//! first installation, a P4 slot written without its C6 pair, or a C6 slot that lost it) gets that image back without a
//! console word. The kernel reads the bundle from the first source that has it (`RepairSource`: the tail of the booted
//! P4 slot, then two files on the card) and starts the same repair `c6up` does (`install` of the working pair's own
//! target). The bundle must match the manifest inside the verified P4 slot (`plan::matches`) before anything is erased,
//! so no source can offer another image than the P4 slot already names.
//!
//! Each source once per boot. One that is missing or does not match goes on to the next and costs no try; once an
//! install began, its outcome ends the repair for the boot, as does the last source's: the C6 stays on c6rec with the
//! reason on the console, and nothing retries before the next boot. The kernel reads the whole kernel part once and
//! checks it against the manifest before the first erase, so a bundle whose body does not match its header costs a read,
//! never an erase. A repair that fails past its erase anyway is counted in the install record (`Record::card_tries`):
//! whatever failed, later boots try again, `SESSIONS_PER_FW` times in all, then put c6rec back and try no source
//! for that fw_id again until a verified repair (`c6up`) or a boot check that finds the pair's kernel. While the repair
//! is still to come or runs, the P4's GOOD gate waits for it instead of closing on c6rec.
use super::{Manager, Phase};
use crate::c6mgr::plan::Target;
use crate::c6mgr::SESSIONS_PER_FW;

/// Where the pair's bundle may be, in the order the repair tries them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairSource {
    /// The tail of the booted P4 slot (boot-core `layout::SLOT_C6_OFFSET`): the first installation puts it there. Needs
    /// no card and no fs. After an update of the slot it may hold an older bundle.
    Slot,
    /// The system tree on the card (`card_path`).
    System,
    /// The files of the last update, which often stay on the card (`UPDATE_BUNDLE`).
    Update,
}

impl RepairSource {
    /// A file, which the fs service must read: not before it is there and the card is left alone.
    pub fn on_card(self) -> bool {
        self != RepairSource::Slot
    }

    fn next(self) -> Option<RepairSource> {
        match self {
            RepairSource::Slot => Some(RepairSource::System),
            RepairSource::System => Some(RepairSource::Update),
            RepairSource::Update => None,
        }
    }
}

/// The C6 bundle of an update on the card, where the updater looks for it (`coreapps/updater`).
pub const UPDATE_BUNDLE: &str = "/update/c6.bundle";

/// Why the C6 does not run its full image, as a person must be told (`Manager::on_recovery`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Recovery {
    /// On c6rec, with the repair to come or running.
    Repairing = 1,
    /// On c6rec for this boot: no source had the pair's image, or its tries are used up. The next boot looks again. An
    /// update helps in either case: it brings another pair and writes the other slot (`install_slot`, #988).
    Stays = 2,
    /// Only a restart helps: held in its ROM loader after a failed write (the next boot starts over), or on c6rec in a trial
    /// start of the P4, which the gate then never confirms and which no update may follow (the next boot has the old pair).
    Held = 3,
    /// Held, and the boot check's own tries are used up: every boot ends here. A new installation clears the record.
    Spent = 4,
}

/// Where the repair stands this boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Auto {
    /// The kernel has no repair (never armed): the gate closes on c6rec.
    Off,
    /// The next rest on c6rec tries this source.
    Armed(RepairSource),
    /// The kernel reads and checks this source (`auto_repair` gave the target): nothing of the C6 is touched yet.
    Reading(RepairSource),
    /// The source matched and its install began: its end (`auto_over`) is still to come.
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
    /// The kernel can repair this boot (#938): the first rest on c6rec tries the first source.
    pub fn arm_auto(&mut self) {
        if self.auto == Auto::Off {
            self.auto = Auto::Armed(RepairSource::Slot);
        }
    }

    /// The source `auto_repair` would start with now (asking spends nothing): None while not at rest on c6rec, or when
    /// the repair is over.
    pub fn auto_due(&self) -> Option<RepairSource> {
        match self.auto {
            Auto::Armed(from) if self.phase == Phase::Running && self.diag.rescue && self.target.is_some() => {
                Some(from)
            }
            _ => None,
        }
    }

    /// At rest on c6rec with a pair of its own and the repair allowed (`may_install`): the pair's fw_id, whose bundle
    /// the kernel reads from the source `auto_due` named and repairs the working slot with (`install`). None while
    /// nothing is due; Some(Err) once when it will not come this boot (`card_failed`: the repair's tries of this fw_id
    /// are used up; or `may_install`'s refusal).
    pub fn auto_repair(&mut self) -> Option<Result<u32, &'static str>> {
        let from = self.auto_due()?;
        let t = self.target?;
        let why = self.auto_refusal(&t);
        self.auto = if why.is_some() { Auto::Over } else { Auto::Reading(from) };
        Some(why.map_or(Ok(t.fw_id), Err))
    }

    fn auto_refusal(&self, t: &Target) -> Option<&'static str> {
        if self.card_spent(t) {
            return Some("card_failed");
        }
        self.may_install(t.slot).err()
    }

    fn card_spent(&self, t: &Target) -> bool {
        self.card.is_some_and(|(fw, n)| fw == t.fw_id && n >= SESSIONS_PER_FW)
    }

    /// An install of the working pair begins: this repair's when one was reading, and then its source is the last.
    pub(super) fn auto_begins(&mut self) {
        if matches!(self.auto, Auto::Reading(_)) {
            self.auto = Auto::Running;
        }
    }

    pub(super) fn auto_running(&self) -> bool {
        self.auto == Auto::Running
    }

    /// The source `auto_repair` started with is done with, whatever the outcome (the kernel's install end). One that did
    /// not lead to an install is followed by the next; else the repair is over and the gate decides from here.
    pub fn auto_over(&mut self) {
        self.auto = match self.auto {
            Auto::Reading(from) => from.next().map_or(Auto::Over, Auto::Armed),
            Auto::Running => Auto::Over,
            as_it_was => as_it_was,
        };
    }

    /// What to say of a C6 at rest on c6rec or held; None elsewhere.
    pub fn on_recovery(&self) -> Option<Recovery> {
        match self.phase {
            // `begin_session`: past its bounds the next boot ends the same way
            Phase::Held if self.diag.reason.is_some_and(|r| r.starts_with("exhausted")) => Some(Recovery::Spent),
            Phase::Held => Some(Recovery::Held),
            Phase::Running if self.auto_waits() => Some(Recovery::Repairing),
            Phase::Running if self.diag.rescue && self.p4_trial => Some(Recovery::Held),
            Phase::Running if self.diag.rescue => Some(Recovery::Stays),
            _ => None,
        }
    }

    /// The GOOD gate waits: on c6rec with the repair still to come (and allowed) or running.
    pub(super) fn auto_waits(&self) -> bool {
        let allowed = || self.target.is_some_and(|t| self.auto_refusal(&t).is_none());
        self.diag.rescue
            && match self.auto {
                Auto::Reading(_) | Auto::Running => true,
                Auto::Armed(_) => allowed(),
                Auto::Off | Auto::Over => false,
            }
    }
}
