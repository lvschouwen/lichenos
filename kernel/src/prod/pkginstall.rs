//! The production install of an app package from the card (#863, #864): the glue between the system service's ops
//! (`PKG_INSTALL`, `PKG_STATUS`, `PUBLISHERS`, `PUBLISHER_REVOKE`), the storage jobs (`jobs`), the kernel's own key
//! scan (`input`) and the pure job in `lichen_kcore::instjob`.
//!
//! Trust (option A): the only code that can add a publisher is `on_key`, fed by the key scan with the key's origin.
//! No op, console word or app reaches it; a dev image's injected keys count as the matrix (`cfg(sys-dev)`), a
//! production image's do not.
//!
//! One install at a time. While the question is open the package stays held in the staging memory (and the job slot
//! with it, so an SD app's load waits at most `CONFIRM_MS`); the question's bytes are the bytes installed (`instjob`).
//!
//! Cold code (KCOLD, kernel/build.rs) except the key hook's few lines. Core 0 only.
use super::jobs::{queue, staging, Why};
use crate::global::Global;
use crate::kprintln;
use lichen_abi::apprec::{self, AppRecord, Part, MAX_LEN};
use lichen_abi::{err, Errno};
use lichen_kcore::appinstall::{self, Flow, Next, Put};
use lichen_kcore::apppkg::TrustStore;
use lichen_kcore::ingress::Stager;
use lichen_kcore::input::{KeyEvent, Origin as Src};
use lichen_kcore::instjob::{self, InstallJob, Prepared, Step};
use lichen_kcore::pubtrust::{Key, Origin};

/// Where the install is between its jobs (the zero value is idle, so the statics stay in .bss).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Idle,
    /// The app's record is being read (the version floor and the publisher rule judge against it).
    Record,
    /// The package is being read; held in staging once it arrived.
    Package,
    /// The package is held and the owner is asked.
    Asking,
    /// The three writes of `appinstall::Flow`.
    Writing,
}

struct Run {
    stage: Stage,
    /// The process that asked: only it holding the focus can have its question answered.
    pid: u32,
    old: [u8; MAX_LEN],
    old_len: u8,
    has_old: bool,
    flow: Flow,
    /// The part the put in flight writes.
    last: Part,
    publisher: [u8; 8],
    sha: [u8; 32],
    secrets: bool,
    /// Why the image was refused (`svcsup::COLD_*`, -1: no staging block for the check), 0 when it was not: said with the
    /// `image` error, taken by `fail` (#915).
    code: i32,
    /// Started by the dev console (`begin_dev`): no process asked, so no focus is required of one.
    dev: bool,
}

static RUN: Global<Run> = Global::new(Run {
    stage: Stage::Idle,
    pid: 0,
    old: [0; MAX_LEN],
    old_len: 0,
    has_old: false,
    flow: Flow::IDLE,
    last: Part::Rec,
    publisher: [0; 8],
    sha: [0; 32],
    secrets: false,
    code: 0,
    dev: false,
});

/// The keys the dev console trusts for this boot (`pkg add`): in the job's store while it runs, never saved. A `sys-dev`
/// image only.
#[cfg(feature = "sys-dev")]
static DEV: Global<TrustStore> = Global::new(TrustStore::new());

/// What the install writes, decided with the package (`InstallJob::arrived_with`), in the bss: a stack copy would sit
/// under the signature check, the deepest call in the kernel.
static PREP: Global<Prepared> = Global::new(Prepared::empty());

/// The job and the trusted publishers it keeps. No publisher is built in: the store is what the owner confirmed.
static JOB: Global<InstallJob> = Global::new(InstallJob::new());

fn now_ms() -> u64 {
    crate::timebase::now_us() / 1000
}

/// The saved publishers, once at boot (the system service reads them).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn restore(store: TrustStore) {
    // SAFETY: core 0 only, at boot, before any install.
    unsafe { JOB.get() }.restore(store);
}

