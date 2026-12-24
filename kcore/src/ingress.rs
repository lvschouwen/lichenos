//! The storage job slot (#836, #640): one thing the kernel wants fs to do, and the data that goes with it. The kernel
//! is not an IPC client of a U-mode service, so fs asks (`svc::blk` JOB) and this is what it gets. Pure logic.
//!
//! Data ingress is transport independent: a source (the dev console today; a network or the updater later) streams into
//! the staging memory the kernel lends (`begin_put`, `push`), and only data whose SHA-256 matches what the source
//! announced becomes a job (`commit`). fs then pulls it (`take`, `read`) and says how it went (`done`).
//!
//! The other direction (#634): a `Load` job asks fs for an app image, which fs writes into the same staging memory
//! (`write`). A finished load keeps the slot until the kernel has taken the image out (`release`).
//!
//! Windows (#734): a `Window` job asks fs for one piece of a file larger than the staging memory (a C6 image from SD),
//! and a window upload is a source's piece of such a file for the kernel itself (a C6 image over USB), digest-checked
//! as a Put is. Either ends held (`window`) until the kernel has used it, never as a `Load`: what `held` reports is
//! an app image to start.
//!
//! One job at a time. A job fs has taken is its own until `done` or until that fs life ends (`consumer_gone`).
//!
//! The held card (#951): an install that reads a file from the card window by window leaves the slot idle between two
//! windows. While it holds the card (`hold_card`), no job that changes the card opens, so the file stays the one it
//! checked. It takes the card only after the slot has been quiet (`settled`): a file uploaded in pieces leaves the slot
//! idle between them too. Only writes restart that wait. The hold covers
//! jobs alone, not what an app asks fs for. No app can change `/sys` (`server::CoreRoles`), but Files can delete
//! `/update/c6.bundle` while the C6 is repaired from it (#984): that costs the repair one try, and the C6 stays held until
//! the next start. fs does not know of the hold, so it cannot refuse.
//!
//! The erased card (#836): fs formats a card for Settings on its own, not as a job, so it asks first (`claim_erase`). It
//! gets the card only when the slot is free and nobody holds it; until `erase_done` no job that changes the card opens
//! and no install may take it.
use lichen_abi::err;
use lichen_abi::svc::blk::{Job, JOB_DATA_MAX, JOB_PATH_MAX, JOB_WINDOW};

/// Why the source's request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A job is waiting or running, or an upload is open.
    Busy,
    /// No upload is open for these data.
    Order,
    /// The upload is empty or larger than the staging memory.
    Size,
    /// More data than announced, or fewer at the commit.
    Length,
    /// The staged data does not hash to what the source announced: dropped.
    Digest,
    /// The path is empty or too long.
    Path,
}

impl Refusal {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Order => "order",
            Self::Size => "size",
            Self::Length => "length",
            Self::Digest => "digest",
            Self::Path => "path",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Receiving,
    Pending,
    /// A committed upload the kernel has yet to judge (#640: a signed package): fs cannot take it until `retarget`
    /// sends it on or `abort` drops it.
    Checking,
    Taken,
    /// A finished `Load`: the image is in the staging memory until `release`.
    Held,
}

/// How long the card must have been left unwritten before an install of the kernel's own may hold the card (`settled`): a
/// source sends the next piece of its upload within milliseconds of the reply to the last.
pub const SETTLE_US: u64 = 5_000_000;

pub struct Ingress {
    phase: Phase,
    job: Job,
    /// The job's argument; for a Put the announced length.
    arg: u32,
    /// Bytes staged so far.
    got: u32,
    /// The announced length of an upload: a Put's is `arg`, a window upload's (whose `arg` is its offset) is here.
    got_max: u32,
    path: [u8; JOB_PATH_MAX],
    path_len: u8,
    /// The current or last job is a `Load` of an app's record (#640), not of an image: never `held` as one.
    record: bool,
    /// The upload in progress waits for the kernel's check after its commit (`begin_put_checked`).
    check: bool,
    /// The job is one of the kernel's own steps (an install's put, a removal's remove): `abort` leaves it, like a load.
    step: bool,
    /// An install reads from the card: no job that changes it may open (`hold_card`).
    card_held: bool,
    /// fs is formatting the card (`claim_erase`).
    erasing: bool,
    /// A job that changes the card opened since `settled` was last asked: it may be over again by then.
    wrote: bool,
    /// When `settled` last saw the card being written.
    used_us: Option<u64>,
}

/// Whether `job` can change what is on the card (a job not named here does).
const fn writes(job: Job) -> bool {
    !matches!(job, Job::Load | Job::Window | Job::Sum | Job::Check)
}

