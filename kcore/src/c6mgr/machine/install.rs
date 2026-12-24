//! The full-image install (#734, #640): a C6 image from a source (SD, a USB upload, the future updater) streamed into
//! the C6 slot the selector does not name, while the C6's own pair is at rest. Below every transport: the kernel turns
//! its source into the bytes `Action::Stream` sends, and the manager decides only what is written where and when.
//!
//! The rules:
//! - Only from rest (`Phase::Running`), only into the other slot than the booted P4 slot's (the slot the working pair
//!   does not use), and only an image that is exactly the manifest of the P4 slot it pairs with (`Target`; the caller
//!   checked the source against it before asking, `plan::matches`).
//! - Never the stage (one copy, the working pair boots through it) and never the selector: the C6's stage keeps
//!   booting the working slot whatever this writes. The paired P4 slot's trial boot moves the selector there, and only
//!   after its own ROM check found the slot's MD5 right (`on_md5_kernel`); a rollback moves it back the same way.
//! - Not while the P4 boots on trial or the pair's GOOD record is still due (review-734 M4): then the other slot is
//!   the C6 half of the last GOOD pair, the rollback's, and a torn write there would leave the rollback radio-less.
//! - Not after a check that ended unchecked (review-734 M3), and in the session the ROM reads the selector first: an
//!   install never writes the slot the selector names, nor any slot when the selector cannot be read.
//! - So a cut, refused or failed install leaves nothing to repair: no install record is set, the release rule is not
//!   touched (`erased` and `verified` speak for the booted slot), and the C6 is released onto the working pair.
//! - One ROM entry; a refused one is tried once more at the ROM's own rate. The write is not retried: a stream may not
//!   be read again, the source starts over.
//!
//! The stage (owner 2026-12-11, decision A): one copy at C6 flash 0 boots both pairs. When the C6's is not the new
//! pair's (c6rec's included: the boot check accepts it for any pair, the install brings the pair's own), the install
//! rewrites it after the kernel, under the install record, header last
//! (`c6rom::stage_writes`), then checks it whole and the working slot's kernel. Only within the working pair's link
//! major: a stage is taken to boot every kernel of its major. **Limit:** a link-major change is not installable by this
//! path yet (`stage_major`, refused before any erase).
//!
//! The repair (#734 recovery without SD, then the full image back): when the C6 runs the recovery image (`c6rec`) in
//! the working pair's own slot, `install` of exactly that pair's image writes that slot. It is then a session like the
//! boot's: the install record is set before anything is erased and counts against the bounds, the selector must name
//! the slot, and the release rule holds: verified, the record is cleared and the C6 released onto the full image;
//! failed after the erase, the C6 is held in its ROM loader and the next boot's check reinstalls c6rec; failed before
//! it, the record is cleared and the C6 runs c6rec again.
use super::{record, Action, Event, Install, Manager, Phase, Record, Up, Via, KERNEL, SEL, STAGE};
use crate::c6mgr::plan::Target;
use crate::c6mgr::{FAST_BAUD, ROM_BAUD, SESSIONS_PER_FW, SESSIONS_TOTAL, TRIES_PER_BOOT};