/// An install is under way: no removal starts beside it.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn busy() -> bool {
    // SAFETY: core 0 only; the read ends the borrow.
    unsafe { RUN.get() }.stage != Stage::Idle
}

/// A trust question is open: nothing may be drawn over it (#953).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn asking() -> bool {
    // SAFETY: core 0 only (the system service's cold entry); the read ends the borrow.
    unsafe { RUN.get() }.stage == Stage::Asking
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn publishers() -> TrustStore {
    // SAFETY: core 0 only (the system service's cold entry); the copy ends the borrow.
    persistent(unsafe { JOB.get() }.store())
}

/// `store` without the keys the dev console added this boot: what is shown, revoked and saved. A key the owner typed at
/// the console is trusted until reboot, never kept (#864: only a key press at the badge makes trust that lasts).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn persistent(store: &TrustStore) -> TrustStore {
    #[cfg(feature = "sys-dev")]
    {
        // SAFETY: core 0 only, as everything here.
        let dev = unsafe { DEV.get() };
        let mut out = TrustStore::new();
        // slots stay where they are: what is saved is compared slot by slot (`save_publishers`)
        for i in 0..lichen_kcore::apppkg::MAX_PUBLISHERS {
            if let Some(k) = store.slot(i).filter(|k| dev.find(&lichen_kcore::apppkg::publisher_id(k)).is_none()) {
                let _ = out.set_slot(i, *k);
            }
        }
        out
    }
    #[cfg(not(feature = "sys-dev"))]
    *store
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn set_publishers(store: TrustStore) {
    // SAFETY: as `publishers`.
    unsafe { JOB.get() }.restore(with_dev(store));
}

/// `store` plus this boot's console-added keys.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn with_dev(store: TrustStore) -> TrustStore {
    #[cfg(feature = "sys-dev")]
    {
        let mut out = store;
        // SAFETY: core 0 only, as everything here.
        for k in unsafe { DEV.get() }.keys() {
            let _ = out.add(*k);
        }
        out
    }
    #[cfg(not(feature = "sys-dev"))]
    store
}

/// PKG_STATUS.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn status<'v>(
    pid: u32,
    val: &'v mut [u8; lichen_abi::svc::system::VALUE_MAX],
) -> lichen_abi::svc::pkginstall::PkgStatus<'v> {
    // SAFETY: as `publishers`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    // only the process that asked reads the question for the owner; its read is what arms the key scan
    job.status_for(pid == run.pid && run.stage == Stage::Asking, now_ms(), val)
}

/// The install's one log line (`pkg install <kind> reason=<why> id=<id>`, the console words' wording): one print site,
/// since cold code is KCOLD's scarcest resource.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn log(kind: &str, why: &str, id: &str) {
    log_code(kind, why, id, 0);
}

/// `log` with the refusal code of the check that said no, when there is one (` code=<n>` after the id; #915).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn log_code(kind: &str, why: &str, id: &str, code: i32) {
    struct Code(i32);
    impl core::fmt::Display for Code {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            if self.0 == 0 {
                return Ok(());
            }
            write!(f, " code={}", self.0)
        }
    }
    kprintln!("pkg install {kind} reason={why} id={id}{}", Code(code));
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn fail(job: &mut InstallJob, run: &mut Run, reason: &'static str) {
    job.cancel(reason);
    run.stage = Stage::Idle;
    queue().release();
    log_code("err", reason, job.id(), core::mem::take(&mut run.code));
}