impl Ingress {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            job: Job::None,
            arg: 0,
            got: 0,
            got_max: 0,
            path: [0; JOB_PATH_MAX],
            path_len: 0,
            record: false,
            check: false,
            step: false,
            card_held: false,
            erasing: false,
            wrote: false,
            used_us: None,
        }
    }

    fn open(&mut self, job: Job, arg: u32, path: &str, phase: Phase) -> Result<(), Refusal> {
        // a window upload is data for the kernel, not for the card
        if self.phase != Phase::Idle || (self.card_held() && writes(job)) {
            return Err(Refusal::Busy);
        }
        let slot = self.path.get_mut(..path.len()).ok_or(Refusal::Path)?;
        slot.copy_from_slice(path.as_bytes());
        self.path_len = path.len() as u8;
        (self.job, self.arg, self.got, self.got_max, self.phase) = (job, arg, 0, arg, phase);
        (self.record, self.check, self.step) = (false, false, false);
        self.wrote |= writes(job);
        Ok(())
    }

    /// An install begins to read from the card: `Busy` while a job that changes it is open in any phase, and while an app
    /// install reads or holds a record or package (a trust question): its writes are still to come.
    pub fn hold_card(&mut self) -> Result<(), Refusal> {
        if self.erasing || (self.phase != Phase::Idle && (writes(self.job) || self.record)) {
            return Err(Refusal::Busy);
        }
        self.card_held = true;
        Ok(())
    }

    /// The install is over.
    pub fn release_card(&mut self) {
        self.card_held = false;
    }

    /// Whether an install reads the card or fs is erasing it: nothing else may change it.
    pub fn card_held(&self) -> bool {
        self.card_held || self.erasing
    }

    /// fs is about to format the card: `Busy` while any job is open (a read, a question and a pending write included) or
    /// an install holds the card.
    pub fn claim_erase(&mut self) -> Result<(), Refusal> {
        if self.phase != Phase::Idle || self.card_held {
            return Err(Refusal::Busy);
        }
        self.erasing = true;
        Ok(())
    }

    /// The format is over (or fs is gone).
    pub fn erase_done(&mut self) {
        self.erasing = false;
    }

    /// Whether the slot is free and no job has written the card for `SETTLE_US` (asked on every pass by an install
    /// that waits to start; a card never written counts). A window is an install's own and does not count. Not while fs
    /// erases the card: an install started now would spend its try on `hold_card`'s refusal.
    pub fn settled(&mut self, now_us: u64) -> bool {
        if self.erasing {
            return false;
        }
        let taken = self.phase != Phase::Idle && self.job != Job::Window;
        if core::mem::take(&mut self.wrote) || (taken && writes(self.job)) {
            self.used_us = Some(now_us);
            return false;
        }
        !taken && self.used_us.is_none_or(|at| now_us.saturating_sub(at) >= SETTLE_US)
    }

    /// A job of the kernel's own multi-step work (a removal): like `request`, but `abort` leaves it.
    pub fn request_step(&mut self, job: Job, path: &str) -> Result<(), Refusal> {
        self.open(job, 0, path, Phase::Pending)?;
        self.step = true;
        Ok(())
    }

    /// A job that carries no data.
    pub fn request(&mut self, job: Job, arg: u32, path: &str) -> Result<(), Refusal> {
        self.open(job, arg, path, Phase::Pending)
    }

    /// An upload of `len` bytes to `path` begins, into staging memory of `room` bytes.
    pub fn begin_put(&mut self, len: u32, room: usize, path: &str) -> Result<(), Refusal> {
        self.begin_upload(Job::Put, len, room, path)
    }

    /// `begin_put`, but the committed data is held for the kernel's own check (`checking`) instead of going to fs: only
    /// `retarget` (it passed) lets fs have it, `abort` drops it.
    pub fn begin_put_checked(&mut self, len: u32, room: usize, path: &str) -> Result<(), Refusal> {
        self.begin_put(len, room, path)?;
        self.check = true;
        Ok(())
    }

    /// The length of a committed upload that waits for the kernel's check.
    pub fn checking(&self) -> Option<u32> {
        (self.phase == Phase::Checking).then_some(self.got)
    }

    /// The kernel's own write into the staging memory (#911, #912): the slot is reserved (`Busy` when any job, upload or
    /// held package has it) before a byte is written, and the bytes are only reachable through the `Stager`. Nothing
    /// but this, `push` (an open upload) and `write` (a taken load) ever hands out the memory to write.
    pub fn stage<'a>(&'a mut self, staging: &'a mut [u8]) -> Result<Stager<'a>, Refusal> {
        self.open(Job::Put, 0, "", Phase::Receiving)?;
        self.step = true;
        Ok(Stager { q: self, staging })
    }

    /// `stage`, over the record the kernel holds (#640: an install lays its writes out over the package it judged): the
    /// held bytes stay until the writer replaces them; `Order` when no record is held.
    pub fn stage_over_held<'a>(&'a mut self, staging: &'a mut [u8]) -> Result<Stager<'a>, Refusal> {
        if self.held_record().is_none() {
            return Err(Refusal::Order);
        }
        self.phase = Phase::Idle;
        self.stage(staging)
    }

    /// Stage `bytes` as a put of its own to `path` (a tombstone record): reserve first, then copy, then commit on the
    /// bytes' digest. A refused reservation leaves the staging memory as it was (#912).
    pub fn stage_bytes(
        &mut self,
        staging: &mut [u8],
        path: &str,
        bytes: &[u8],
        hash: impl Fn(&[u8]) -> [u8; 32],
    ) -> Result<u32, Refusal> {
        let mut s = self.stage(staging)?;
        s.bytes().get_mut(..bytes.len()).ok_or(Refusal::Size)?.copy_from_slice(bytes);
        let digest = hash(bytes);
        s.submit(bytes.len() as u32, path, &digest, hash)
    }

    /// An upload of `len` bytes to be appended to `path` (#734: a file larger than the staging memory, in pieces).
    pub fn begin_append(&mut self, len: u32, room: usize, path: &str) -> Result<(), Refusal> {
        self.begin_upload(Job::Append, len, room, path)
    }

    fn begin_upload(&mut self, job: Job, len: u32, room: usize, path: &str) -> Result<(), Refusal> {
        if len == 0 || len as usize > room {
            return Err(Refusal::Size);
        }
        if path.is_empty() {
            return Err(Refusal::Path);
        }
        self.open(job, len, path, Phase::Receiving)
    }

    /// A `Load` job: fs will write the file at `path` into the staging memory.
    pub fn request_load(&mut self, path: &str) -> Result<(), Refusal> {
        self.open(Job::Load, 0, path, Phase::Pending)
    }

    /// A `Load` of an app's record file (#640): the kernel reads the small file the install or the launch consults. It
    /// lands held like an image but is told apart (`held_record`), so the serve pass never starts it as an app.
    pub fn request_record(&mut self, path: &str) -> Result<(), Refusal> {
        self.request_load(path)?;
        self.record = true;
        Ok(())
    }

    /// Whether the current or last job was `request_record`'s (still true after it failed or was released, until the
    /// next job opens).
    pub fn is_record(&self) -> bool {
        self.record
    }

    /// The length of a record that arrived and is in the staging memory until `release`.
    pub fn held_record(&self) -> Option<u32> {
        (self.phase == Phase::Held && self.job == Job::Load && self.record).then_some(self.got)
    }

    /// A `Window` job: fs will write the file at `path` from byte `at` (at most `JOB_WINDOW` bytes) into the staging
    /// memory.
    pub fn request_window(&mut self, path: &str, at: u32) -> Result<(), Refusal> {
        self.open(Job::Window, at, path, Phase::Pending)
    }

    /// A source's window of `len` bytes from byte `at` of a file for the kernel itself, into staging memory of `room`
    /// bytes: pushed and committed as a Put, but held for the kernel (`window`) instead of given to fs.
    pub fn begin_window_put(&mut self, at: u32, len: u32, room: usize) -> Result<(), Refusal> {
        if len == 0 || len as usize > room {
            return Err(Refusal::Size);
        }
        self.open(Job::Window, at, "", Phase::Receiving)?;
        self.got_max = len;
        Ok(())
    }

    /// A window the kernel reads by itself, not through fs (#984: from the P4's flash): `read` fills its `len` bytes at
    /// the start of the staging memory, and it is held at once. `Length` when `read` says it could not: nothing is held.
    pub fn read_window(
        &mut self,
        staging: &mut [u8],
        at: u32,
        len: u32,
        read: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(), Refusal> {
        self.begin_window_put(at, len, staging.len())?;
        let ok = staging.get_mut(..len as usize).is_some_and(read);
        (self.got, self.phase) = if ok { (len, Phase::Held) } else { (0, Phase::Idle) };
        if ok {
            Ok(())
        } else {
            Err(Refusal::Length)
        }
    }

    /// The held window: the file offset its bytes start at and how many there are (None when there is none).
    pub fn window(&self) -> Option<(u32, u32)> {
        (self.phase == Phase::Held && self.job == Job::Window).then_some((self.arg, self.got))
    }

    /// The next piece of a taken `Load`, where the last one ended: ENOSPC past the staging memory.
    pub fn write(&mut self, staging: &mut [u8], offset: u32, data: &[u8]) -> Result<(), isize> {
        if self.phase != Phase::Taken || !matches!(self.job, Job::Load | Job::Window) {
            return Err(err::ENOENT);
        }
        if self.job == Job::Window && self.got as usize + data.len() > JOB_WINDOW as usize {
            return Err(err::ENOSPC);
        }
        if offset != self.got {
            return Err(err::EINVAL);
        }
        let at = self.got as usize;
        let slot = staging.get_mut(at..at + data.len()).ok_or(err::ENOSPC)?;
        slot.copy_from_slice(data);
        self.got += data.len() as u32;
        Ok(())
    }

    /// The bytes of a finished `Load` (None when there is none; a held window is not one).
    pub fn held(&self) -> Option<u32> {
        (self.phase == Phase::Held && self.job == Job::Load && !self.record).then_some(self.got)
    }

    /// The kernel is done with a finished `Load` or a held window.
    pub fn release(&mut self) {
        if self.phase == Phase::Held {
            self.phase = Phase::Idle;
        }
    }

    /// The next piece of the upload; the bytes staged so far.
    pub fn push(&mut self, staging: &mut [u8], data: &[u8]) -> Result<u32, Refusal> {
        if self.phase != Phase::Receiving {
            return Err(Refusal::Order);
        }
        let end = (self.got as usize).checked_add(data.len()).filter(|&e| e <= self.got_max as usize);
        let slot = end.and_then(|e| staging.get_mut(self.got as usize..e)).ok_or(Refusal::Length)?;
        slot.copy_from_slice(data);
        self.got += data.len() as u32;
        Ok(self.got)
    }

    /// The next piece of the upload at its offset `at` (#734, #850): one that landed already (a source that resent it
    /// because the reply was lost) is taken again only when it is exactly the staged bytes there, and changes
    /// nothing; any other offset is out of order.
    pub fn push_at(&mut self, staging: &mut [u8], at: u32, data: &[u8]) -> Result<u32, Refusal> {
        if self.phase != Phase::Receiving {
            return Err(Refusal::Order);
        }
        if at == self.got {
            return self.push(staging, data);
        }
        let again = (at as usize).checked_add(data.len()) == Some(self.got as usize)
            && staging.get(at as usize..self.got as usize) == Some(data);
        if again {
            Ok(self.got)
        } else {
            Err(Refusal::Order)
        }
    }

    /// The upload is complete: it becomes a job (of the returned length) when `hash` of the staged bytes is `digest`,
    /// else it is dropped.
    pub fn commit(
        &mut self,
        staging: &[u8],
        digest: &[u8; 32],
        hash: impl FnOnce(&[u8]) -> [u8; 32],
    ) -> Result<u32, Refusal> {
        if self.phase != Phase::Receiving {
            return Err(Refusal::Order);
        }
        if self.got != self.got_max {
            return Err(Refusal::Length);
        }
        let data = staging.get(..self.got as usize).ok_or(Refusal::Size)?;
        if hash(data) != *digest {
            self.phase = Phase::Idle;
            return Err(Refusal::Digest);
        }
        // a window upload is the kernel's own: held for it, never a job for fs
        self.phase = match (self.job == Job::Window, self.check) {
            (true, _) => Phase::Held,
            (false, true) => Phase::Checking,
            (false, false) => Phase::Pending,
        };
        Ok(self.got)
    }

    /// A committed upload becomes another file (#640: a verified package's ELF replaces the package): the same job, the
    /// bytes at the start of staging now `len` long, written to `path`. Only before fs takes the job.
    pub fn retarget(&mut self, path: &str, len: u32) -> Result<(), Refusal> {
        if !matches!(self.phase, Phase::Pending | Phase::Checking) || self.job != Job::Put {
            return Err(Refusal::Order);
        }
        let slot = self.path.get_mut(..path.len()).ok_or(Refusal::Path)?;
        slot.copy_from_slice(path.as_bytes());
        // once checked and sent on, the put is the install's own first step
        (self.phase, self.step) = (Phase::Pending, true);
        (self.path_len, self.arg, self.got, self.got_max) = (path.len() as u8, len, len, len);
        Ok(())
    }

    /// The path of the current job (what a source's validation looks at before fs takes it).
    pub fn path(&self) -> &str {
        core::str::from_utf8(&self.path[..self.path_len as usize]).unwrap_or("")
    }

    /// Drops an open upload or a job nobody has taken, if there is one. False when the slot is not the source's to drop:
    /// fs is on the job, or it is the kernel's own (`Load`, `Window`).
    pub fn abort(&mut self) -> bool {
        let kernels = matches!(self.job, Job::Load | Job::Window);
        let kept =
            matches!(self.phase, Phase::Taken | Phase::Held) || ((kernels || self.step) && self.phase != Phase::Idle);
        if !kept {
            self.phase = Phase::Idle;
        }
        !kept
    }

    /// The kernel drops its window (#734: the install stopped): an upload open for it, a request fs has not taken, or a
    /// held one. A window fs is writing finishes first (it lands held, and the kernel drops it then). False when there
    /// is no window to drop now.
    pub fn drop_window(&mut self) -> bool {
        let drop = self.job == Job::Window && matches!(self.phase, Phase::Receiving | Phase::Pending | Phase::Held);
        if drop {
            self.phase = Phase::Idle;
        }
        drop
    }

    /// Bytes staged or written so far for the current job (an upload's progress).
    pub fn received(&self) -> u32 {
        self.got
    }

    /// A window job is open in any phase (requested, taken by fs, uploading or held).
    pub fn window_open(&self) -> bool {
        self.job == Job::Window && self.phase != Phase::Idle
    }

    /// The waiting job, which is the taker's from here on; `Job::None` when there is none.
    pub fn take(&mut self) -> (Job, u32, &str) {
        if self.phase != Phase::Pending {
            return (Job::None, 0, "");
        }
        self.phase = Phase::Taken;
        let path = core::str::from_utf8(&self.path[..self.path_len as usize]).unwrap_or("");
        (self.job, self.arg, path)
    }

    /// Up to `JOB_DATA_MAX` staged bytes of the taken Put or Append from `offset`.
    pub fn read<'a>(&self, staging: &'a [u8], offset: u32) -> Result<&'a [u8], isize> {
        if self.phase != Phase::Taken || !matches!(self.job, Job::Put | Job::Append) {
            return Err(err::ENOENT);
        }
        let data = staging.get(..self.arg as usize).ok_or(err::EIO)?;
        let rest = data.get(offset as usize..).ok_or(err::ERANGE)?;
        Ok(&rest[..rest.len().min(JOB_DATA_MAX)])
    }

    /// The taken job is finished with `ok`: which one it was. A `Load` that succeeded is held (`held`).
    pub fn done(&mut self, ok: bool) -> Option<Job> {
        (self.phase == Phase::Taken).then(|| {
            self.phase = if ok && matches!(self.job, Job::Load | Job::Window) { Phase::Held } else { Phase::Idle };
            self.job
        })
    }

    /// The fs life that took the job ended: the job is gone (its source decides about another try).
    pub fn consumer_gone(&mut self) -> Option<Job> {
        self.done(false)
    }
}