impl Manager {
    /// Begin writing `t`'s kernel into its C6 slot (#734): the first action, or why not now (`busy` while the manager
    /// is not at rest, `no_target` without a pair of its own, `active_slot` for the working pair's slot unless the C6
    /// runs c6rec there, `not_paired` for another image than the pair's in that case, `exhausted` past the bounds,
    /// `unchecked` when the boot check never established the C6's image, `p4_trial` while the P4's pair is on trial).
    pub fn install(&mut self, t: Target) -> Result<Action, &'static str> {
        self.may_install(t.slot)?;
        let Some(own) = self.target else { return Err("no_target") };
        let repair = t.slot == own.slot;
        if repair && t != own {
            return Err("not_paired");
        }
        self.up = Some((t, 1));
        (self.up_repair, self.up_erased) = (repair, false);
        (self.diag.up, self.diag.up_slot, self.diag.up_fw, self.diag.up_reason) = (Up::Writing, t.slot, t.fw_id, None);
        if repair {
            self.auto_begins();
            return self.up_record(t);
        }
        self.diag.link_up = false;
        Ok(self.up_rom(FAST_BAUD))
    }

    /// The C6 slot an install would write now, or why none may begin (`may_install`): one rule for the updater, which
    /// asks before it erases its own slot, and for the install itself. An update brings a new pair, so it always takes
    /// the other slot, also while the C6 runs c6rec: that one stays in the working slot as the way back (#988).
    /// Without an update c6rec is replaced first, by the working pair's own image in its own slot (the repair).
    pub fn install_slot(&self, update: bool) -> Result<u8, &'static str> {
        let own = self.target.ok_or("no_target")?.slot;
        let slot = if self.diag.rescue && !update { own } else { 1 - own };
        self.may_install(slot).map(|()| slot)
    }

    /// `install_slot` for an update whose signed manifest names link major `major` (#989). An install of another major
    /// than the working pair's is refused only once the C6 is in its ROM loader (`stage_major`), so the updater asks here
    /// before it erases anything.
    pub fn update_slot(&self, major: u16) -> Result<u8, &'static str> {
        let slot = self.install_slot(true)?;
        if self.target.is_some_and(|own| u16::from(own.link_major) != major) {
            return Err("link_major");
        }
        Ok(slot)
    }

    /// Whether an install into C6 slot `slot` may begin now (`install`'s refusals but the image's own): a source
    /// asks before it fetches anything.
    #[inline(never)] // one copy for its five callers (the cold-code budget, #938)
    pub fn may_install(&self, slot: u8) -> Result<(), &'static str> {
        if self.phase != Phase::Running {
            return Err("busy");
        }
        let Some(own) = self.target else { return Err("no_target") };
        let repair = slot == own.slot;
        if repair && !self.diag.rescue {
            return Err("active_slot");
        }
        if self.diag.via == Via::Unchecked {
            return Err("unchecked");
        }
        if !repair && (self.p4_trial || self.diag.good_due) {
            return Err("p4_trial");
        }
        Ok(())
    }

    /// The repair's install record, before anything is erased, counted as the boot's sessions are.
    fn up_record(&mut self, t: Target) -> Result<Action, &'static str> {
        let (used, total) = match self.rec {
            Some((_, r)) if r.installing() => (if r.fw_id == t.fw_id { r.sessions } else { 0 }, r.total),
            _ => (0, 0),
        };
        if used >= SESSIONS_PER_FW || total >= SESSIONS_TOTAL {
            self.up = None;
            self.diag.up = Up::None;
            return Err("exhausted");
        }
        let good_pending = self.rec.is_some_and(|(_, r)| r.good_pending);
        // the card repair counts its try before anything is erased, so that a cut counts too (#938)
        if self.auto_running() {
            let tries = self.card.filter(|&(fw, _)| fw == t.fw_id).map_or(0, |(_, n)| n);
            self.card = Some((t.fw_id, tries.saturating_add(1)));
        }
        let record = self.record(Install::Installing, t.fw_id, (used + 1, total + 1), good_pending);
        self.diag.link_up = false;
        Ok(self.put(Phase::UpRecord, record))
    }

    pub(super) fn on_up_record(&mut self, ok: bool) -> Action {
        let Action::WriteRecord { sector, record } = self.pending else { return self.up_end(Err("record")) };
        if !ok {
            // nothing erased: the C6 goes back to c6rec as it was, and the try counted for this attempt goes too
            self.card_untry();
            self.up_repair = false;
            return self.up_end(Err("record"));
        }
        self.rec = Some((sector, record));
        self.diag.sessions = record.sessions;
        self.up_rom(FAST_BAUD)
    }

    /// The selector as the ROM reads it, in every install: a repair's must name the slot it writes (the release rule
    /// wants it verified); any other install's must be readable and name another slot than the one it writes.
    pub(super) fn on_up_sel(&mut self, r: Result<super::Sel, &'static str>) -> Action {
        let Some((t, _)) = self.up else { return self.up_end(Err("no_install")) };
        let sel = match r {
            Ok(sel) => sel,
            Err(e) => return self.up_end(Err(e)),
        };
        self.sel = sel;
        match (self.up_repair, sel) {
            (true, Some((s, _))) if s == t.slot => {
                self.verified |= SEL;
                self.go(Phase::UpStage, Action::Md5(t.stage))
            }
            (true, _) => self.up_end(Err("not_selected")),
            // it names the working slot (two slots): verified, as the release after a stage write needs it
            (false, Some((s, _))) if s != t.slot => {
                self.verified |= SEL;
                self.go(Phase::UpStage, Action::Md5(t.stage))
            }
            (false, _) => self.up_end(Err("selected")),
        }
    }

    /// The install source gave up (an upload abandoned, an SD window that failed): answers the pending action with
    /// the failure. None when no install is running.
    pub fn install_abort(&mut self, why: &'static str) -> Option<Action> {
        let ev = match self.phase {
            Phase::UpRecord => Event::Record(false),
            Phase::UpRom => Event::Rom(Err(why)),
            Phase::UpSel => Event::Selector(Err(why)),
            Phase::UpStage => Event::Md5(Err(why)),
            Phase::UpWrite | Phase::UpStageWrite => Event::Done(Err(why)),
            Phase::UpStageMd5 | Phase::UpOwnMd5 => Event::Md5(Err(why)),
            Phase::UpStageRecord | Phase::UpStageClear => Event::Record(false),
            _ => return None,
        };
        self.up = self.up.map(|(t, _)| (t, TRIES_PER_BOOT));
        Some(self.next(ev))
    }

    /// The install's image while one runs (the kernel's stream source reads its kernel part).
    pub fn installing(&self) -> Option<&Target> {
        match self.phase {
            Phase::UpRecord
            | Phase::UpRom
            | Phase::UpSel
            | Phase::UpStage
            | Phase::UpWrite
            | Phase::UpStageRecord
            | Phase::UpStageWrite
            | Phase::UpStageMd5
            | Phase::UpOwnMd5
            | Phase::UpStageClear => self.up.as_ref().map(|(t, _)| t),
            _ => None,
        }
    }

    fn up_rom(&mut self, baud: u32) -> Action {
        self.diag.rom_entries = self.diag.rom_entries.saturating_add(1);
        self.go(Phase::UpRom, Action::Rom { reset: true, baud })
    }

    pub(super) fn on_up_rom(&mut self, r: Result<(), &'static str>) -> Action {
        let Some((t, tries)) = self.up else { return self.up_end(Err("no_install")) };
        match r {
            Ok(()) => self.go(Phase::UpSel, Action::ReadSelector),
            Err(_) if tries < TRIES_PER_BOOT => {
                self.up = Some((t, tries + 1));
                self.up_rom(ROM_BAUD)
            }
            Err(e) => self.up_end(Err(e)),
        }
    }

    /// The stage on the C6 must be the new pair's (its manifest's MD5), or it is rewritten after the kernel: also when
    /// it is c6rec's, which the boot check accepts for any pair but which is not what the new image brought. A stage of
    /// another link major than the working pair's is refused before any erase (decision A).
    pub(super) fn on_up_stage(&mut self, r: Result<[u8; 16], &'static str>) -> Action {
        let Some((t, _)) = self.up else { return self.up_end(Err("no_install")) };
        let m = match r {
            Ok(m) => m,
            Err(e) => return self.up_end(Err(e)),
        };
        if m == t.stage.md5 {
            return self.up_stream(t, false);
        }
        if self.target.is_some_and(|own| own.link_major != t.link_major) {
            return self.up_end(Err("stage_major"));
        }
        self.up_stream(t, true)
    }

    fn up_stream(&mut self, t: Target, stage: bool) -> Action {
        self.up_stage = stage;
        if self.up_repair {
            // from here the working slot is erased: only a verified write releases the C6 again
            (self.erased, self.up_erased) = (true, true);
            self.verified = if stage { self.verified & !KERNEL & !STAGE } else { (self.verified | STAGE) & !KERNEL };
        }
        self.go(Phase::UpWrite, Action::Stream(t.kernel))
    }

    pub(super) fn on_up_write(&mut self, r: Result<(), &'static str>) -> Action {
        let Some((t, _)) = self.up else { return self.up_end(Err("no_install")) };
        if r.is_err() || !self.up_stage {
            return self.up_end(r);
        }
        if self.up_repair {
            self.verified |= KERNEL;
        }
        match self.stage_record(t) {
            Ok(record) => self.put(Phase::UpStageRecord, record),
            Err(e) => self.up_end(Err(e)),
        }
    }

    /// The install record before the stage is touched: set (a cut is the next boot's), counted as a session (a
    /// repair's record counts it already, review-734 L1), and naming the stage about to be written, so that a cut
    /// after the write but before the clear still has it accepted (review-734 M1).
    fn stage_record(&self, t: Target) -> Result<Record, &'static str> {
        let stage = Some(record::Stage { len: t.stage.len, md5: t.stage.md5, link_major: t.link_major });
        let good_pending = self.rec.is_some_and(|(_, r)| r.good_pending);
        let (sessions, total) = match self.rec {
            Some((_, r)) if self.up_repair && r.installing() => (r.sessions, r.total),
            Some((_, r)) if r.installing() => (if r.fw_id == t.fw_id { r.sessions } else { 0 } + 1, r.total + 1),
            _ => (1, 1),
        };
        if sessions > SESSIONS_PER_FW || total > SESSIONS_TOTAL {
            return Err("exhausted");
        }
        Ok(Record { stage, ..self.record(Install::Installing, t.fw_id, (sessions, total), good_pending) })
    }

    pub(super) fn on_up_stage_record(&mut self, ok: bool) -> Action {
        let (Some((t, _)), Action::WriteRecord { sector, record }) = (self.up, self.pending) else {
            return self.up_end(Err("record"));
        };
        if !ok {
            // the stage untouched: the kernel is in its slot, the stage stays the old one
            return self.up_end(Err("record"));
        }
        self.rec = Some((sector, record));
        self.up_stage_write(t)
    }

    fn up_stage_write(&mut self, t: Target) -> Action {
        (self.erased, self.up_erased) = (true, true);
        self.verified &= !STAGE;
        self.go(Phase::UpStageWrite, Action::WriteStage { part: t.stage, rescue: false })
    }

    pub(super) fn on_up_stage_write(&mut self, r: Result<(), &'static str>) -> Action {
        let Some((t, _)) = self.up else { return self.up_end(Err("no_install")) };
        match r {
            Ok(()) => self.go(Phase::UpStageMd5, Action::Md5(t.stage)),
            Err(e) => self.up_end(Err(e)),
        }
    }

    /// The whole stage against the manifest, then the record cleared (a repair clears it in its own end).
    pub(super) fn on_up_stage_md5(&mut self, r: Result<[u8; 16], &'static str>) -> Action {
        let Some((t, _)) = self.up else { return self.up_end(Err("no_install")) };
        match r {
            Ok(m) if m == t.stage.md5 => {}
            Ok(_) => return self.up_end(Err("stage_md5")),
            Err(e) => return self.up_end(Err(e)),
        }
        (self.verified, self.up_stage) = (self.verified | STAGE, false);
        // the record in force names this stage, whatever the boot check's session wrote before it (`rec_stage`)
        self.forget_stage = false;
        self.diag.written = self.diag.written.saturating_add(1);
        if self.up_repair {
            self.up_erased = false;
            return self.up_end(Ok(()));
        }
        // the release rule after a stage write: the working slot's image checked too (stage, slot, selector)
        let Some(own) = self.target else { return self.up_end(Err("no_target")) };
        let part = match self.rescue {
            Some(r) if self.diag.rescue => r.kernel,
            _ => own.kernel,
        };
        self.go(Phase::UpOwnMd5, Action::Md5(part))
    }

    pub(super) fn on_up_own_md5(&mut self, r: Result<[u8; 16], &'static str>) -> Action {
        let Some(own) = self.target else { return self.up_end(Err("no_target")) };
        let want = match self.rescue {
            Some(r) if self.diag.rescue => r.kernel.md5,
            _ => own.kernel.md5,
        };
        match r {
            Ok(m) if m == want => {}
            Ok(_) => return self.up_end(Err("kernel_md5")),
            Err(e) => return self.up_end(Err(e)),
        }
        (self.verified, self.up_erased) = (self.verified | KERNEL, false);
        let record = self.record(Install::Clean, own.fw_id, (0, 0), self.diag.good_due);
        self.put(Phase::UpStageClear, record)
    }

    /// A clear that did not take leaves the record set: the next boot checks everything in the ROM and clears it.
    pub(super) fn on_up_stage_clear(&mut self, ok: bool) -> Action {
        match (ok, self.pending) {
            (true, Action::WriteRecord { sector, record }) => self.rec = Some((sector, record)),
            _ => self.diag.reason = Some("record_clear"),
        }
        self.up_end(Ok(()))
    }

    /// The install is over: reported, and the C6 released onto the pair it was running (nothing it boots was
    /// touched), then asked who it is.
    pub(super) fn up_end(&mut self, r: Result<(), &'static str>) -> Action {
        self.up = None;
        let repair = core::mem::take(&mut self.up_repair);
        match r {
            Ok(()) => {
                self.diag.up = Up::Done;
                self.diag.installs_ok = self.diag.installs_ok.saturating_add(1);
            }
            Err(e) => {
                (self.diag.up, self.diag.up_reason) = (Up::Failed, Some(e));
                self.diag.installs_failed = self.diag.installs_failed.saturating_add(1);
            }
        }
        let erased = core::mem::take(&mut self.up_erased);
        self.up_stage = false;
        // the card marker (#938): a verified repair of its fw_id drops it; the card's own repair that ended before its
        // erase takes its try back (nothing on the C6 changed)
        if repair && r.is_ok() && self.target.is_some_and(|t| self.card.is_some_and(|(fw, _)| fw == t.fw_id)) {
            self.card = None;
        } else if repair && !erased {
            self.card_untry();
        }
        match (repair, r) {
            // the full image is back in the working slot: the record cleared, then the release rule's confirm
            (true, Ok(())) => {
                self.verified |= KERNEL | STAGE;
                (self.rescue_in_slot, self.diag.written) = (false, self.diag.written.saturating_add(1));
                self.clear()
            }
            // a repair that erased the slot: held (the rule); the next boot's check puts c6rec back. Its own erase, not
            // the boot's: c6rec may have been written this very boot (`erased` is boot-wide)
            (_, Err(e)) if erased => self.refused(e),
            // before the erase: the record cleared again and the C6 back on c6rec
            (true, Err(_)) => self.clear(),
            (false, _) => self.go(Phase::UpRelease, Action::Release),
        }
    }

    /// Take back the try `up_record` counted: this attempt of the card's ended with nothing erased.
    fn card_untry(&mut self) {
        let Some(t) = self.target.filter(|_| self.auto_running()) else { return };
        if let Some((fw, n)) = self.card.filter(|&(fw, _)| fw == t.fw_id) {
            self.card = (n > 1).then(|| (fw, n - 1));
        }
    }
}
