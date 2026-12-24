//! The P4 slot update's kernel side (#640): the words, the source's windows, the writer's flash steps, the image
//! verify, the C6 pair install and TRIAL. Core 0 only; cold code (the module's name), reached from `p4up::poll`'s entry
//! and the cold console dispatch.
//!
//! 0. **Trust** (#866): `p4up put <hex>`... and `p4up verify` gather the signed manifest and check its Ed25519
//!    signature against the update keys and `INSTALLED_VERSION` (`lichen_kcore::updsig`). Nothing below starts without
//!    one, and the slot's length and SHA-256, the C6 stage's and the C6 image's all come from it.
//! 1. **Start** (`p4up sd <path>` / `p4up usb`, after a verified manifest): only when this boot is behind
//!    its GOOD (`health::good_settled`), the bootstate record holds the booted slot GOOD for this image and the boot
//!    was a plain one (`slotwrite::other_slot`), and the C6 side would accept an install of the signed link major for
//!    the other slot (`c6::install_may_other`). Then the flash driver arms the other slot, and nothing else.
//! 2. **Write**: the writer (`lichen_kcore::p4up`) erases the header of the C6 bundle in the slot's tail (the old
//!    pair's), then takes the windows in order, sector 0 erased first; the slot read back against the announced SHA-256;
//!    sector 0 programmed last, only on a match.
//! 3. **Verify**: boot-core's `image::verify` of the slot's ESP image (its SHA-256 is the bootstate binding), its end
//!    below the KCOLD offset, and exactly one C6 manifest in it (`c6man::find_verified`): what the pair must hold. A
//!    refusal erases sector 0 again. Either way the slot is disarmed here, before the C6 install reads it.
//! 4. **Copy** (`p4up c6 sd <path>` / `p4up c6 usb <len>`; `copy`, #989): the C6 bundle from the source into the slot's
//!    tail, its header sector last, the C6's stage and kernel read back against the signed hashes. The repair without a
//!    card finds it there. Without a copy (no room, a flash error, a bundle that is not right) the update goes on.
//! 5. **Pair**: the C6 install (#734) into the C6 slot of the same number, from that copy (the source is not needed any
//!    more), or from the source when there is none: then its refusals are the ones that count.
//! 6. **TRIAL** on that install's Ok for that slot and firmware, after the ESP image is verified once more: health
//!    stops any GOOD of the booted slot first (it would make the booted slot preferred again), then the record.
//!
//! A cut, an abort or any refusal before 6 leaves the bootstate as it was: the running pair stays preferred and GOOD,
//! the other slot is erased at its header or holds a verified image nothing selects.
use crate::c6;
use crate::kreplyln;
use crate::platform::hw::flash::{self, SpiFlash};
use crate::prod::jobs::{queue, stage_ready, staging, STAGE_LEN};
use crate::timebase::now_us;
use boot_core::bootstate::State as SlotState;
use boot_core::bootstate_write::{self as bw, Change, FlashWrite};
use boot_core::flash::FlashRead;
use boot_core::image::{self, VerifyOpts, CHIP_ID_ESP32P4};
use boot_core::{c6man, fwkeys, layout, slotwrite};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use lichen_abi::svc::blk::{JOB_PATH_MAX, JOB_WINDOW};
use lichen_kcore::ingress::Refusal;
use lichen_kcore::p4up::{permille, slot_shown, Done, Head, IoError, SlotIo, Step, Writer, SECTOR};
#[cfg(feature = "dev-p4up")]
use lichen_kcore::p4upcmd::{self, P4Up};
use lichen_kcore::palloc::{Kind, Life, Purpose, CACHED_BASE};
use lichen_kcore::sigdomain::FirmwareKey;
use lichen_kcore::updsig::{self, Gather, Verified};

mod copy;

/// Flash work per serve pass after the first step (an erase alone may take longer): the console answers and the RWDT
/// is fed every pass. A bench row tunes it.
const PASS_US: u64 = 8_000;
/// The sys-dev images' development key, in slot 1 in place of the stage's second key. Its private half is not in the
/// repository; a production image has no such key.
#[cfg(feature = "sys-dev")]
const DEV_KEY: Option<FirmwareKey> = Some(FirmwareKey([
    0xaa, 0x9a, 0xda, 0xf4, 0x12, 0x98, 0xc2, 0x22, 0x42, 0x3d, 0x8c, 0x04, 0x61, 0xc6, 0xe7, 0xfa, 0xcc, 0xa1, 0xb8,
    0x68, 0xa6, 0xc8, 0xad, 0x08, 0x4e, 0xfc, 0xe5, 0xb0, 0x7d, 0x2f, 0x5e, 0xe1,
]));
#[cfg(not(feature = "sys-dev"))]
const DEV_KEY: Option<FirmwareKey> = None;
/// Release keys this kernel refuses although the boot stage holds them (#886): a leaked key goes here, whole, as
/// `FirmwareKey::hex("<64 hex digits>")`, in an update signed with the other key. The list never adds trust. The gate
/// refuses a list that leaves the stage no key (docs/release-key.md, step 7).
const REFUSED_KEYS: &[FirmwareKey] = &[];
/// The version of the running image, for the anti-rollback rule (manifest version >= this): `updsig::IMAGE_VERSION`, the
/// same number the image carries as its version record (`p4up::VERSION_RECORD`), which an update's signed version must
/// equal (#886).
const INSTALLED_VERSION: u32 = lichen_kcore::updsig::IMAGE_VERSION;