/// The staging memory reserved for the kernel's own write (`Ingress::stage`). Dropped before `submit`, the reservation
/// ends and the slot is free again.
pub struct Stager<'a> {
    q: &'a mut Ingress,
    staging: &'a mut [u8],
}

impl Stager<'_> {
    /// The memory to lay the bytes out in, from its start.
    pub fn bytes(&mut self) -> &mut [u8] {
        self.staging
    }

    /// The first `len` bytes are the write to `path`: a put that commits on `digest` (`Ingress::commit`).
    pub fn submit(
        self,
        len: u32,
        path: &str,
        digest: &[u8; 32],
        hash: impl FnOnce(&[u8]) -> [u8; 32],
    ) -> Result<u32, Refusal> {
        if len == 0 || len as usize > self.staging.len() {
            return Err(Refusal::Size);
        }
        let q = &mut *self.q;
        if path.is_empty() {
            return Err(Refusal::Path);
        }
        q.path.get_mut(..path.len()).ok_or(Refusal::Path)?.copy_from_slice(path.as_bytes());
        (q.path_len, q.arg, q.got, q.got_max) = (path.len() as u8, len, len, len);
        q.commit(self.staging, digest, hash)
    }
}

impl Drop for Stager<'_> {
    fn drop(&mut self) {
        // not committed (a committed one is `Pending`): the reservation ends, whatever was laid out is not a job
        if self.q.phase == Phase::Receiving {
            self.q.phase = Phase::Idle;
        }
    }
}