/// PKG_INSTALL: start reading app `id`'s record, then its package.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn begin(pid: u32, id: &str) -> Result<(), Errno> {
    // SAFETY: core 0 only (the system service's cold entry and the serve pass).
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    if super::blk::FS_PID.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return Err(err::ENODEV);
    }
    if !super::jobs::stage_ready() || !super::appremove::make_way() {
        return Err(err::EAGAIN);
    }
    // an install reads the card (#951): refused before anything is asked or saved, not when the writes start
    if queue().card_held() {
        return Err(err::EBUSY);
    }
    job.begin(id).map_err(|e| if e == "busy" { err::EBUSY } else { err::EINVAL })?;
    if super::jobs::read_record(id, Why::PkgRecord).is_err() {
        // another job holds the slot: nothing was started, try again
        job.cancel("busy");
        return Err(err::EBUSY);
    }
    (run.stage, run.pid, run.dev) = (Stage::Record, pid, false);
    Ok(())
}

/// A record or package read this install asked for ended (`status` fs's).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn read_done(why: Why, status: i32) {
    // SAFETY: as `begin`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    match (why, run.stage) {
        (Why::PkgRecord, Stage::Record) => record_read(job, run, status),
        (Why::Pkg, Stage::Package) => package_read(job, run, status),
        _ => {}
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn record_read(job: &mut InstallJob, run: &mut Run, status: i32) {
    let missing = status as isize == err::ENOENT;
    if status != 0 && !missing {
        return fail(job, run, "pkg_rec_read");
    }
    run.has_old = status == 0 && super::jobs::record().is_some();
    if let Some(b) = super::jobs::record().filter(|_| run.has_old) {
        run.old[..b.len()].copy_from_slice(b);
        run.old_len = b.len() as u8;
    }
    read_package(job, run)
}

/// Read the package from where the job says it is (`InstallJob::pkg_path`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn read_package(job: &mut InstallJob, run: &mut Run) {
    // between two reads the slot is idle and an install of the kernel's own may have taken the card (#951)
    if queue().card_held() {
        return fail(job, run, "busy");
    }
    let mut p = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    let path = job.pkg_path(&mut p).and_then(|n| core::str::from_utf8(&p[..n]).ok());
    match path.map(|path| super::jobs::read_file(path, Why::Pkg)) {
        Some(Ok(())) => run.stage = Stage::Package,
        _ => fail(job, run, "busy"),
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn old_record(run: &Run) -> Result<Option<AppRecord<'_>>, ()> {
    if !run.has_old {
        return Ok(None);
    }
    AppRecord::decode(&run.old[..usize::from(run.old_len)]).map(Some).map_err(|_| ())
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn package_read(job: &mut InstallJob, run: &mut Run, status: i32) {
    if job.absent(status) {
        return read_package(job, run);
    }
    let held = queue().held_record().filter(|_| status == 0).map(|n| n as usize);
    let Ok(mut old) = old_record(run) else { return fail(job, run, "pkg_rec_bad") };
    if let Some(r) = &mut old {
        appinstall::unfinished(r, |sha| super::appsecrets::vouched(job.id(), sha));
    }
    let pkg = held.and_then(|n| staging().get(..n));
    // SAFETY: core 0's serve pass only, as every user of these statics.
    let prep = unsafe { PREP.get() };
    let step = job.arrived_with(pkg, old.as_ref(), lichen_abi::ABI_VERSION, now_ms(), prep);
    after(job, run, step);
}

/// What the job asked for next.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn after(job: &mut InstallJob, run: &mut Run, step: Step) {
    match step {
        // the question is told once: every serve pass and key edge that finds it open comes here too (#911)
        Step::Wait if job.announce_ask() => {
            run.stage = Stage::Asking;
            if run.dev {
                // nobody draws the question on a console install: it is read the moment it is posted
                job.status_for(true, now_ms(), &mut [0; 160]);
            }
            log("ask", job.ask_reason(), job.id());
        }
        Step::Wait => {}
        Step::Reread => {
            // the card may have been swapped, or the record rewritten, while the question was read (#968)
            queue().release();
            if super::jobs::read_record(job.id(), Why::PkgRecord).is_err() {
                return fail(job, run, "busy");
            }
            run.stage = Stage::Record;
        }
        Step::Ended => {
            run.stage = Stage::Idle;
            queue().release();
            log("err", job.reason(), job.id());
        }
        Step::Write => {
            if let Err(why) = start_write(job, run) {
                fail(job, run, why);
            }
        }
    }
}