/// A USB upload that brings no byte for this long ends the update.
const UPLOAD_IDLE_US: u64 = 30_000_000;
/// A card window fs has not delivered in this long ends it too.
const SD_IDLE_US: u64 = 60_000_000;
/// How often an asked window may go away without arriving (a failed read or digest) before the update ends.
const WINDOW_TRIES: u8 = 3;

#[derive(Clone, Copy)]
enum Source {
    Sd {
        path: [u8; JOB_PATH_MAX],
        len: u8,
    },
    /// The dev words' upload of `total` bytes (the updater app reads the card).
    #[cfg_attr(not(feature = "dev-p4up"), allow(dead_code))]
    Usb {
        total: u32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    /// The app's install is reading the signed manifest from the card (`start_sd`).
    Manifest,
    Writing,
    Verify,
    /// The slot holds a verified image (its sha256[0..8], the C6 fw_id its manifest names); the C6 bundle is next.
    Written {
        sha8: [u8; 8],
        fw_id: u32,
    },
    /// The C6 bundle goes into the slot's tail (`copy`).
    Copying {
        sha8: [u8; 8],
        fw_id: u32,
    },
    /// The C6 install starts as soon as the card is free: from the copy (`kept`), or from the source.
    Ready {
        sha8: [u8; 8],
        fw_id: u32,
        kept: bool,
    },
    Pairing {
        sha8: [u8; 8],
        fw_id: u32,
    },
}

struct State {
    phase: Phase,
    /// The signed manifest being gathered, the verified one waiting for a start, and the one a running update holds.
    gather: Gather,
    verified: Option<Verified>,
    active: Option<Verified>,
    src: Option<Source>,
    slot: u8,
    writer: Option<Writer>,
    /// The window asked for and not arrived yet, since when no byte came, the staged count then, and the losses.
    asked: Option<u32>,
    since: u64,
    got: u32,
    lost: u8,
    /// A window fs was still writing when its reader stopped: it lands held later, and goes back then.
    orphan: bool,
    /// An install started by the updater app (`start_sd`): the image and C6 paths still to use.
    auto: Option<Auto>,
    /// How the last install ended (`status`).
    outcome: Outcome,
    /// The C6 firmware id of the last pair that reached TRIAL.
    c6_fw: u32,
}

/// The card paths of an install the updater app started.
#[derive(Clone, Copy)]
struct Auto {
    image: [u8; JOB_PATH_MAX],
    image_len: u8,
    c6: [u8; JOB_PATH_MAX],
    c6_len: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    None,
    /// TRIAL is set: reboot to try it.
    Staged,
    Failed(&'static str),
}

/// The update's PSRAM block: the state, then sector 0's copy (never on the core 0 stack).
struct Up {
    s: State,
    head: Head,
}

static UP: AtomicUsize = AtomicUsize::new(0);

fn up() -> Option<&'static mut Up> {
    match UP.load(Relaxed) {
        0 => None,
        // SAFETY: the live kernel PSRAM block `alloc` wrote an `Up` into; core 0 only (the serve pass and the cold
        // console dispatch, never inside each other), so no other reference is live.
        a => Some(unsafe { &mut *(a as *mut Up) }),
    }
}

/// The block on the first word.
fn alloc() -> Result<&'static mut Up, &'static str> {
    if let Some(u) = up() {
        return Ok(u);
    }
    let size = core::mem::size_of::<Up>();
    let (_, b) =
        crate::psram::alloc_kernel(Kind::Data, size, Purpose::KernelData, Life::Service).map_err(|_| "notready")?;
    let p = (CACHED_BASE + b.off) as *mut Up;
    let s = State {
        phase: Phase::Idle,
        gather: Gather::new(),
        verified: None,
        active: None,
        src: None,
        slot: 0,
        writer: None,
        asked: None,
        since: 0,
        got: 0,
        lost: 0,
        orphan: false,
        auto: None,
        outcome: Outcome::None,
        c6_fw: 0,
    };
    // SAFETY: `p` starts a fresh kernel block of at least `size` bytes, mapped while PSRAM is up and held by nothing
    // else; both fields are written before the reference is made (`write` reads nothing old).
    unsafe {
        core::ptr::addr_of_mut!((*p).s).write(s);
        core::ptr::addr_of_mut!((*p).head).write_bytes(0xFF, 1);
    }
    UP.store(p as usize, Relaxed);
    up().ok_or("notready")
}

/// The gathered manifest against the update keys as they are now: the boot stage's release keys, read from its flash each
/// time, less the refused ones (docs/update-trust.md). No record (an older stage) or a damaged one is no key; a failed
/// read has its own reason, since another try may help there. Every update is refused either way.
#[inline(never)]
fn take_verified(gather: &mut Gather) -> Result<Verified, &'static str> {
    let mut rec = [0u8; fwkeys::RECORD_LEN];
    if !SpiFlash::take().is_some_and(|mut f| f.read(fwkeys::FLASH_OFFSET, &mut rec).is_ok()) {
        return Err("keys_read");
    }
    let keys = updsig::trusted(fwkeys::parse(&rec).unwrap_or_default(), REFUSED_KEYS, DEV_KEY);
    gather.take_verified(&keys, INSTALLED_VERSION).map_err(|e| e.name())
}