impl Default for Ingress {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::sha::sha256_parts;

    fn hash(d: &[u8]) -> [u8; 32] {
        sha256_parts(&[d])
    }

    /// #734: an SD window lands held for the kernel, bounded by `JOB_WINDOW`, never as an app image (`held`).
    #[test]
    fn a_window_job_lands_held_for_the_kernel_never_as_a_load() {
        let mut q = Ingress::new();
        let mut st = [0u8; 16];
        q.request_window("/c6/fw.c6img", 0x4_0000).unwrap();
        assert_eq!(q.request_load("/apps/a/app.elf"), Err(Refusal::Busy));
        assert!(!q.abort(), "the kernel's request is not the console's to drop");
        assert_eq!(q.take(), (Job::Window, 0x4_0000, "/c6/fw.c6img"));
        q.write(&mut st, 0, &[1, 2, 3]).unwrap();
        q.write(&mut st, 3, &[4]).unwrap();
        assert_eq!(q.done(true), Some(Job::Window));
        assert_eq!((q.window(), q.held()), (Some((0x4_0000, 4)), None));
        assert!(q.window_open());
        q.release();
        assert_eq!((q.window(), q.window_open()), (None, false));
        // a failed window holds nothing
        q.request_window("/c6/fw.c6img", 0).unwrap();
        q.take();
        assert_eq!((q.done(false), q.window()), (Some(Job::Window), None));
        // fs never sends more than a window
        let mut big = std::vec![0u8; JOB_WINDOW as usize + 8];
        q.request_window("/c6/fw.c6img", 0).unwrap();
        q.take();
        q.write(&mut big, 0, &std::vec![0u8; JOB_WINDOW as usize]).unwrap();
        assert_eq!(q.write(&mut big, JOB_WINDOW, &[0]), Err(err::ENOSPC));
    }