/// The publisher is trusted: plan again over the very bytes held, admit the ELF as a launch will, and start the writes.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn start_write(job: &mut InstallJob, run: &mut Run) -> Result<(), &'static str> {
    let (q, mem) = super::jobs::slot();
    let len = q.held_record().ok_or("staging_lost")? as usize;
    let mut own = [0u8; lichen_abi::svc::blk::APP_MAX];
    let n = job.id().len();
    own[..n].copy_from_slice(job.id().as_bytes());
    let id = core::str::from_utf8(&own[..n]).map_err(|_| "app_name")?;
    // SAFETY: core 0's serve pass only, as every user of these statics.
    let prep = unsafe { PREP.get() };
    // the bytes held are the bytes judged: a question's answer checked them (`InstallJob::input`), a trusted publisher's
    // package came straight from `arrived_with`
    if mem.get(..len).is_none() || prep.span.elf_offset + prep.span.elf_len > len {
        return Err("staging_lost");
    }
    (run.publisher, run.sha, run.secrets) = (prep.publisher, prep.sha, prep.secrets);
    let span = prep.span;
    let elf = &mem[span.elf_offset..span.elf_offset + span.elf_len];
    if let Err(refused) = super::svc::load_card(elf, id) {
        run.code = refused.unwrap_or(-1);
        return Err("image");
    }
    // the hold becomes the install's own write over the very bytes judged; nothing else was ever handed the memory
    let (first, second) = (&prep.first[..usize::from(prep.na)], &prep.second[..usize::from(prep.nb)]);
    let mut s = q.stage_over_held(mem).map_err(|_| "staging_lost")?;
    let (flow, put) = Flow::begin(&span, first, second, &prep.sha, s.bytes()).ok_or("pkg_size")?;
    (run.flow, run.last, run.stage) = (flow, put.part, Stage::Writing);
    submit_put(s, id, put)
}

/// Begin the install's next write: `put`'s bytes were laid out in the reserved staging memory `s`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn submit_put(s: Stager<'_>, id: &str, put: Put) -> Result<(), &'static str> {
    let mut dest = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    let n = match put.part {
        Part::Elf => appinstall::elf_path(id, &mut dest),
        Part::Rec => apprec::path(id, apprec::REC_FILE, &mut dest),
    };
    let path = n.and_then(|n| core::str::from_utf8(&dest[..n]).ok()).ok_or("pkg_path")?;
    s.submit(put.len, path, &put.digest, |d| lichen_kcore::sha::sha256_parts(&[d])).map(drop).map_err(|e| e.name())
}

/// A put finished: if it is this install's step, take it and say so. False for anyone else's job.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn step_done(job_kind: lichen_abi::svc::blk::Job, status: i32) -> bool {
    // SAFETY: as `begin`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    if job_kind != lichen_abi::svc::blk::Job::Put || run.stage != Stage::Writing {
        return false;
    }
    if !appinstall::is_step(queue().path(), job.id(), run.last) {
        return false;
    }
    let mut own = [0u8; lichen_abi::svc::blk::APP_MAX];
    own[..job.id().len()].copy_from_slice(job.id().as_bytes());
    let id = core::str::from_utf8(&own[..job.id().len()]).unwrap_or("");
    // the next write is laid out only in memory this install has reserved (a put just ended, so the slot is free)
    let (q, mem) = super::jobs::slot();
    let Ok(mut s) = q.stage(mem) else {
        job.finished(false);
        run.stage = Stage::Idle;
        log("err", "busy", id);
        return true;
    };
    match run.flow.next(status == 0, s.bytes()) {
        Next::Put(put) => {
            run.last = put.part;
            if let Err(why) = submit_put(s, id, put) {
                job.finished(false);
                run.stage = Stage::Idle;
                log("err", why, id);
            }
        }
        Next::Done => {
            run.stage = Stage::Idle;
            job.finished(true);
            super::appremove::installed(id);
            if !super::appsecrets::installed(id, run.publisher, &run.sha, run.secrets) && run.secrets {
                job.unstamped();
                log("warn", instjob::NO_STAMP, id);
            }
            log("ok", "", id);
        }
        Next::Failed(_) => {
            run.stage = Stage::Idle;
            job.finished(false);
            log("err", "write_failed_torn", id);
        }
    }
    true
}