fn slot_name(s: u8) -> &'static str {
    if s == 0 {
        "a"
    } else {
        "b"
    }
}

/// One `p4up ...` line of the dev console.
#[cfg(feature = "dev-p4up")]
#[inline(never)]
pub(crate) fn word(line: &str) {
    if let Err(reason) = run(line) {
        kreplyln!("p4up err reason={reason}");
    }
}

#[cfg(feature = "dev-p4up")]
fn run(line: &str) -> Result<(), &'static str> {
    let cmd = p4upcmd::parse(line)?;
    let u = alloc()?;
    match cmd {
        P4Up::Put(c) => {
            if !matches!(u.s.phase, Phase::Idle | Phase::Written { .. }) {
                return Err("busy");
            }
            u.s.gather.push(c.bytes()).map_err(|e| e.name())?;
            kreplyln!("p4up put have={}/{}", u.s.gather.len(), updsig::SIGNED_LEN);
            Ok(())
        }
        P4Up::Verify => {
            if !matches!(u.s.phase, Phase::Idle | Phase::Written { .. }) {
                return Err("busy");
            }
            u.s.verified = None;
            let v = take_verified(&mut u.s.gather)?;
            let e = v.p4_expect();
            let mut sha8 = [0u8; 8];
            sha8.copy_from_slice(&e.sha256[..8]);
            kreplyln!(
                "p4up verified key={} version={} link={} len={} sha8={}",
                v.key_id(),
                v.version(),
                v.link_major(),
                e.len,
                h8(&hex8(&sha8))
            );
            u.s.verified = Some(v);
            Ok(())
        }
        P4Up::Clear => {
            u.s.gather.clear();
            u.s.verified = None;
            Ok(())
        }
        P4Up::Sd(path) => open(u, sd_source(path)?),
        P4Up::Usb => {
            let total = u.s.verified.map_or(0, |v| v.p4_expect().len);
            open(u, Source::Usb { total })
        }
        P4Up::C6Sd(path) => copy::begin(u, sd_source(path)?),
        P4Up::C6Usb(total) => copy::begin(u, Source::Usb { total }),
        P4Up::Abort => abort(u),
        P4Up::Status => {
            let (taken, len) = u.s.writer.as_ref().map_or((0, 0), |w| (w.taken(), w.total()));
            kreplyln!("p4up status phase={} slot={} taken={taken}/{len}", phase_name(u.s.phase), slot_name(u.s.slot));
            Ok(())
        }
    }
}

fn sd_source(path: &str) -> Result<Source, &'static str> {
    if crate::prod::blk::FS_PID.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return Err("nofs");
    }
    // the C6 install's own rule, for every caller (review-734 L3: the updater app's paths too)
    let path = lichen_kcore::jobpath::path_ok(path)?;
    let mut p = [0u8; JOB_PATH_MAX];
    p.get_mut(..path.len()).ok_or("bad_path")?.copy_from_slice(path.as_bytes());
    Ok(Source::Sd { path: p, len: path.len() as u8 })
}

/// Start writing the other slot: every refusal comes before the flash driver arms it.
fn open(u: &mut Up, src: Source) -> Result<(), &'static str> {
    if !matches!(u.s.phase, Phase::Idle | Phase::Written { .. } | Phase::Manifest) || queue().window_open() {
        return Err("busy");
    }
    // the gate: no signed manifest, no erase (the writer and the flash driver's arm come after it)
    // one start per announcement: a refusal below consumes it too, so a later file never runs against an earlier digest
    let signed = u.s.verified.take().ok_or("no_manifest")?;
    let expect = signed.p4_expect();
    if !crate::health::good_settled() {
        return Err("not_confirmed");
    }
    let slot = writable_slot()?;
    c6::install_may_other(signed.link_major())?;
    if !stage_ready() {
        return Err("notready");
    }
    let writer = Writer::new(expect, layout::KERNEL_SLOTS[usize::from(slot)].size).map_err(|e| e.name())?;
    // the old pair's bundle goes first, so that no cut leaves it beside the new kernel (#989)
    let writer = writer.erasing_tail(layout::SLOT_C6_OFFSET);
    flash::arm_slot(slot).map_err(|_| "arm")?;
    // one start per announcement: a later file never runs against an earlier digest
    (u.s.verified, u.s.active) = (None, Some(signed));
    (u.s.phase, u.s.src, u.s.slot, u.s.writer) = (Phase::Writing, Some(src), slot, Some(writer));
    listen(u);
    kreplyln!("p4up begin slot={} len={}", slot_name(slot), expect.len);
    Ok(())
}