    /// #984: a window from flash is held at once, exactly its bytes; it never takes the memory of a job under way.
    #[test]
    fn a_window_the_kernel_reads_itself_is_held_at_once() {
        let mut q = Ingress::new();
        let mut st = [0u8; 8];
        q.read_window(&mut st, 0x1000, 4, |b| {
            b.fill(7);
            true
        })
        .unwrap();
        assert_eq!((q.window(), q.held(), st), (Some((0x1000, 4)), None, [7, 7, 7, 7, 0, 0, 0, 0]));
        assert_eq!(q.read_window(&mut st, 0, 4, |_| panic!("the last window is still held")), Err(Refusal::Busy));
        q.release();
        assert_eq!(q.read_window(&mut st, 0, 4, |_| false), Err(Refusal::Length), "a read that failed");
        assert_eq!((q.window(), q.window_open()), (None, false));
        for len in [0, 9] {
            assert_eq!(q.read_window(&mut st, 0, len, |_| panic!("no room")), Err(Refusal::Size));
        }
        q.request_load("/apps/a/app.elf").unwrap();
        assert_eq!(q.read_window(&mut st, 0, 4, |_| panic!("a load is under way")), Err(Refusal::Busy));
    }

    /// #836: a format over IPC is not a job, so it asks for the card.
    #[test]
    fn the_card_is_erased_only_when_nobody_uses_it() {
        let mut q = Ingress::new();
        // an install reads the card
        q.hold_card().unwrap();
        assert_eq!(q.claim_erase(), Err(Refusal::Busy));
        q.release_card();
        // an install is between asking for its write and the end of it, in any phase; a read is open
        for job in [Job::Put, Job::Load] {
            q.request(job, 0, "/a").unwrap();
            assert_eq!(q.claim_erase(), Err(Refusal::Busy), "{job:?} pending");
            q.take();
            assert_eq!(q.claim_erase(), Err(Refusal::Busy), "{job:?} taken");
            q.done(false);
        }
        // while it erases: no write, no hold, and the end of another install does not give the card back
        q.claim_erase().unwrap();
        assert_eq!(q.request(Job::Put, 0, "/a"), Err(Refusal::Busy));
        assert_eq!(q.hold_card(), Err(Refusal::Busy));
        assert!(!q.settled(u64::MAX), "no install starts on a card that is being erased");
        q.release_card();
        assert!(q.card_held());
        q.erase_done();
        assert_eq!(q.hold_card(), Ok(()));
    }

    /// #951: an upload of the bundle in two pieces, a boot repair that comes up in its middle, and the repair's read.
    #[test]
    fn the_card_is_not_taken_between_pieces_and_not_written_while_held() {
        let mut q = Ingress::new();
        let mut st = [0u8; 16];
        let path = "/sys/c6/00000001.c6img";
        assert!(q.settled(0), "a slot never used");
        // the first piece is open, then with fs: no hold, and the repair waits
        q.begin_put(4, st.len(), path).unwrap();
        assert!(!q.settled(1_000));
        assert_eq!(q.hold_card(), Err(Refusal::Busy));
        q.push(&mut st, &[1; 4]).unwrap();
        q.commit(&st, &hash(&[1; 4]), hash).unwrap();
        q.take();
        assert_eq!(q.hold_card(), Err(Refusal::Busy), "fs is writing");
        assert!(!q.settled(2_000));
        q.done(true);
        // the gap before the append: idle, but not settled
        assert!(!q.settled(3_000));
        q.begin_append(4, st.len(), path).unwrap();
        assert!(!q.settled(4_000));
        assert!(q.abort());
        assert!(!q.settled(4_000 + SETTLE_US - 1));
        assert!(q.settled(4_000 + SETTLE_US));
        // held: every change of the card is refused at once, between windows too, and reads still go
        q.hold_card().unwrap();
        assert!(q.card_held());
        assert_eq!(q.begin_put(4, st.len(), path), Err(Refusal::Busy));
        assert_eq!(q.begin_append(4, st.len(), path), Err(Refusal::Busy));
        assert_eq!(q.request(Job::Remove, 0, path), Err(Refusal::Busy));
        assert_eq!(q.request(Job::Format, 0, ""), Err(Refusal::Busy));
        assert_eq!(q.request_step(Job::Remove, path), Err(Refusal::Busy));
        assert!(q.stage(&mut st).is_err());
        q.request_window(path, 0).unwrap();
        q.take();
        q.done(true);
        q.release();
        q.request_load("/apps/a/app.elf").unwrap();
        assert!(q.abort() || q.take().0 == Job::Load);
        q.done(false);
        q.request(Job::Sum, 0, path).unwrap();
        assert!(q.abort());
        q.begin_window_put(0, 4, st.len()).unwrap();
        assert!(q.drop_window());
        q.release_card();
        q.begin_put(4, st.len(), path).unwrap();
    }

    /// #951: an upload that came and went before the first ask still starts the wait; a load or a sum does not restart
    /// it, but the card is not settled while one is in the slot.
    #[test]
    fn only_a_write_restarts_the_wait() {
        let mut q = Ingress::new();
        let mut st = [0u8; 16];
        q.begin_put(4, st.len(), "/sys/c6/00000001.c6img").unwrap();
        q.push(&mut st, &[1; 4]).unwrap();
        q.commit(&st, &hash(&[1; 4]), hash).unwrap();
        q.take();
        q.done(true);
        assert!(!q.settled(10), "the gap after a piece nobody asked about");
        assert!(q.settled(10 + SETTLE_US));
        let later = 10 + 2 * SETTLE_US;
        q.request_load("/apps/a/app.elf").unwrap();
        assert!(!q.settled(later), "the slot is taken");
        q.take();
        q.done(true);
        q.release();
        assert!(q.settled(later + 1), "a load restarts nothing");
        q.request(Job::Sum, 0, "/x").unwrap();
        assert!(q.abort());
        assert!(q.settled(later + 2));
    }