/// Process `index` ended (any end, core 0). An install its process asked for ends with it unless it is past the question
/// already (writing): a question never outlives the app that showed it, so it can never be answered, shown or carried
/// over to whatever runs at that place next (the Updater shares it with Apps, #864). A read in flight ends the install
/// when it returns (`read_done`): the staging memory is held until then.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn process_ended_cold(index: usize) {
    // SAFETY: as `begin`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    let asker = usize::from(lichen_abi::kobj::pid_place(run.pid)).checked_sub(crate::sched::MAX_PROCS);
    if asker != Some(index) {
        return;
    }
    // the job decides (`InstallJob::asker_ended`, host-tested): a question ends here, a read in flight ends at its return
    let step = job.asker_ended();
    after(job, run, step);
}

/// Process `index` ended (`procmgr::gone`, resident): through the call table like the key.
pub(super) fn process_ended(index: usize) {
    let _ = cold(ENDED, index, core::ptr::null_mut());
}

/// The serve pass: silence ends a question.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn tick() {
    // SAFETY: as `begin`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    if run.stage != Stage::Asking {
        return;
    }
    let len = queue().held_record().unwrap_or(0) as usize;
    let step = job.tick(now_ms(), staging().get(..len).unwrap_or(&[]));
    after(job, run, step);
}

/// A key edge of the scan, with whether `owner` (the compositor's focus owner) is the process that asked. The only
/// path that can trust a publisher, and a cheap exit unless a question is open. True when this press ended the question
/// with a no: no app gets it as a key too (#880: an Esc reaches its app at the release, when the page has the refusal
/// already and would take it for "back"). Never true for a release (the yes is one, of an Enter whose press the page
/// had): the input service has to see every key go up.
pub(super) fn on_key(edge: &KeyEvent, owner: Option<u32>) -> bool {
    // SAFETY: core 0's key scan; the serve loop runs the jobs on the same core, never inside this call.
    let run = unsafe { RUN.get() };
    if run.stage != Stage::Asking {
        return false;
    }
    let focus = owner == Some(run.pid) || run.dev;
    // through the call table: the resident key scan never names cold code (`check_image`)
    let _ = cold(KEY, usize::from(focus), edge as *const KeyEvent as *mut ());
    // SAFETY: as above, and the cold call's own reference has ended.
    edge.pressed && unsafe { RUN.get() }.stage != Stage::Asking
}

const KEY: u32 = 0;
const ENDED: u32 = 1;