/// Nothing asked of the source yet.
fn listen(u: &mut Up) {
    (u.s.asked, u.s.lost, u.s.got, u.s.since) = (None, 0, queue().received(), now_us());
}

/// The slot `slotwrite` allows from the BootInfo and the bootstate record as they are now.
fn writable_slot() -> Result<u8, &'static str> {
    let rec = {
        let mut f = SpiFlash::take().ok_or("flash_busy")?;
        bw::read_current(&mut f).map_err(|_| "bootstate")?.rec
    };
    slotwrite::other_slot(rec.as_ref(), crate::bootstate::booted().as_ref()).map_err(|r| r.name())
}

fn abort(u: &mut Up) -> Result<(), &'static str> {
    use lichen_kcore::p4up::{abort_plan, Abort, Stage};
    let stage = match u.s.phase {
        Phase::Idle => Stage::Idle,
        Phase::Manifest => Stage::Manifest,
        Phase::Writing => Stage::Writing { touched: u.s.writer.as_ref().is_some_and(|w| w.touched()) },
        Phase::Verify | Phase::Written { .. } | Phase::Copying { .. } | Phase::Ready { .. } => Stage::Written,
        Phase::Pairing { .. } => Stage::Pairing,
    };
    match abort_plan(stage) {
        Abort::Refuse(why) => Err(why),
        Abort::Drop => {
            end(u, Err("aborted"));
            Ok(())
        }
        Abort::Blank => {
            blank(u.s.slot)?;
            end(u, Err("aborted"));
            Ok(())
        }
    }
}

/// The writing is over: the slot disarmed, a window of the update's own dropped, the card free again.
fn let_go(u: &mut Up) {
    flash::disarm_slot();
    if u.s.src.is_some() {
        if !queue().drop_window() && queue().window().is_some() {
            queue().release();
        }
        u.s.orphan = queue().window_open();
    }
    if matches!((u.s.phase, u.s.src), (Phase::Copying { .. }, Some(Source::Sd { .. }))) {
        queue().release_card();
    }
    (u.s.writer, u.s.asked) = (None, None);
}

/// The update ends, with its result line.
fn end(u: &mut Up, r: Result<(), &'static str>) {
    let_go(u);
    (u.s.phase, u.s.src) = (Phase::Idle, None);
    // no verified manifest outlives an update: a later `p4up sd` needs its own
    (u.s.active, u.s.auto, u.s.verified) = (None, None, None);
    match r {
        Ok(()) => kreplyln!("p4up ok"),
        Err(e) => {
            u.s.outcome = Outcome::Failed(e);
            kreplyln!("p4up err reason={e}");
        }
    }
}

// ---- the updater app's way in (#640): the same steps the words take, driven from the card ----

/// Start the install the updater app asked for: read the signed manifest at `manifest`, and then, as the words would,
/// write `image` into the other slot and install `c6` as its pair. `Ok` only means it started; the manifest's verdict
/// and every later refusal arrive through `status`.
pub(crate) fn start_sd(manifest: &str, image: &str, c6: &str) -> Result<(), lichen_abi::Errno> {
    use lichen_abi::err;
    let u = alloc().map_err(|_| err::EAGAIN)?;
    // an app's install whose C6 step still waits for the card is under way too (#951)
    let under_way = !matches!(u.s.phase, Phase::Idle | Phase::Written { .. }) || u.s.auto.is_some();
    if under_way || queue().window_open() || c6::install_running() {
        return Err(err::EBUSY);
    }
    if crate::prod::blk::FS_PID.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return Err(err::ENODEV);
    }
    if !stage_ready() {
        return Err(err::EAGAIN);
    }
    let (mut a, mut b) = ([0u8; JOB_PATH_MAX], [0u8; JOB_PATH_MAX]);
    let fit = |dst: &mut [u8; JOB_PATH_MAX], p: &str| dst.get_mut(..p.len()).map(|d| d.copy_from_slice(p.as_bytes()));
    if fit(&mut a, image).is_none() || fit(&mut b, c6).is_none() {
        return Err(err::EINVAL);
    }
    crate::prod::jobs::read_file(manifest, crate::prod::jobs::Why::Updater).map_err(|e| match e {
        Refusal::Busy => err::EBUSY,
        _ => err::EINVAL,
    })?;
    u.s.gather.clear();
    (u.s.verified, u.s.outcome, u.s.phase) = (None, Outcome::None, Phase::Manifest);
    u.s.auto = Some(Auto { image: a, image_len: image.len() as u8, c6: b, c6_len: c6.len() as u8 });
    Ok(())
}

/// The manifest file arrived (`status` 0, its bytes in the staging memory) or could not be read: verify it, then start
/// the write of the image. Every refusal ends the install with its reason (`no_key`, `sig_bad`, `sig_rollback`, ...).
#[inline(never)]
pub(crate) fn manifest_arrived(status: i32) {
    let Some(u) = up() else { return };
    let q = queue();
    let held = q.held_record();
    let r = if u.s.phase != Phase::Manifest {
        Ok(()) // aborted meanwhile: the file is dropped below
    } else if status != 0 {
        Err("manifest_read")
    } else {
        held.ok_or("manifest_read").and_then(|n| verify_manifest(u, &staging()[..n as usize]))
    };
    if held.is_some() {
        q.release();
    }
    if let Err(e) = r {
        end(u, Err(e));
    }
}