    /// #951: an app install reads its record and its package, then holds the package while it asks about the publisher;
    /// a card held in that time would refuse its writes after the answer.
    #[test]
    fn the_card_is_not_taken_from_an_install_that_has_yet_to_write() {
        let mut q = Ingress::new();
        q.request_record("/apps/a/app.pkg").unwrap();
        assert_eq!(q.hold_card(), Err(Refusal::Busy), "asked for");
        q.take();
        assert_eq!(q.hold_card(), Err(Refusal::Busy), "being read");
        q.done(true);
        assert!(q.held_record().is_some());
        assert_eq!(q.hold_card(), Err(Refusal::Busy), "held for the question");
        assert!(!q.card_held());
        q.release();
        q.hold_card().unwrap();
    }

    /// #734: a window upload (a C6 image over USB) is digest-checked as a Put and then held for the kernel, never
    /// given to fs; the kernel drops it whenever its install stops.
    #[test]
    fn a_window_upload_is_held_for_the_kernel_and_dropped_by_it() {
        let mut q = Ingress::new();
        let mut st = [0u8; 8];
        assert_eq!(q.begin_window_put(0x1000, 9, st.len()), Err(Refusal::Size));
        q.begin_window_put(0x1000, 4, st.len()).unwrap();
        assert!(!q.abort(), "the console's fs abort leaves the kernel's upload");
        assert_eq!(q.push(&mut st, &[9, 8, 7, 6, 5]), Err(Refusal::Length));
        assert_eq!(q.push(&mut st, &[9, 8, 7, 6]), Ok(4));
        assert_eq!(q.commit(&st, &[0; 32], hash), Err(Refusal::Digest));
        q.begin_window_put(0x1000, 4, st.len()).unwrap();
        q.push(&mut st, &[9, 8, 7, 6]).unwrap();
        let d = hash(&st[..4]);
        assert_eq!(q.commit(&st, &d, hash), Ok(4));
        assert_eq!(q.take().0, Job::None, "nothing for fs");
        assert_eq!(q.window(), Some((0x1000, 4)));
        assert!(q.drop_window());
        assert!(!q.drop_window() && !q.window_open());
        // taken by fs: it finishes first
        q.request_window("/x", 0).unwrap();
        q.take();
        assert!(!q.drop_window() && q.window_open());
        q.done(true);
        assert!(q.drop_window());
    }

    /// #734, #850: a data line sent again after its reply was lost lands once; another offset is refused.
    #[test]
    fn a_resent_piece_lands_once() {
        let mut q = Ingress::new();
        let mut st = [0u8; 8];
        q.begin_put(6, st.len(), "/a").unwrap();
        assert_eq!(q.push_at(&mut st, 0, &[1, 2, 3]), Ok(3));
        assert_eq!(q.push_at(&mut st, 0, &[1, 2, 3]), Ok(3), "the same piece again");
        assert_eq!(q.push_at(&mut st, 0, &[1, 2, 9]), Err(Refusal::Order), "other bytes at that offset");
        assert_eq!(q.push_at(&mut st, 4, &[4]), Err(Refusal::Order), "a gap");
        assert_eq!(q.push_at(&mut st, 3, &[4, 5, 6]), Ok(6));
        assert_eq!(q.commit(&st, &hash(&[1, 2, 3, 4, 5, 6]), hash), Ok(6));
    }