crate::kcold_fn!(18, __kcold_entry_18, cold(op: u32, a: usize, p: *mut ()) -> () {
    match op {
        // SAFETY: `on_key`'s own live `&KeyEvent`, valid for this call.
        KEY => answer(unsafe { &*(p as *const KeyEvent) }, a != 0),
        ENDED => process_ended_cold(a),
        _ => {}
    }
});

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn answer(edge: &KeyEvent, focus: bool) {
    // SAFETY: as `on_key`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    use lichen_kcore::inputsvc::Keymap;
    let enter = lichen_kcore::keymap::Badge.map(edge.code).code == RETURN_USAGE;
    let key = if enter { Key::Enter } else { Key::Other };
    // the matrix is the owner at the badge; a dev image's injected keys stand in for the finger (the bench)
    let origin = match edge.origin {
        Src::Hand => Origin::Matrix,
        #[cfg(feature = "sys-dev")]
        Src::Injected => Origin::Injected,
        #[cfg(not(feature = "sys-dev"))]
        Src::Injected => Origin::Other,
    };
    let len = queue().held_record().unwrap_or(0) as usize;
    let staged = staging().get(..len).unwrap_or(&[]);
    // a press the console injected trusts for this boot only: its key joins the dev set, which `persistent` leaves out
    let save = |before: &TrustStore, store: &TrustStore, injected: Option<lichen_kcore::sigdomain::PublisherKey>| {
        #[cfg(feature = "sys-dev")]
        if let Some(k) = injected {
            // SAFETY: core 0 only, as everything here.
            let _ = unsafe { DEV.get() }.add(k);
        }
        #[cfg(not(feature = "sys-dev"))]
        let _ = injected;
        super::system::save_publishers(&persistent(before), &persistent(store))
    };
    let step = job.input(now_ms(), (origin, key, edge.pressed), focus, staged, save);
    after(job, run, step);
}

/// The keymap's usage of Return.
const RETURN_USAGE: u16 = 0x0028;

/// An install the dev console started (`fs put` of an `app.pkg` finished): the same job, from the card. The question is
/// answered by the same key scan, and a dev image's injected keys count as the matrix; there is no pid that holds the
/// focus, so any focus will do, and the question is read at once (nobody draws it, the console says it).
#[cfg(feature = "sys-dev")]
#[cfg(not(feature = "dev-bt"))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn begin_dev(id: &str) {
    // SAFETY: as `begin`.
    let (job, run) = unsafe { (JOB.get(), RUN.get()) };
    match begin(0, id) {
        Ok(()) => {
            run.dev = true;
            job.take_uploaded();
        }
        Err(_) => log("err", "start", id),
    }
}

/// `pkg list|add|remove|clear` of the dev console: this boot's trust, on the job's own store.
#[cfg(feature = "sys-dev")]
#[cfg(not(feature = "dev-bt"))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn dev_word(cmd: lichen_kcore::pkgcmd::PkgCmd<'_>) {
    use crate::kreplyln;
    use lichen_kcore::pkgcmd::PkgCmd;
    // SAFETY: as `begin`.
    let (job, dev) = unsafe { (JOB.get(), DEV.get()) };
    let mut store = *job.store();
    match cmd {
        PkgCmd::List => {
            kreplyln!("pkg publishers={}", store.count());
            for k in store.keys() {
                let id = lichen_kcore::apppkg::publisher_id(k);
                kreplyln!("pkg publisher={}", HexId(id));
            }
        }
        PkgCmd::Add(key) => {
            let key = lichen_kcore::sigdomain::PublisherKey(key);
            match store.add(key) {
                Ok(()) => {
                    let _ = dev.add(key);
                    job.restore(store);
                    kreplyln!("pkg add ok publishers={}", store.count());
                }
                Err(e) => {
                    let why = match e {
                        lichen_kcore::apppkg::StoreError::Full => "full",
                        lichen_kcore::apppkg::StoreError::Duplicate => "duplicate",
                        _ => "bad_key",
                    };
                    kreplyln!("pkg add err reason={why}");
                }
            }
        }
        PkgCmd::Remove(id) => {
            let known = store.remove(&id);
            if known {
                dev.remove(&id);
                job.restore(store);
            }
            kreplyln!("pkg remove {} publishers={}", if known { "ok" } else { "err reason=unknown" }, store.count());
        }
        PkgCmd::Clear => {
            job.restore(persistent(&store));
            *dev = TrustStore::new();
            kreplyln!("pkg clear ok");
        }
        _ => {}
    }
}

/// A publisher id as 16 hex digits.
// kreplyln! prints nothing in an image without the console's reply path, so it is not always built
#[cfg(feature = "sys-dev")]
#[allow(dead_code)]
struct HexId([u8; 8]);

#[cfg(feature = "sys-dev")]
impl core::fmt::Display for HexId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}