/// `bytes` is the signed manifest: against the trusted keys and the installed version, then the write begins.
#[inline(never)]
fn verify_manifest(u: &mut Up, bytes: &[u8]) -> Result<(), &'static str> {
    let auto = u.s.auto.ok_or("no_plan")?;
    u.s.gather.clear();
    u.s.gather.push(bytes).map_err(|e| e.name())?;
    let v = take_verified(&mut u.s.gather)?;
    kreplyln!("p4up verified key={} version={} link={}", v.key_id(), v.version(), v.link_major());
    u.s.verified = Some(v);
    let path = core::str::from_utf8(&auto.image[..usize::from(auto.image_len)]).map_err(|_| "bad_path")?;
    let src = sd_source(path)?;
    u.s.phase = Phase::Idle; // `open` starts from idle
    open(u, src)
}

/// The written slot of an app-started install: on to the C6 bundle.
fn auto_pair(u: &mut Up) {
    let Some(auto) = u.s.auto else { return };
    let Some(path) = core::str::from_utf8(&auto.c6[..usize::from(auto.c6_len)]).ok() else {
        return end(u, Err("bad_path"));
    };
    match sd_source(path).and_then(|src| copy::begin(u, src)) {
        // the card is being written (#951): the slot stays written and the next pass tries again
        Ok(()) | Err("fs_busy") => {}
        Err(e) => {
            u.s.phase = Phase::Idle;
            end(u, Err(e));
        }
    }
}

/// End the install the app started: nothing erased yet (the manifest, or a write before its first erase) keeps the old
/// slot, and once anything was erased the slot's header goes (`abort`). ENOENT when none runs, EBUSY during the C6 step.
pub(crate) fn abort_install() -> Result<(), lichen_abi::Errno> {
    use lichen_abi::err;
    let u = up().ok_or(err::ENOENT)?;
    // the one decision the words share (`abort`): the manifest read and an untouched write end without erasing anything
    abort(u).map_err(|e| match e {
        "idle" => err::ENOENT,
        "c6_installing" => err::EBUSY,
        _ => err::EIO,
    })
}

/// What the updater app shows: the update's phase and how the last one ended, the running slot, its version and the
/// boot record's slot states (read from the flash now; `Unknown` while the flash driver is busy with the update). The
/// other slot is `Empty` when no image is there, whatever the record says (`slot_shown`).
pub(crate) fn status() -> lichen_abi::svc::updater::Status<'static> {
    use lichen_abi::svc::updater::{Phase as P, SlotState as S, Status, NO_SLOT};
    let state = |s: SlotState| match s {
        SlotState::Empty => S::Empty,
        SlotState::Trial => S::Trial,
        SlotState::Good => S::Good,
        SlotState::Bad => S::Bad,
    };
    let (mut running, mut other, mut preferred) = (S::Unknown, S::Unknown, NO_SLOT);
    let slot = crate::bootstate::booted_slot();
    if let (Some(slot), Some(mut f)) = (slot, SpiFlash::take())
        && let Some(r) = bw::read_current(&mut f).ok().and_then(|c| c.rec)
    {
        let o = usize::from(!slot & 1);
        let part = layout::KERNEL_SLOTS[o];
        let found = match image::claimed_digest(&mut f, part.offset, part.size) {
            Ok(d) => Ok(Some(d)),
            Err(image::ClaimError::Invalid) => Ok(None),
            Err(image::ClaimError::Flash) => Err(()),
        };
        other = slot_shown(state(r.slots[o].state), &r.slots[o].sha8, found);
        (running, preferred) = (state(r.slots[usize::from(slot & 1)].state), r.preferred);
    }
    let (phase, progress, reason, c6_fw) = match up() {
        None => (P::Idle, 0, "", 0),
        Some(u) => {
            let p = match u.s.phase {
                Phase::Manifest => P::Manifest,
                Phase::Writing | Phase::Copying { .. } => P::Writing,
                Phase::Verify | Phase::Written { .. } => P::Verifying,
                Phase::Ready { .. } | Phase::Pairing { .. } => P::Pairing,
                Phase::Idle => match u.s.outcome {
                    Outcome::Staged => P::Staged,
                    Outcome::Failed(_) => P::Failed,
                    Outcome::None => P::Idle,
                },
            };
            let reason = if let Outcome::Failed(e) = u.s.outcome { e } else { "" };
            (p, if p == P::Staged { 1000 } else { progress(u) }, reason, u.s.c6_fw)
        }
    };
    Status {
        phase,
        slot: slot.unwrap_or(NO_SLOT),
        version: INSTALLED_VERSION,
        running,
        other,
        preferred,
        c6_fw,
        progress,
        reason,
    }
}