    #[test]
    fn an_upload_becomes_a_job_only_whole_and_with_the_announced_digest() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 600]);
        let data: [u8; 500] = core::array::from_fn(|i| i as u8);
        assert_eq!(q.push(&mut staging, &data), Err(Refusal::Order));
        q.begin_put(500, staging.len(), "/apps/a/app.elf").unwrap();
        assert_eq!(q.take().0, Job::None, "not a job before the commit");
        assert_eq!(q.push(&mut staging, &data[..300]), Ok(300));
        assert_eq!(q.commit(&staging, &hash(&data), hash), Err(Refusal::Length));
        assert_eq!(q.push(&mut staging, &data[..300]), Err(Refusal::Length), "past the announced length");
        assert_eq!(q.push(&mut staging, &data[300..]), Ok(500));
        assert_eq!(q.commit(&staging, &hash(&data), hash), Ok(500));
        assert_eq!(q.request(Job::Check, 0, ""), Err(Refusal::Busy));
        let (job, arg, path) = q.take();
        assert_eq!((job, arg, path), (Job::Put, 500, "/apps/a/app.elf"));
        assert_eq!(q.take().0, Job::None, "taken once");
        assert_eq!(q.read(&staging, 0).unwrap(), &data[..JOB_DATA_MAX]);
        assert_eq!(q.read(&staging, 448).unwrap(), &data[448..]);
        assert_eq!(q.read(&staging, 500).unwrap(), &[] as &[u8]);
        assert_eq!(q.read(&staging, 501), Err(err::ERANGE));
        assert!(!q.abort(), "fs is on it");
        assert_eq!(q.done(true), Some(Job::Put));
        assert_eq!(q.held(), None);
        assert_eq!(q.read(&staging, 0), Err(err::ENOENT));
    }

    #[test]
    fn a_wrong_digest_or_an_abort_drops_the_upload() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 16]);
        assert!(q.abort(), "nothing open is nothing to drop");
        assert_eq!(q.begin_put(17, 16, "/a"), Err(Refusal::Size));
        assert_eq!(q.begin_put(0, 16, "/a"), Err(Refusal::Size));
        q.begin_put(3, 16, "/a").unwrap();
        q.push(&mut staging, b"abc").unwrap();
        assert_eq!(q.commit(&staging, &hash(b"abd"), hash), Err(Refusal::Digest));
        assert_eq!(q.take().0, Job::None);
        q.begin_put(3, 16, "/a").unwrap();
        assert!(q.abort());
        q.request(Job::Sum, 0, "/a").unwrap();
        assert_eq!(q.take().0, Job::Sum);
        assert_eq!(q.consumer_gone(), Some(Job::Sum));
        assert_eq!(q.done(true), None);
        let long = core::str::from_utf8(&[b'a'; JOB_PATH_MAX + 1]).unwrap();
        assert_eq!(q.request(Job::Sum, 0, long), Err(Refusal::Path));
    }

    #[test]
    fn a_load_is_written_in_order_and_held_until_released() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 8]);
        q.request_load("/apps/a/app.elf").unwrap();
        assert_eq!(q.write(&mut staging, 0, b"x"), Err(err::ENOENT), "not taken yet");
        assert!(!q.abort(), "the console cannot drop the kernel's load");
        assert_eq!(q.take().0, Job::Load);
        assert_eq!(q.write(&mut staging, 1, b"x"), Err(err::EINVAL));
        q.write(&mut staging, 0, b"abcde").unwrap();
        assert_eq!(q.write(&mut staging, 5, b"fghi"), Err(err::ENOSPC));
        q.write(&mut staging, 5, b"fg").unwrap();
        assert_eq!((q.done(true), q.held()), (Some(Job::Load), Some(7)));
        assert_eq!(&staging[..7], b"abcdefg");
        assert_eq!(q.request(Job::Check, 0, ""), Err(Refusal::Busy), "the image is still in the staging memory");
        assert!(!q.abort());
        q.release();
        q.request_load("/apps/b/app.elf").unwrap();
        q.take();
        assert_eq!((q.done(false), q.held()), (Some(Job::Load), None), "a failed load holds nothing");
    }

    /// #640: a committed package upload becomes the ELF inside it, at the same staging start, under another path.
    #[test]
    fn a_committed_put_can_be_retargeted_once_and_only_while_pending() {
        let mut q = Ingress::new();
        let mut staging = [0u8; 64];
        q.begin_put(10, staging.len(), "/apps/a/app.pkg").unwrap();
        assert_eq!(q.retarget("/apps/a/app.elf", 4), Err(Refusal::Order), "not committed yet");
        q.push(&mut staging, &[7; 10]).unwrap();
        let digest = [1u8; 32];
        q.commit(&staging, &digest, |_| digest).unwrap();
        q.retarget("/apps/a/app.elf", 4).unwrap();
        assert_eq!(q.path(), "/apps/a/app.elf");
        assert_eq!(q.take(), (Job::Put, 4, "/apps/a/app.elf"));
        assert_eq!(q.retarget("/apps/a/app.elf", 4), Err(Refusal::Order), "fs has it now");
    }

    /// #640: a record load lands held for the kernel, never as an app image (`held`), and the flag survives a failed
    /// load (the report needs it) but not the next job.
    #[test]
    fn a_record_load_is_told_apart_from_an_image() {
        let mut q = Ingress::new();
        let mut staging = [0u8; 16];
        q.request_record("/apps/a/app.rec").unwrap();
        assert_eq!(q.take(), (Job::Load, 0, "/apps/a/app.rec"));
        q.write(&mut staging, 0, b"rec").unwrap();
        assert_eq!(q.done(true), Some(Job::Load));
        assert_eq!((q.held(), q.held_record(), q.is_record()), (None, Some(3), true));
        q.release();
        q.request_record("/apps/a/app.rec").unwrap();
        q.take();
        assert_eq!(q.done(false), Some(Job::Load));
        assert_eq!((q.held_record(), q.is_record()), (None, true), "a failed read is still a record's");
        q.request_load("/apps/a/app.elf").unwrap();
        assert!(!q.is_record(), "the next job is not");
        q.take();
        q.write(&mut staging, 0, b"elf").unwrap();
        q.done(true);
        assert_eq!((q.held(), q.held_record()), (Some(3), None));
    }

    #[test]
    fn a_staged_put_commits_on_its_digest_without_pushes() {
        let mut q = Ingress::new();
        let mut staging = [5u8; 8];
        let mut s = q.stage(&mut staging).unwrap();
        assert_eq!(s.bytes().len(), 8);
        assert_eq!(s.submit(4, "/apps/a/app.rec", &[0; 32], hash), Err(Refusal::Digest), "a wrong digest drops it");
        let d = hash(&[5; 4]);
        q.stage(&mut staging).unwrap().submit(4, "/apps/a/app.rec", &d, hash).unwrap();
        assert_eq!(q.take(), (Job::Put, 4, "/apps/a/app.rec"));
        assert_eq!(q.stage(&mut staging).err(), Some(Refusal::Busy));
        q.done(true);
        assert_eq!(q.stage(&mut staging).unwrap().submit(9, "/x", &d, hash), Err(Refusal::Size));
        assert_eq!(q.stage(&mut staging).unwrap().submit(4, "", &d, hash), Err(Refusal::Path));
        assert_eq!(q.request(Job::Remove, 0, "/x"), Ok(()), "a failed submit left the slot free");
    }

    /// #864: a package held for the kernel's check is invisible to fs until it is retargeted, and a failed check drops it.
    #[test]
    fn a_checked_put_waits_for_the_kernel_before_fs_may_take_it() {
        let mut q = Ingress::new();
        let mut staging = [0u8; 16];
        q.begin_put_checked(4, staging.len(), "/apps/a/app.pkg").unwrap();
        q.push(&mut staging, &[1; 4]).unwrap();
        let d = hash(&staging[..4]);
        assert_eq!(q.commit(&staging, &d, hash), Ok(4));
        assert_eq!((q.checking(), q.take().0), (Some(4), Job::None), "fs gets nothing yet");
        assert_eq!(q.request(Job::Check, 0, ""), Err(Refusal::Busy));
        q.retarget("/apps/a/app.rec", 2).unwrap();
        assert_eq!((q.checking(), q.take()), (None, (Job::Put, 2, "/apps/a/app.rec")));
        q.done(true);
        // a failed check drops it
        q.begin_put_checked(4, staging.len(), "/apps/a/app.pkg").unwrap();
        q.push(&mut staging, &[1; 4]).unwrap();
        q.commit(&staging, &d, hash).unwrap();
        assert!(q.abort());
        assert_eq!((q.checking(), q.take().0), (None, Job::None));
        q.begin_put(4, staging.len(), "/x").unwrap();
        q.push(&mut staging, &[1; 4]).unwrap();
        q.commit(&staging, &d, hash).unwrap();
        assert_eq!(q.checking(), None, "an ordinary put is not held");
    }

    /// #864 review M1: the kernel's own steps (an install's puts, a removal's removes) survive `abort`, so a console
    /// `fs abort` cannot leave a half-run install or removal waiting for an unrelated job.
    #[test]
    fn a_kernel_step_is_not_abortable_but_a_console_upload_and_a_checked_package_are() {
        let mut q = Ingress::new();
        let mut staging = [0u8; 16];
        let d = hash(&staging[..4]);
        // the install's staged put: pending, then taken
        q.stage(&mut staging).unwrap().submit(4, "/apps/a/app.elf", &d, hash).unwrap();
        assert!(!q.abort(), "pending, kernel's own");
        q.take();
        assert!(!q.abort(), "taken");
        q.done(true);
        // the first put of an install: a checked package is abortable until it is retargeted
        q.begin_put_checked(4, staging.len(), "/apps/a/app.pkg").unwrap();
        q.push(&mut staging, &[0; 4]).unwrap();
        q.commit(&staging, &d, hash).unwrap();
        q.retarget("/apps/a/app.rec", 2).unwrap();
        assert!(!q.abort(), "after the check it is the install's");
        q.take();
        q.done(true);
        // a removal's remove
        q.request_step(Job::Remove, "/apps/a/app.elf").unwrap();
        assert!(!q.abort());
        q.take();
        q.done(true);
        // the console's own jobs still abort, and the flag does not outlive the job
        q.begin_put(4, staging.len(), "/x").unwrap();
        assert!(q.abort());
        q.request(Job::Remove, 0, "/x").unwrap();
        assert!(q.abort());
        assert_eq!(q.take().0, Job::None);
    }

    /// A package read whole and held for the owner's question.
    fn held_package(q: &mut Ingress, staging: &mut [u8], bytes: &[u8]) {
        q.request_record("/apps/a/app.pkg").unwrap();
        q.take();
        q.write(staging, 0, bytes).unwrap();
        q.done(true);
        assert_eq!(q.held_record(), Some(bytes.len() as u32));
    }

    /// #911/#912: nothing can write the staging memory while a package waits for a question: a tombstone, a stage, a
    /// load, a record read, an upload, a window, and a console abort all leave the held bytes exactly as they were.
    #[test]
    fn a_held_package_survives_every_other_writer() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 32]);
        held_package(&mut q, &mut staging, &[7; 20]);
        let before = staging;
        assert_eq!(q.stage_bytes(&mut staging, "/apps/a/app.rec", &[1; 6], hash), Err(Refusal::Busy));
        assert_eq!(q.stage(&mut staging).err(), Some(Refusal::Busy));
        assert_eq!(q.request_load("/apps/b/app.elf"), Err(Refusal::Busy));
        assert_eq!(q.request_record("/apps/b/app.rec"), Err(Refusal::Busy));
        assert_eq!(q.request_window("/c6/fw", 0), Err(Refusal::Busy));
        assert_eq!(q.begin_put(4, staging.len(), "/x"), Err(Refusal::Busy));
        assert_eq!(q.push(&mut staging, &[9; 4]), Err(Refusal::Order));
        assert_eq!(q.write(&mut staging, 20, &[9; 4]), Err(err::ENOENT));
        assert!(!q.abort() && !q.drop_window());
        assert_eq!(q.take().0, Job::None);
        assert_eq!((staging, q.held_record()), (before, Some(20)));
    }

    /// #912: a tombstone is written only once it owns the slot, then commits on its digest; a stage dropped unsent
    /// frees the slot again.
    #[test]
    fn a_tombstone_reserves_before_it_copies() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 16]);
        assert_eq!(q.stage_bytes(&mut staging, "/apps/a/app.rec", &[1, 2, 3], hash), Ok(3));
        assert_eq!(&staging[..3], &[1, 2, 3]);
        assert_eq!(q.take(), (Job::Put, 3, "/apps/a/app.rec"));
        assert_eq!(q.stage_bytes(&mut staging, "/x", &[4], hash), Err(Refusal::Busy));
        assert_eq!(&staging[..3], &[1, 2, 3], "a refused tombstone copied nothing");
        q.done(true);
        assert_eq!(q.stage_bytes(&mut staging, "/x", &[0; 17], hash), Err(Refusal::Size));
        drop(q.stage(&mut staging).unwrap());
        assert_eq!(q.request(Job::Remove, 0, "/x"), Ok(()), "an unsent stage ends with its reservation");
    }

    /// #640: an install's writes are laid out over the held package: it is the same hold until they are submitted.
    #[test]
    fn the_install_stages_over_the_held_package() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 32]);
        assert_eq!(q.stage_over_held(&mut staging).err(), Some(Refusal::Order), "nothing held");
        held_package(&mut q, &mut staging, &[7; 20]);
        let mut s = q.stage_over_held(&mut staging).unwrap();
        assert_eq!(s.bytes()[..20], [7; 20], "the package is still there to read");
        s.bytes()[..2].copy_from_slice(&[1, 2]);
        let d = hash(&[1, 2]);
        s.submit(2, "/apps/a/app.rec", &d, hash).unwrap();
        assert_eq!((q.held_record(), q.take().0), (None, Job::Put));
    }
}