/// How far the running update is, in thousandths of all it writes: the image, the slot's copy of the C6 software, and
/// the C6 (0 while nothing is written).
fn progress(u: &Up) -> u16 {
    let Some(v) = u.s.active else { return 0 };
    let kernel = v.p4_expect().len;
    let taken = u.s.writer.as_ref().map_or(0, |w| w.taken());
    let done = match u.s.phase {
        Phase::Idle | Phase::Manifest => return 0,
        Phase::Writing => Done::Kernel(taken),
        Phase::Verify | Phase::Written { .. } => Done::Kernel(kernel),
        Phase::Copying { .. } => Done::Copy(taken),
        Phase::Ready { .. } => Done::Radio(0),
        Phase::Pairing { .. } => Done::Radio(c6::install_sent()),
    };
    permille(kernel, v.stage().len.saturating_add(v.c6().len), done)
}

/// An update is under way, from the manifest read on: the C6 card repair waits (review-938b L5).
pub(crate) fn busy() -> bool {
    up().is_some_and(|u| !matches!(u.s.phase, Phase::Idle))
}

/// One serve pass.
pub(super) fn poll() {
    let Some(u) = up() else { return };
    let writing = !matches!(u.s.phase, Phase::Idle | Phase::Manifest | Phase::Written { .. });
    super::WRITING.store(writing, core::sync::atomic::Ordering::Relaxed);
    if u.s.orphan {
        if queue().window().is_some() {
            queue().release();
        }
        u.s.orphan = queue().window_open();
    }
    match u.s.phase {
        Phase::Idle | Phase::Manifest => {}
        // the app's install goes on to the C6 pair; the words' install waits for `p4up c6`
        Phase::Written { .. } => auto_pair(u),
        Phase::Writing | Phase::Copying { .. } => write_pass(u, now_us()),
        Phase::Verify => verify(u),
        Phase::Ready { sha8, fw_id, kept } => copy::install(u, sha8, fw_id, kept),
        Phase::Pairing { sha8, fw_id } => paired(u, sha8, fw_id),
    }
}

/// The writer's slot, or its tail, through the flash driver (offsets from its start).
struct Io<'a> {
    f: &'a mut SpiFlash,
    base: u32,
}

impl SlotIo for Io<'_> {
    fn erase(&mut self, off: u32) -> Result<(), IoError> {
        self.f.erase_sector(self.base + off).map_err(|_| IoError)
    }
    fn program(&mut self, off: u32, data: &[u8]) -> Result<(), IoError> {
        self.f.program(self.base + off, data).map_err(|_| IoError)
    }
    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
        self.f.read(self.base + off, buf).map_err(|_| IoError)
    }
}

/// Writer steps for up to `PASS_US`, with the window held now; the next window asked for when it is used up. The image,
/// and after it the C6 bundle in the slot's tail (`Phase::Copying`), whose writer its header makes.
fn write_pass(u: &mut Up, now: u64) {
    let copying = matches!(u.s.phase, Phase::Copying { .. });
    if let Err(e) = arrival(u, now) {
        return failed(u, e);
    }
    if copying && u.s.writer.is_none() && !copy::header(u, now) {
        return;
    }
    let Some(mut f) = SpiFlash::take() else { return }; // busy: the next pass
    let base = layout::KERNEL_SLOTS[usize::from(u.s.slot)].offset + if copying { layout::SLOT_C6_OFFSET } else { 0 };
    let Some(w) = u.s.writer.as_mut() else { return end(u, Err("no_writer")) };
    let step = loop {
        let held = queue().window();
        let window = held.map(|(at, len)| (at, &staging()[..(len as usize).min(STAGE_LEN)]));
        match w.step(&mut Io { f: &mut f, base }, window, &mut u.head) {
            Step::Busy if now_us().saturating_sub(now) < PASS_US => {}
            s => break (s, held),
        }
    };
    drop(f);
    match step {
        (Step::Busy, _) => {}
        // still armed: a refusal of the image in `verify` erases its header again
        (Step::Written, held) => {
            // the window goes back now: the C6 install asks for its own
            if held.is_some() {
                queue().release();
            }
            if copying {
                return copy::done(u);
            }
            u.s.phase = Phase::Verify;
            kreplyln!("p4up read back slot={}: sha256 ok", slot_name(u.s.slot));
        }
        (Step::Failed(e), _) if copying => failed(u, e.name()),
        (Step::Failed(e), _) => {
            // once anything was erased the header goes too: a flash error during or after its program may leave a
            // complete one that no verify has seen
            if u.s.writer.as_ref().is_some_and(|w| w.touched()) {
                let _ = blank(u.s.slot);
            }
            end(u, Err(e.name()))
        }
        // the window asked for came and still lacks the byte: the file or the upload ends too soon
        (Step::Need(at), Some((h, _))) if h == at && u.s.asked.is_none() => failed(u, "short"),
        (Step::Need(_), _) if u.s.asked.is_some() => {}
        (Step::Need(at), held) => {
            if held.is_some() {
                queue().release();
            }
            ask(u, at, now);
        }
    }
}

/// The source or the flash gave up: the end of an image's write, not of the update when only the copy is lost.
fn failed(u: &mut Up, why: &'static str) {
    match u.s.phase {
        Phase::Copying { sha8, fw_id } => copy::failed(u, sha8, fw_id, why),
        _ => end(u, Err(why)),
    }
}

/// A window that went away without arriving, or a source that stopped bringing bytes; else the asked one's arrival.
fn arrival(u: &mut Up, now: u64) -> Result<(), &'static str> {
    if let (Some(at), Some((held, _))) = (u.s.asked, queue().window())
        && held == at
    {
        u.s.asked = None;
    }
    if u.s.asked.is_some() && !queue().window_open() {
        if u.s.lost >= WINDOW_TRIES {
            return Err("window_lost");
        }
        (u.s.lost, u.s.asked) = (u.s.lost + 1, None);
    }
    let got = queue().received();
    if got != u.s.got {
        (u.s.got, u.s.since) = (got, now);
    }
    let (idle, why) = match u.s.src {
        Some(Source::Usb { .. }) => (UPLOAD_IDLE_US, "upload_timeout"),
        _ => (SD_IDLE_US, "sd_timeout"),
    };
    if u.s.asked.is_some() && now.saturating_sub(u.s.since) > idle {
        return Err(why);
    }
    Ok(())
}

/// Ask the source for the window from byte `at` of the image or bundle.
fn ask(u: &mut Up, at: u32, now: u64) {
    let q = queue();
    let asked = match u.s.src {
        Some(Source::Sd { path, len }) => {
            q.request_window(core::str::from_utf8(&path[..usize::from(len)]).unwrap_or(""), at)
        }
        Some(Source::Usb { total }) if at < total => {
            let n = (total - at).min(JOB_WINDOW);
            let r = q.begin_window_put(at, n, STAGE_LEN);
            if r.is_ok() {
                // the C6 install's own word for its bundle: the host sends the same bytes to either reader
                let word = if matches!(u.s.phase, Phase::Copying { .. }) { "c6up" } else { "p4up" };
                kreplyln!("{word} want off={at} len={n}");
            }
            r
        }
        _ => return failed(u, "short"),
    };
    match asked {
        Ok(()) => (u.s.asked, u.s.since) = (Some(at), now),
        // another job holds the slot (a console upload, an app load): asked again on the next pass
        Err(Refusal::Busy) => {}
        Err(e) => failed(u, e.name()),
    }
}

/// The slot's ESP image as the stage will see it: verified, its SHA-256 for the bootstate binding, ending before the
/// KCOLD blob, and the C6 manifest the pair must match.
fn check_image(slot: u8) -> Result<([u8; 8], u32, u16, u32), &'static str> {
    let part = layout::KERNEL_SLOTS[usize::from(slot)];
    let mut f = SpiFlash::take().ok_or("flash_busy")?;
    let opts = VerifyOpts { chip_id: CHIP_ID_ESP32P4, require_hash: true };
    let v = image::verify(&mut f, part.offset, part.size, opts, &mut || {}).map_err(|_| "image")?;
    if v.image_len > layout::SLOT_KCOLD_OFFSET {
        return Err("image_len");
    }
    let m = c6man::find_verified(&mut f, part.offset, part.size, &mut || {}).map_err(|e| match e {
        c6man::FindError::Image => "image",
        c6man::FindError::None => "no_c6_manifest",
        c6man::FindError::Ambiguous => "c6_manifest_ambiguous",
    })?;
    // the version compiled into the image: exactly one record in the verified image (#886)
    let mut scan = lichen_kcore::updsig::VersionScan::new();
    let mut buf = [0u8; 256];
    let mut at = 0u32;
    while at < v.image_len {
        let n = (v.image_len - at).min(buf.len() as u32) as usize;
        f.read(part.offset + at, &mut buf[..n]).map_err(|_| "flash")?;
        scan.feed(&buf[..n]);
        at += n as u32;
    }
    let compiled = scan.finish().map_err(|e| e.name())?;
    let mut sha8 = [0u8; 8];
    sha8.copy_from_slice(&v.sha256[..8]);
    Ok((sha8, m.fw_id, m.link_major.into(), compiled))
}

fn verify(u: &mut Up) {
    match check_image(u.s.slot) {
        // the signed manifest's link major is the one the image's own C6 manifest names
        Ok((_, _, _, compiled)) if u.s.active.is_none_or(|v| v.check_image_version(compiled).is_err()) => {
            let blanked = blank(u.s.slot);
            end(u, Err(updsig::Error::VersionMismatch.name()));
            if let Err(b) = blanked {
                kreplyln!("p4up err reason={b} (header not erased)");
            }
        }
        Ok((_, _, link, _)) if u.s.active.is_none_or(|v| v.link_major() != link) => {
            let blanked = blank(u.s.slot);
            end(u, Err("sig_link_major"));
            if let Err(b) = blanked {
                kreplyln!("p4up err reason={b} (header not erased)");
            }
        }
        Ok((sha8, fw_id, _, _)) => {
            flash::disarm_slot();
            (u.s.phase, u.s.src, u.s.writer) = (Phase::Written { sha8, fw_id }, None, None);
            kreplyln!(
                "p4up written slot={} sha8={} c6fw={fw_id:08x}: next p4up c6 sd|usb",
                slot_name(u.s.slot),
                h8(&hex8(&sha8))
            );
        }
        Err("flash_busy") => {} // the next pass
        Err(e) => {
            // the header the writer programmed goes again: a refused image never becomes bootable
            let blanked = blank(u.s.slot);
            end(u, Err(e));
            if let Err(b) = blanked {
                kreplyln!("p4up err reason={b} (header not erased)");
            }
        }
    }
}

/// Sector 0 of `slot` erased (the ESP header: the stage refuses the slot from then on), the slot disarmed after.
fn blank(slot: u8) -> Result<(), &'static str> {
    erase_header(slot, 0)
}

/// The sector at `off` of `slot` erased, the slot disarmed after.
fn erase_header(slot: u8, off: u32) -> Result<(), &'static str> {
    flash::arm_slot(slot).map_err(|_| "arm")?;
    let r = match SpiFlash::take() {
        Some(mut f) => f.erase_sector(layout::KERNEL_SLOTS[usize::from(slot)].offset + off).map_err(|_| "flash"),
        None => Err("flash_busy"),
    };
    flash::disarm_slot();
    r
}

/// The C6 install's outcome: TRIAL only for this slot's pair, else the slot stays written and the C6 step may be
/// tried again.
fn paired(u: &mut Up, sha8: [u8; 8], fw_id: u32) {
    let Some(r) = c6::install_result() else { return };
    let slot = u.s.slot;
    match lichen_kcore::p4up::pair_ok(r, fw_id, slot).and_then(|()| trial(slot, sha8)) {
        Ok(seq) => {
            (u.s.phase, u.s.active, u.s.auto) = (Phase::Idle, None, None);
            (u.s.outcome, u.s.c6_fw) = (Outcome::Staged, fw_id);
            let s8 = hex8(&sha8);
            kreplyln!(
                "p4up trial slot={} sha8={} c6fw={fw_id:08x} seq={seq}: reboot to try it",
                slot_name(slot),
                h8(&s8)
            );
        }
        Err(e) => pair_failed(u, sha8, fw_id, e),
    }
}

/// The C6 step failed: the slot stays written, and the words may try the step again. An app's install ends here: the
/// slot holds a verified image that nothing prefers (the stage would take it if the running slot failed).
fn pair_failed(u: &mut Up, sha8: [u8; 8], fw_id: u32, e: &'static str) {
    (u.s.phase, u.s.src) = (Phase::Written { sha8, fw_id }, None);
    kreplyln!("p4up err reason={e}");
    if u.s.auto.take().is_some() {
        (u.s.phase, u.s.active, u.s.outcome) = (Phase::Idle, None, Outcome::Failed(e));
    }
}

/// TRIAL for `slot`: the image still the verified one, this boot still entitled to replace its fallback, no GOOD of the
/// booted slot after it; then the record, read back.
fn trial(slot: u8, sha8: [u8; 8]) -> Result<u32, &'static str> {
    if check_image(slot)?.0 != sha8 {
        return Err("changed");
    }
    if writable_slot()? != slot {
        return Err("not_good");
    }
    crate::health::hold_good();
    let mut f = SpiFlash::take().ok_or("flash_busy")?;
    let is_trial = |r: &boot_core::bootstate::Record| {
        let s = r.slots[usize::from(slot)];
        r.preferred == slot && s.state == SlotState::Trial && s.sha8 == sha8
    };
    match bw::update(&mut f, Change::Trial { slot, sha8 }) {
        Ok(Some(r)) if is_trial(&r) => Ok(r.seq),
        // nothing to change: the record already says it (a repeated pair step)
        Ok(None) => {
            bw::read_current(&mut f).ok().and_then(|c| c.rec).filter(is_trial).map(|r| r.seq).ok_or("bootstate")
        }
        _ => Err("bootstate"),
    }
}

#[cfg_attr(not(feature = "dev-p4up"), allow(dead_code))]
fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::Idle => "idle",
        Phase::Manifest => "manifest",
        Phase::Writing => "writing",
        Phase::Verify => "verify",
        Phase::Written { .. } => "written",
        Phase::Copying { .. } => "copying",
        Phase::Ready { .. } => "ready",
        Phase::Pairing { .. } => "pairing",
    }
}

/// The first 8 bytes in hex, for the result lines (a buffer, not a `Display` impl: no vtable in resident data, #829).
fn hex8(b: &[u8; 8]) -> [u8; 16] {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 16];
    for (i, x) in b.iter().enumerate() {
        out[2 * i] = DIGITS[usize::from(x >> 4)];
        out[2 * i + 1] = DIGITS[usize::from(x & 15)];
    }
    out
}

/// `hex8` as text (always ASCII).
fn h8(buf: &[u8; 16]) -> &str {
    core::str::from_utf8(buf).unwrap_or("?")
}

const _: () = assert!(SECTOR == flash::SECTOR);
