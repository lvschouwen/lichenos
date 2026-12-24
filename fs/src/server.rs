//! The fs service's brain (#630, ADR-001 option D): requests in, replies out, over `lichen-fs`'s `FsService` and a
//! `Medium` (the card). Pure logic, no kernel and no IPC syscalls: the fs system process (`apps/fs-svc`) receives a
//! message, hands the bytes and the kernel-attested sender (`Peer`) to [`Server::serve`] and sends back what it wrote.
//!
//! - **Who may use it.** The kernel's router admits a process only with the FS bit in its services mask. Inside, a
//!   `Policy` maps each connection to a lichen-fs `Capability`: a path prefix and read/write rights, or none (every
//!   request EACCES). The capability is granted at the connection's first request and revoked when it closes (its open
//!   files are closed then), so one app never reaches another's files. Connections are keyed by the IPC badge (kernel
//!   assigned, never reused in a boot), so a guessed id on another connection is EBADF.
//! - **Paths.** Apps see the card under `/sd` (`MOUNT`); `/sd/x` is the volume's `/x`. Anything else is ENOENT.
//! - **The card.** A `Medium` (the block service in the fs process, a RAM disk in the tests) reports the card and hands
//!   out a device when one is ready. The volume is mounted at the first request that needs it. No card is ENODEV, never a
//!   fault; a card whose mount failed is not tried again until the medium reports a new card (`CardState::generation`).
//!   Nothing here panics on a corrupt volume: the engine validates what it reads and answers `Corrupt`.
//! - **Who gets which scope.** `SystemOnly`: a peer the kernel attested as `Origin::System` (the IPC `recv::SYSTEM`
//!   flag, never taken from the sender) gets the whole card. A peer the policy has nothing for is asked about at the
//!   kernel (`Medium::app_of`): an installed app gets its own data directory and no other (`app`), anyone else
//!   nothing. Deny by default.
//! - **Remount (rev-630 L5).** Only a failing device clears the engine's held slots: when `IO_STREAK` requests in a row
//!   fail with `Io` *and* the medium counted block-layer faults during each (`Medium::faults`), the service drops the
//!   volume and every capability, file and directory with it, tells the medium (`Medium::failed`, which asks the kernel
//!   to probe again) and mounts anew at the next request. A single fault fails only its caller; engine-level refusals
//!   (`ReadOnly`, `Corrupt`, ...) never tear down. At most one remount per card generation and `REMOUNT_MAX` per boot.
//! - **Replies** go out at the request's version; a malformed request is answered with the wire error's errno (EPROTO,
//!   ENOTSUP for another version) as an error message. A request that carries a handle is refused by the caller.
//!
//! Directories are read one entry per READDIR from a directory id (`open::DIR`), whose path and cursor live here
//! (`DIRS` slots for all connections). File ids are lichen-fs handles (`FileHandle::to_raw`, below 2^24); directory ids
//! carry `DIR_BIT`. Both are checked against the connection on every use.
use crate::path::MAX_PATH;
use crate::{
    Backend, BlockDevice, Capability, FatBackend, FileHandle, FsError, FsService, Inspected, MountError, OpenMode,
    Place, SeekFrom,
};
pub use crate::{MountToken, Rights};
use app::App;
pub use inspect::Checking;
pub use job::refuse_job;
use lichen_abi::err;
use lichen_abi::manifest::cap;
use lichen_abi::msg::{decode, encode_at, encode_error, Header, Kind, MSG_MAX};
use lichen_abi::svc::blk::APP_MAX;
use lichen_abi::svc::fs::{
    self, open, Card, DirEntry, FileKind, FsStat, Reply, Request, Stat, Whence, IO_MAX, PATH_MAX,
};
use lichen_abi::svc::id;
pub use maint::{crc32, CardLayout, FileSum, Source, CARD_LAYOUT};

/// Connections served at once: all that the apps may have (the kernel's `objects::CONN_QUOTA`; a test-time assert ties
/// them, since this crate does not depend on the kernel's), and as many again for the system.
pub const CONN_MAX: usize = 32;

/// The kernel-attested sender of a request (the IPC descriptor's out-words).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    /// The connection's id: kernel-assigned, never reused during a boot.
    pub badge: u32,
    pub pid: u32,
    /// The sender's effective `cap::*`.
    pub caps: u32,
    /// The sender's grant has `Origin::System` (`recv::SYSTEM`).
    pub system: bool,
}

/// Where apps see the card.
pub const MOUNT: &str = "/sd";
/// Directory ids: this bit, the slot's generation << 8 and its index.
pub const DIR_BIT: u32 = 1 << 31;
/// Directories open at once, over all connections (`quota` says who may take them).
pub const DIRS: usize = 4;

/// The card as its driver knows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CardState {
    /// A card answered and came up.
    pub present: bool,
    /// 512-byte sectors (0 when absent).
    pub sectors: u64,
    pub write_protected: bool,
    /// Bumped by the driver each time a card comes up: a new card (or the same one re-probed) may be mounted again.
    pub generation: u32,
}

/// The block device's side: the card's state, and a device plus a mount token while a card is ready.
pub trait Medium<'m> {
    type Dev: BlockDevice;
    /// What `attach` lends for the mount: the backend's `Token`.
    type Token;
    fn card(&self) -> CardState;
    /// A device for the card that is up now, and for that one only, and a token for its mount. Called only while nothing is
    /// mounted (the previous mount's service and files are gone, so a token may be reused).
    fn attach(&mut self) -> Option<(Self::Dev, &'m mut Self::Token)>;
    /// The next reads are about the card itself: nothing that was read before may answer for it.
    fn look_again(&mut self) {}
    /// The mounted volume failed for good (repeated device faults): the driver may re-probe the card.
    fn failed(&mut self);
    /// Block transfers that failed in the device (not refusals such as a write-protected card or an out-of-range
    /// block), counted since boot; only its change matters.
    fn faults(&self) -> u32;
    /// The card is about to be formatted (`on`), or the format is over: Err(EBUSY) while something else uses it (#836).
    /// A medium that nothing else can reach needs no word.
    fn erase_claim(&mut self, _on: bool) -> Result<(), isize> {
        Ok(())
    }
    /// The installed app behind `pid` as the kernel knows it, its id written into `out`: the length, 0 for none,
    /// EAGAIN when it cannot say yet.
    fn app_of(&mut self, _pid: u32, _out: &mut [u8; APP_MAX]) -> Result<usize, isize> {
        Ok(0)
    }
}

/// The volume as the server sees it (the fs-svc log line and the supervisor read it; not on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeState {
    NoCard,
    /// A card is up and nothing tried to mount it yet.
    Unmounted,
    Ok,
    /// All-zero first sector: nothing on the card.
    Blank,
    /// Data of another format (or a partition table without ours).
    Foreign,
    /// Looks like our format but is damaged.
    Corrupt,
    /// The device failed during the mount.
    Failed,
}

impl VolumeState {
    fn of(e: MountError) -> Self {
        match e {
            MountError::Blank => Self::Blank,
            MountError::Foreign => Self::Foreign,
            MountError::Corrupt => Self::Corrupt,
            MountError::Failed(_) => Self::Failed,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::NoCard => "no-card",
            Self::Unmounted => "unmounted",
            Self::Ok => "ok",
            Self::Blank => "blank",
            Self::Foreign => "foreign",
            Self::Corrupt => "corrupt",
            Self::Failed => "failed",
        }
    }
}

/// What a connection may do on the card: a prefix of the volume (`/` = all of it) and rights, or None.
pub trait Policy {
    fn scope(&self, p: &Peer) -> Option<(&'static str, Rights)>;
    /// A second place that `p`, which holds a scope, may read and never change.
    fn reads_too(&self, _p: &Peer) -> Option<&'static str> {
        None
    }
    /// Whether `p`, which holds a scope with write rights, may make this change inside it. A policy that does not
    /// narrow by name allows everything the scope does.
    fn allows(&self, _p: &Peer, _change: Change<'_>) -> bool {
        true
    }
    /// Whether `p` may walk or destroy the whole card (CHECK, PROVISION, GENERATION): the holder of the whole card by default.
    fn maintains(&self, p: &Peer) -> bool {
        p.system && self.scope(p) == Some(("/", Rights::READ_WRITE))
    }
    /// Whether all `p`'s scope is for is asking how much room there is: every other request on a path is refused.
    fn space_only(&self, _p: &Peer) -> bool {
        false
    }
    /// Whether `p` may run the structural check (INSPECT), which changes nothing but the volume's own bookkeeping.
    fn inspects(&self, p: &Peer) -> bool {
        self.maintains(p)
    }
}

/// The whole card, read and write, for a kernel-attested system peer; nothing for anyone else, until #634 inc2 gives an
/// SD app its own prefix. A pid the kernel could not place never has the `system` flag.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemOnly;
impl Policy for SystemOnly {
    fn scope(&self, p: &Peer) -> Option<(&'static str, Rights)> {
        p.system.then_some(("/", Rights::READ_WRITE))
    }
}

/// What a system process may do over the wire (#838): the role its manifest was granted (the kernel attests both the
/// origin and the caps), never more than it needs.
/// - An `UPDATE` holder that has the fs service (the Apps core app, the installed-apps page) and the launcher (`SHELL` or
///   `SPAWN`: Home): read `/apps`. The first also reads the owner's packages, `/packages` (#985).
/// - A `FILES` holder (the Files core app): reads the whole card and changes only what is outside the system's own
///   trees (`user_allows`): never `/sys`, `/apps` or `/data`. It may also run the structural check (#960): that one
///   changes no file, and the owner asks for it there.
/// - A `CARD_FORMAT` holder (Settings, the Storage page, #836): asks what is on the card (CHECK), how much room it has
///   (STATFS) and prepares it (PROVISION, which erases it). It opens, lists and changes no path.
/// - Every other system process: no path at all (Status only asks about the card).
///
/// Nobody writes `/apps`, reads another app's data or destroys the card over IPC: installs and removals are the kernel's
/// jobs (#892). So no core app can put an image beside a record, or write a record that lowers a version floor.
#[derive(Clone, Copy, Debug, Default)]
pub struct CoreRoles;
impl Policy for CoreRoles {
    fn scope(&self, p: &Peer) -> Option<(&'static str, Rights)> {
        match p.caps {
            _ if !p.system => None,
            c if c & cap::FILES != 0 => Some(("/", Rights::READ_WRITE)),
            c if c & (cap::UPDATE | cap::SPAWN | cap::SHELL) != 0 => Some(("/apps", Rights::READ)),
            c if c & cap::CARD_FORMAT != 0 => Some(("/", Rights::READ)),
            _ => None,
        }
    }

    fn reads_too(&self, p: &Peer) -> Option<&'static str> {
        // a holder of `FILES` reads the whole card already
        (p.system && p.caps & (cap::UPDATE | cap::FILES) == cap::UPDATE).then_some(app::PACKAGES)
    }

    /// Only the role made for it: not even the Files app's whole-card view, whose changes are narrowed by name.
    fn maintains(&self, p: &Peer) -> bool {
        p.system && p.caps & cap::CARD_FORMAT != 0
    }

    fn space_only(&self, p: &Peer) -> bool {
        p.caps & cap::CARD_FORMAT != 0 && p.caps & (cap::FILES | cap::UPDATE | cap::SPAWN | cap::SHELL) == 0
    }

    fn inspects(&self, p: &Peer) -> bool {
        p.system && p.caps & cap::FILES != 0
    }

    /// No, but for the role named here: a role that is added later changes nothing until this says what it may.
    fn allows(&self, p: &Peer, change: Change<'_>) -> bool {
        p.system && p.caps & cap::FILES != 0 && user_allows(change)
    }
}

/// The system's own trees: what a user's file manager never changes (images, records, settings, app data). Compared by
/// component, without case and without trailing dots and spaces, as a FAT-only card (`HybridBackend::mount`'s fallback) matches names: `/APPS` is `/apps`
/// there. A path that does not parse, and the card's root itself, are refused too (fail closed).
fn system_tree(path: &str) -> bool {
    let Ok(mut c) = crate::path::components(path) else { return true };
    // FAT drops trailing dots and spaces from a name, so `/apps.` and `/APPS ` may name /apps on a card
    c.next().is_none_or(|first| {
        let first = first.trim_end_matches(['.', ' ']);
        ["sys", "apps", "data"].iter().any(|t| first.eq_ignore_ascii_case(t))
    })
}

/// The changes the Files app may make: anything outside the system's trees.
fn user_allows(change: Change<'_>) -> bool {
    match change {
        Change::Write(p) | Change::Remove(p) => !system_tree(p),
        Change::Rename(a, b) => !system_tree(a) && !system_tree(b),
        Change::MkDir => false,
    }
}

/// A change to the volume a request asks for, by volume path.
#[derive(Clone, Copy, Debug)]
pub enum Change<'a> {
    /// Open with any of the write flags.
    Write(&'a str),
    Remove(&'a str),
    Rename(&'a str, &'a str),
    MkDir,
}

/// Requests in a row that must fail with a device fault before the volume is dropped and mounted again.
pub const IO_STREAK: u32 = 3;
/// Remounts per boot at most (and one per card generation).
pub const REMOUNT_MAX: u32 = 4;

/// One connection's state: its process and its capability on the current mount (None: not granted yet).
struct Conn {
    used: bool,
    badge: u32,
    /// The mount this capability was granted on (`Server::mounts`).
    mount: u32,
    cap: Option<Capability>,
    /// A second, read-only capability; granted with `cap`, ended with it: an installed app's on its own assets (#877), a
    /// role's on the place it reads too (`Policy::reads_too`).
    assets: Option<Capability>,
    /// The installed app, for a connection the policy has no scope for.
    app: App,
}
const CONN0: Conn = Conn { used: false, badge: 0, mount: 0, cap: None, assets: None, app: App::NONE };

/// An open directory: its volume path, where the listing is, and its owner.
#[derive(Clone, Copy)]
struct DirSlot {
    conn: u8,
    gen_no: u8,
    path: [u8; PATH_MAX],
    len: u8,
    cursor: Option<u64>,
    /// The same for the engine, so the next request does not walk there again (#983).
    place: Place,
}

/// Request-local buffers the reply borrows (the request buffer itself is the reply's destination). On the process's
/// stack for one call: IO_MAX bytes and one entry.
struct Scratch {
    data: [u8; IO_MAX],
    entry: [crate::DirEntry; 1],
    /// An app's rebased paths (RENAME has two).
    paths: [[u8; MAX_PATH]; 2],
}
impl Scratch {
    const fn new() -> Self {
        Self { data: [0; IO_MAX], entry: [crate::DirEntry::EMPTY], paths: [[0; MAX_PATH]; 2] }
    }
}

/// The server over backend `B` (FAT unless a test or a later volume format says otherwise).
pub struct Server<
    'm,
    M: Medium<'m>,
    P: Policy,
    const FILES: usize,
    B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token> = FatBackend<'m, <M as Medium<'m>>::Dev, FILES>,
> {
    medium: M,
    policy: P,
    vol: Option<FsService<'m, B, FILES>>,
    /// Mounts so far: a capability of an earlier mount is never used on a later one.
    mounts: u32,
    /// The card generation the current mount was made on: another one means the card was probed again (or is gone).
    mounted_gen: u32,
    /// The card generation whose mount failed (no retry until the driver reports another).
    refused: Option<(u32, MountError)>,
    /// Requests in a row that failed with a device fault.
    io_streak: u32,
    /// The card generation of the last remount, and remounts so far.
    remounted: Option<u32>,
    remounts: u32,
    /// A structural check was asked for by this connection and has not begun (`inspect`).
    ordered: Option<u32>,
    /// How the last one ended, and the card generation it is about.
    inspected: Option<(u32, Inspected)>,
    conns: [Conn; CONN_MAX],
    dirs: [Option<DirSlot>; DIRS],
    dir_gen: u8,
    /// A job of the kernel that waits until the volume can be changed (`job`).
    waiting: Option<job::Waiting>,
    turn: Turn,
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize, B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token>>
    Server<'m, M, P, FILES, B>
{
    pub fn new(medium: M, policy: P) -> Self {
        Self {
            medium,
            policy,
            vol: None,
            mounts: 0,
            mounted_gen: 0,
            refused: None,
            io_streak: 0,
            remounted: None,
            remounts: 0,
            ordered: None,
            inspected: None,
            conns: [CONN0; CONN_MAX],
            dirs: [None; DIRS],
            dir_gen: 0,
            waiting: None,
            turn: Turn::NOBODY,
        }
    }

    /// `new`, built in place at `p` field by field: the server is several KB (16 connections' capabilities, the mounted
    /// engine), more than the 4 KB stack of a system process should carry for a moment, so the process builds it in a
    /// static and never by value.
    ///
    /// # Safety
    /// `p` is valid for writes of `Self` and aligned, and nothing refers into it (as `Router::init_at`).
    #[allow(unsafe_code)]
    pub unsafe fn init_at(p: *mut Self, medium: M, policy: P) {
        use core::ptr::addr_of_mut;
        // SAFETY: the caller's contract; each field is written once, before anything reads it.
        unsafe {
            addr_of_mut!((*p).medium).write(medium);
            addr_of_mut!((*p).policy).write(policy);
            addr_of_mut!((*p).vol).write(None);
            addr_of_mut!((*p).mounts).write(0);
            addr_of_mut!((*p).mounted_gen).write(0);
            addr_of_mut!((*p).refused).write(None);
            addr_of_mut!((*p).io_streak).write(0);
            addr_of_mut!((*p).remounted).write(None);
            addr_of_mut!((*p).remounts).write(0);
            addr_of_mut!((*p).ordered).write(None);
            addr_of_mut!((*p).inspected).write(None);
            let conns = addr_of_mut!((*p).conns) as *mut Conn;
            for i in 0..CONN_MAX {
                conns.add(i).write(CONN0);
            }
            let dirs = addr_of_mut!((*p).dirs) as *mut Option<DirSlot>;
            for i in 0..DIRS {
                dirs.add(i).write(None);
            }
            addr_of_mut!((*p).dir_gen).write(0);
            addr_of_mut!((*p).waiting).write(None);
            addr_of_mut!((*p).turn).write(Turn::NOBODY);
        }
    }

    /// What the volume is, as far as the server knows: no mount is tried here.
    pub fn volume_state(&self) -> VolumeState {
        let card = self.medium.card();
        if !card.present {
            return VolumeState::NoCard;
        }
        if self.vol.is_some() {
            return VolumeState::Ok;
        }
        match self.refused {
            Some((g, e)) if g == card.generation => VolumeState::of(e),
            _ => VolumeState::Unmounted,
        }
    }

    /// Mounts when a card is up and not refused yet, then reports. Mounting only reads: a blank, foreign or damaged
    /// card is reported and left byte-identical (#836); the server stays up and answers every request with an error.
    pub fn probe(&mut self) -> VolumeState {
        let _ = self.volume();
        self.volume_state()
    }

    pub fn medium(&mut self) -> &mut M {
        &mut self.medium
    }
    pub fn mounted(&self) -> bool {
        self.vol.is_some()
    }
    /// Connections that hold a capability on the current mount.
    pub fn clients(&self) -> usize {
        self.conns.iter().filter(|c| c.used && c.cap.is_some()).count()
    }

    /// The volume, mounting it when a card is up and was not refused already.
    fn volume(&mut self) -> Result<&mut FsService<'m, B, FILES>, isize> {
        if self.vol.is_none() {
            let card = self.medium.card();
            if !card.present {
                return Err(err::ENODEV);
            }
            if let Some((g, e)) = self.refused
                && g == card.generation
            {
                return Err(errno(e.into()));
            }
            let (dev, token) = self.medium.attach().ok_or(err::ENODEV)?;
            match FsService::<B, FILES>::mount(dev, token) {
                Ok(v) => {
                    self.vol = Some(v);
                    self.mounted_gen = card.generation;
                    self.mounts = self.mounts.wrapping_add(1);
                    self.refused = None;
                }
                Err(e) => {
                    // Only reads happened: the card is untouched, and stays so until an explicit, owner-run format.
                    self.refused = Some((card.generation, e));
                    return Err(errno(e.into()));
                }
            }
        }
        self.vol.as_mut().ok_or(err::ENODEV)
    }

    /// Forgets that this card generation's mount was refused, so the next `probe` tries again. Only for a caller that
    /// has just provisioned the card (the bench image's explicit format, #840); nothing is mounted or written here.
    pub fn forget_refusal(&mut self) {
        self.refused = None;
    }

    /// A moment with no request waiting: one step of the mounted volume's background work (reads only). `true` when
    /// it did something. A device fault here counts like any other (the request path's streak logic sees it on the
    /// next request); nothing is mounted by it.
    pub fn idle(&mut self) -> bool {
        self.vol.as_mut().is_some_and(|v| v.idle_step().unwrap_or(false))
    }

    /// Flush the mounted volume for a power-off (#631). True when nothing is left unwritten (no volume: nothing is).
    pub fn sync_all(&mut self) -> bool {
        self.vol.as_mut().is_none_or(|v| v.sync().is_ok())
    }

    /// Drop the volume and everything granted on it, flushing what it can: nothing, when its card is not the one that is up
    /// (`Medium::attach`).
    fn drop_mount(&mut self) {
        if let Some(v) = self.vol.take() {
            let _ = v.unmount();
        }
        for c in self.conns.iter_mut() {
            c.cap = None;
            c.assets = None;
        }
        self.dirs = [None; DIRS];
    }

    /// `drop_mount` after repeated device faults, and let the driver re-probe.
    fn teardown(&mut self) {
        self.drop_mount();
        self.medium.failed();
    }

    /// The connection's slot index: found by its badge, taken at its first request (EMFILE when all `CONN_MAX` are in use).
    fn slot_of(&mut self, p: &Peer) -> Result<usize, isize> {
        if let Some(i) = self.conns.iter().position(|c| c.used && c.badge == p.badge) {
            return Ok(i);
        }
        let i = self.conns.iter().position(|c| !c.used).ok_or(err::EMFILE)?;
        self.conns[i] = Conn { used: true, badge: p.badge, ..CONN0 };
        Ok(i)
    }

    /// The connection's slot, with its capability on the current mount, granted now if needed.
    fn cap(&mut self, c: &Peer) -> Result<usize, isize> {
        let policy = self.policy.scope(c);
        let mounts = self.mounts;
        let live = |s: &Conn| s.used && s.badge == c.badge && s.cap.is_some() && s.mount == mounts;
        if let Some(i) = self.conns.iter().position(live) {
            if policy.is_none() && !self.conns[i].app.is_some() {
                return Err(err::EACCES);
            }
            self.volume()?;
            return Ok(i);
        }
        // who it is before anything else: a refused peer never takes one of the server's connection slots (rev-630d L5)
        let app = match policy {
            Some(_) => App::NONE,
            None => App::of(|out| self.medium.app_of(c.pid, out))?,
        };
        let too = self.policy.reads_too(c);
        let i = self.slot_of(c)?;
        let v = self.volume()?;
        let (cap, assets) = match policy {
            Some((prefix, rights)) => {
                let own = v.grant(prefix, rights).map_err(errno)?;
                match too.map(|t| v.grant(t, Rights::READ)).transpose() {
                    Ok(t) => (own, t),
                    Err(e) => {
                        let _ = v.revoke(own); // no half-granted connection
                        return Err(errno(e));
                    }
                }
            }
            None => {
                let data = app.grant(v).map_err(Fail::errno)?;
                match app.grant_assets(v) {
                    Ok(a) => (data, Some(a)),
                    Err(e) => {
                        let _ = v.revoke(data); // no half-granted connection
                        return Err(e.errno());
                    }
                }
            }
        };
        let mounts = self.mounts;
        let conn = &mut self.conns[i];
        (conn.cap, conn.assets, conn.mount, conn.app) = (Some(cap), assets, mounts, app);
        Ok(i)
    }

    /// One decoded request: the reply borrows only `scratch`.
    fn handle<'s>(&mut self, c: &Peer, req: Request<'_>, scratch: &'s mut Scratch) -> Result<Reply<'s>, isize> {
        if let Request::Card = req {
            let card = self.medium.card();
            return Ok(Reply::Card(Card {
                present: card.present,
                mounted: self.vol.is_some(),
                read_only: card.write_protected,
                capacity: card.sectors.saturating_mul(512),
            }));
        }
        lichen_abi::manifest::permits(c.caps, id::FS, op_of(&req), None)?;
        if let Request::Provision { .. } | Request::Check { .. } | Request::Generation = req {
            return self.maintain(c, req);
        }
        if let Request::Inspect { act } = req {
            return self.inspection(c, act).map(Reply::Inspected);
        }
        // a card that was probed again, or is gone, ends the mount it carried: ids of the old volume die with it
        let card = self.medium.card();
        if self.vol.is_some() && (!card.present || card.generation != self.mounted_gen) {
            self.drop_mount();
        }
        self.vet(c, &req)?;
        let i = self.cap(c)?;
        let faults = self.medium.faults();
        let r = self.op(i, req, scratch);
        if matches!(r, Err(Fail::Wait)) {
            self.search_step(c.badge);
        } else {
            self.note(r.as_ref().err().copied(), faults);
        }
        r.map_err(Fail::errno)
    }

    /// A change of `badge` waits: a step of the search, if it is its turn. A step that fails ends the waiting, and the change
    /// meets the same fault.
    fn search_step(&mut self, badge: u32) {
        if self.turn.is_of(badge) {
            let _ = self.vol.as_mut().map(|v| v.search_step());
        }
    }

    /// A policy peer's changes by name (`Policy::allows`), before anything touches the volume. An app has no policy
    /// scope: its two capabilities bound it.
    fn vet(&self, c: &Peer, req: &Request<'_>) -> Result<(), isize> {
        if self.policy.scope(c).is_none() {
            return Ok(());
        }
        // a request without a path (on a file id) needs no look: this role never gets an id
        let on_path = matches!(
            req,
            Request::Open { .. }
                | Request::Stat { .. }
                | Request::MkDir { .. }
                | Request::Rename { .. }
                | Request::Remove { .. }
                | Request::Sync
        );
        if on_path && self.policy.space_only(c) {
            return Err(err::EACCES);
        }
        let vol = |p| volume_path(p).map_err(Fail::errno);
        let change = match *req {
            Request::Open { path, flags } if flags & (open::WRITE | open::CREATE | open::TRUNC | open::APPEND) != 0 => {
                Change::Write(vol(path)?)
            }
            Request::Remove { path } => Change::Remove(vol(path)?),
            Request::Rename { from, to } => Change::Rename(vol(from)?, vol(to)?),
            Request::MkDir { .. } => Change::MkDir,
            _ => return Ok(()),
        };
        if self.policy.allows(c, change) {
            Ok(())
        } else {
            Err(err::EACCES)
        }
    }

    /// Book a request's outcome (`faults`: the medium's count before it): `IO_STREAK` device faults in a row drop the
    /// volume, within the remount limits; anything else ends the streak.
    fn note(&mut self, e: Option<Fail>, faults: u32) {
        let device = e == Some(Fail::Fs(FsError::Io)) && self.medium.faults() != faults;
        if !device {
            self.io_streak = 0;
            return;
        }
        self.io_streak += 1;
        let generation = self.medium.card().generation;
        if self.io_streak >= IO_STREAK && self.remounted != Some(generation) && self.remounts < REMOUNT_MAX {
            self.io_streak = 0;
            self.remounted = Some(generation);
            self.remounts += 1;
            self.teardown();
        }
    }

    fn op<'s>(&mut self, i: usize, req: Request<'_>, s: &'s mut Scratch) -> Result<Reply<'s>, Fail> {
        if let Request::Open { flags, .. } = req {
            self.room(i, quota::Table::of(flags))?;
        }
        let app = self.conns[i].app;
        let cap = self.conns[i].cap.as_ref().ok_or(Fail::Errno(err::EACCES))?;
        let assets = self.conns[i].assets.as_ref();
        let v = self.vol.as_mut().ok_or(Fail::Errno(err::ENODEV))?;
        let [first, second] = &mut s.paths;
        Ok(match req {
            Request::Open { path, flags } if flags & open::DIR != 0 => {
                let (ro, p) = app.route(assets.is_some(), path, first)?;
                let cap = pick(ro, cap, assets)?;
                if flags & !(open::DIR | open::READ) != 0 {
                    return Err(Fail::Errno(err::EINVAL));
                }
                if v.stat(cap, p)?.kind != crate::FileKind::Dir {
                    return Err(Fail::Errno(err::ENOTDIR));
                }
                let id = dir_open(&mut self.dirs, &mut self.dir_gen, i as u8, p)?;
                Reply::Opened { file: id }
            }
            Request::Open { path, flags } => {
                let (ro, p) = app.route(assets.is_some(), path, first)?;
                let mode = open_mode(flags)?;
                ready(mode != OpenMode::Read && v.must_wait(p, true))?;
                let h = v.open(pick(ro, cap, assets)?, p, mode)?;
                Reply::Opened { file: h.to_raw() }
            }
            Request::Close { file } if file & DIR_BIT != 0 => {
                let d = dir_slot(&self.dirs, i, file)?;
                self.dirs[d] = None;
                Reply::Closed
            }
            Request::Close { file } => {
                let h = handle(file)?;
                ready(v.must_wait_file(h, false))?;
                either!(cap, assets, |c| v.close(c, h))?;
                Reply::Closed
            }
            Request::Read { file, len } => {
                let buf = &mut s.data[..len as usize];
                let h = handle(file)?;
                ready(v.must_wait_file(h, false))?;
                let n = either!(cap, assets, |c| v.read(c, h, buf))?;
                Reply::Data { data: &s.data[..n] }
            }
            Request::Write { file, data } => {
                let h = handle(file)?;
                ready(v.must_wait_file(h, true))?;
                let n = either!(cap, assets, |c| v.write(c, h, data))?;
                Reply::Written { len: n as u16 }
            }
            Request::Seek { file, whence, offset } => {
                let to = match whence {
                    Whence::Set => SeekFrom::Start(u64::try_from(offset).map_err(|_| Fail::Errno(err::EINVAL))?),
                    Whence::Cur => SeekFrom::Current(offset),
                    Whence::End => SeekFrom::End(offset),
                };
                let h = handle(file)?;
                ready(v.must_wait_file(h, false))?;
                Reply::Sought { pos: either!(cap, assets, |c| v.seek(c, h, to))? }
            }
            Request::Stat { path } => {
                let (ro, p) = app.route(assets.is_some(), path, first)?;
                let st = v.stat(pick(ro, cap, assets)?, p)?;
                let kind = if st.kind == crate::FileKind::Dir { FileKind::Dir } else { FileKind::File };
                Reply::Stat(Stat { kind, size: st.size, mtime: 0 })
            }
            Request::ReadDir { dir } => {
                let d = dir_slot(&self.dirs, i, dir)?;
                let Some(slot) = self.dirs[d].as_mut() else { return Err(Fail::Errno(err::EBADF)) };
                let Some(cursor) = slot.cursor else { return Ok(Reply::Entry(None)) };
                let path = core::str::from_utf8(&slot.path[..slot.len as usize]).map_err(|_| Fail::Errno(err::EIO))?;
                // a listing of the assets or the packages was opened with the second capability
                let ro =
                    if app.is_some() { path.starts_with("/apps/") } else { assets.is_some() && app::in_packages(path) };
                let got = v.readdir_from(pick(ro, cap, assets)?, path, cursor, &mut slot.place, &mut s.entry)?;
                slot.cursor = got.next;
                if got.count == 0 {
                    slot.cursor = None;
                    return Ok(Reply::Entry(None));
                }
                let e = &s.entry[0];
                let (name, truncated) = fs::fit_name(e.name());
                let kind = if e.kind == crate::FileKind::Dir { FileKind::Dir } else { FileKind::File };
                Reply::Entry(Some(DirEntry { name, kind, size: e.size, truncated }))
            }
            Request::MkDir { path } => {
                let (ro, p) = app.route(assets.is_some(), path, first)?;
                let cap = pick(ro, cap, assets)?;
                // one that is there already needs nothing: programs ask for their folders at every start
                ready(v.must_wait(p, true) && v.stat(cap, p).is_err())?;
                v.mkdir(cap, p)?;
                Reply::Made
            }
            Request::Rename { from, to } => {
                let ((ro_a, a), (ro_b, b)) =
                    (app.route(assets.is_some(), from, first)?, app.route(assets.is_some(), to, second)?);
                if ro_a != ro_b {
                    return Err(Fail::Errno(err::EACCES)); // never across the two scopes
                }
                ready(v.must_wait(a, true))?;
                v.rename(pick(ro_a, cap, assets)?, a, b)?;
                Reply::Renamed
            }
            Request::Remove { path } => {
                let (ro, p) = app.route(assets.is_some(), path, first)?;
                let cap = pick(ro, cap, assets)?;
                ready(v.must_wait(p, false) && v.stat(cap, p).is_ok())?;
                v.remove(cap, p)?;
                Reply::Removed
            }
            Request::Sync => {
                ready(v.must_wait_all(cap))?;
                v.sync_as(cap)?;
                Reply::Synced
            }
            // The free room of the volume the path is on, from the count the engine already has: the request never
            // scans (a FAT count is found by an idle step, a LittleFS one by its pre-walk), so while it is unknown the
            // answer is EAGAIN. Blocks are 512-byte sectors of that volume.
            Request::StatFs { path } => {
                let (ro, p) = app.route(assets.is_some(), path, first)?;
                let Some((free, total)) = v.known_space(pick(ro, cap, assets)?, p)? else {
                    return Err(Fail::Errno(err::EAGAIN));
                };
                Reply::StatFs(FsStat {
                    block_size: SECTOR_BYTES as u32,
                    blocks: total / SECTOR_BYTES,
                    free: (free / SECTOR_BYTES).min(total / SECTOR_BYTES),
                })
            }
            // CARD, PROVISION and CHECK are answered before the connection's capability is looked at (`handle`)
            Request::Card
            | Request::Provision { .. }
            | Request::Check { .. }
            | Request::Generation
            | Request::Inspect { .. } => return Err(Fail::Errno(err::ENOTSUP)),
        })
    }
}

/// The capability for a routed path: the second, read-only one (`ro`), or the first. A peer without a second has none to
/// give; its paths never route to `true`.
fn pick<'c>(ro: bool, cap: &'c Capability, assets: Option<&'c Capability>) -> Result<&'c Capability, Fail> {
    if ro {
        assets.ok_or(Fail::Errno(err::EACCES))
    } else {
        Ok(cap)
    }
}

/// An op on an open handle: the handle belongs to whichever capability opened it (the engine answers `BadHandle` to
/// the other), so the app's own is tried first and its assets one second.
macro_rules! either {
    ($cap:expr, $assets:expr, |$c:ident| $e:expr) => {{
        let first = {
            let $c = $cap;
            $e
        };
        match (first, $assets) {
            (Err(FsError::BadHandle), Some($c)) => $e,
            (r, _) => r,
        }
    }};
}
use either;

/// The unit `StatFs` counts in.
const SECTOR_BYTES: u64 = 512;

/// An op's failure: the engine's, or a protocol errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fail {
    Fs(FsError),
    Errno(isize),
    /// Nothing was done yet: the volume still looks for free blocks (`Turn`), and the caller asks again.
    Wait,
}
impl Fail {
    fn errno(self) -> isize {
        match self {
            Fail::Fs(e) => errno(e),
            Fail::Errno(n) => n,
            Fail::Wait => err::EINPROGRESS,
        }
    }
}
impl From<FsError> for Fail {
    fn from(e: FsError) -> Self {
        Fail::Fs(e)
    }
}

/// Goes on with a change, or not yet.
fn ready(must_wait: bool) -> Result<(), Fail> {
    if must_wait {
        Err(Fail::Wait)
    } else {
        Ok(())
    }
}

/// Who does the next step of the search that changes wait for. Always the same one, as long as it asks: each asks again as
/// soon as it is answered, and a read that is behind all of them in the queue must wait for one step and not for one each.
struct Turn {
    whose: u32,
    /// Requests of others since it asked last. As many as there can be connections: it is gone.
    others: u8,
}
impl Turn {
    const NOBODY: Self = Turn { whose: 0, others: CONN_MAX as u8 };

    fn is_of(&mut self, badge: u32) -> bool {
        let gone = usize::from(self.others) >= CONN_MAX;
        let mine = gone || self.whose == badge;
        (self.whose, self.others) = if mine { (badge, 0) } else { (self.whose, self.others + 1) };
        mine
    }
}

fn op_of(r: &Request) -> u16 {
    match r {
        Request::Open { .. } => fs::op::OPEN,
        Request::Close { .. } => fs::op::CLOSE,
        Request::Read { .. } => fs::op::READ,
        Request::Write { .. } => fs::op::WRITE,
        Request::Seek { .. } => fs::op::SEEK,
        Request::Stat { .. } => fs::op::STAT,
        Request::ReadDir { .. } => fs::op::READDIR,
        Request::MkDir { .. } => fs::op::MKDIR,
        Request::Rename { .. } => fs::op::RENAME,
        Request::Remove { .. } => fs::op::REMOVE,
        Request::StatFs { .. } => fs::op::STATFS,
        Request::Card => fs::op::CARD,
        Request::Sync => fs::op::SYNC,
        Request::Provision { .. } => fs::op::PROVISION,
        Request::Generation => fs::op::GENERATION,
        Request::Check { .. } => fs::op::CHECK,
        Request::Inspect { .. } => fs::op::INSPECT,
    }
}

/// The volume path of an app path under `MOUNT`.
fn volume_path(p: &str) -> Result<&str, Fail> {
    match p.strip_prefix(MOUNT) {
        Some("") => Ok("/"),
        Some(rest) if rest.starts_with('/') => Ok(rest),
        _ => Err(Fail::Errno(err::ENOENT)),
    }
}

/// OPEN's flags as a lichen-fs mode. The combinations the engine has: READ; READ|WRITE (existing, no truncation);
/// WRITE|CREATE|TRUNC; WRITE|CREATE|APPEND (APPEND alone implies CREATE in the engine, so it needs CREATE here). Any
/// other combination is EINVAL rather than a mode the app did not ask for.
fn open_mode(flags: u32) -> Result<OpenMode, Fail> {
    const R: u32 = open::READ;
    const W: u32 = open::WRITE;
    const C: u32 = open::CREATE;
    const T: u32 = open::TRUNC;
    const A: u32 = open::APPEND;
    match flags {
        R => Ok(OpenMode::Read),
        f if f == R | W => Ok(OpenMode::Update),
        f if f == W | C | T => Ok(OpenMode::Create),
        f if f == W | C | A => Ok(OpenMode::Append),
        _ => Err(Fail::Errno(err::EINVAL)),
    }
}

fn handle(file: u32) -> Result<FileHandle, Fail> {
    FileHandle::from_raw(file).ok_or(Fail::Errno(err::EBADF))
}

fn dir_open(dirs: &mut [Option<DirSlot>; DIRS], gen_no: &mut u8, conn: u8, path: &str) -> Result<u32, Fail> {
    let d = dirs.iter().position(|s| s.is_none()).ok_or(Fail::Errno(err::EMFILE))?;
    *gen_no = gen_no.wrapping_add(1);
    let mut slot = DirSlot {
        conn,
        gen_no: *gen_no,
        path: [0; PATH_MAX],
        len: path.len() as u8,
        cursor: Some(0),
        place: Place::none(),
    };
    slot.path.get_mut(..path.len()).ok_or(Fail::Errno(err::ENAMETOOLONG))?.copy_from_slice(path.as_bytes());
    dirs[d] = Some(slot);
    Ok(DIR_BIT | (*gen_no as u32) << 8 | d as u32)
}

fn dir_slot(dirs: &[Option<DirSlot>; DIRS], conn: usize, id: u32) -> Result<usize, Fail> {
    let d = (id & 0xFF) as usize;
    match dirs.get(d) {
        Some(Some(s)) if id & DIR_BIT != 0 && id >> 8 & 0xFF == s.gen_no as u32 && s.conn as usize == conn => Ok(d),
        _ => Err(Fail::Errno(err::EBADF)),
    }
}

/// lichen-fs's refusals as errnos (Linux numbers, `lichen_abi::err`).
pub const fn errno(e: FsError) -> isize {
    match e {
        FsError::Denied => err::EACCES,
        FsError::BadPath | FsError::Invalid => err::EINVAL,
        FsError::NotFound => err::ENOENT,
        FsError::Exists => err::EEXIST,
        FsError::NotADirectory => err::ENOTDIR,
        FsError::IsADirectory => err::EISDIR,
        FsError::NotEmpty => err::ENOTEMPTY,
        FsError::NoSpace => err::ENOSPC,
        FsError::TooFar => err::E2BIG,
        FsError::InProgress => err::EINPROGRESS,
        FsError::ReadOnly => err::EROFS,
        FsError::NameTooLong => err::ENAMETOOLONG,
        FsError::TooManyOpen => err::EMFILE,
        FsError::BadHandle => err::EBADF,
        FsError::Corrupt | FsError::Io => err::EIO,
        FsError::Unsupported => err::ENOTSUP,
    }
}

/// The header an error reply carries when the request's own could not be read: the client refuses it (transaction
/// mismatch) instead of waiting for an answer that never comes.
const BLIND: Header =
    Header { service: id::FS, version: fs::VERSION, kind: Kind::Request, op: 0, len: 0, txn: 0, status: 0 };

/// Answer the request in `buf[..len]` with error `code` without looking at it further (a request that carried a handle):
/// the reply's length, in `buf`.
pub fn refuse(buf: &mut [u8; MSG_MAX], len: usize, code: isize) -> usize {
    let seen = buf.get(..len).map_or(BLIND, |m| Header::peek(m).unwrap_or_else(|_| salvage(m)));
    encode_error(&Header { version: fs::VERSION, kind: Kind::Request, ..seen }, code, buf).unwrap_or(0)
}

/// The header for an error reply to a message whose own header did not check (a version we do not speak, a bad kind):
/// the transaction id and op are read from where they would be, so the client's reply check still matches its request.
fn salvage(msg: &[u8]) -> Header {
    let word = |at: usize| msg.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes);
    let op = msg.get(4..6).and_then(|b| b.try_into().ok()).map(u16::from_le_bytes);
    Header { op: op.unwrap_or(0), txn: word(8).unwrap_or(0), ..BLIND }
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize, B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token>>
    Server<'m, M, P, FILES, B>
{
    /// The connection with `badge` closed (its process ended: the PEER_CLOSED notice): its capability is revoked, which
    /// closes its files, and its directories go. False: a file of it did not close, so its last writes may be missing.
    pub fn closed(&mut self, badge: u32) -> bool {
        let Some(i) = self.conns.iter().position(|c| c.used && c.badge == badge) else { return true };
        let cap = self.conns[i].cap.take();
        let assets = self.conns[i].assets.take();
        self.conns[i] = CONN0;
        for d in self.dirs.iter_mut() {
            if d.is_some_and(|s| s.conn as usize == i) {
                *d = None;
            }
        }
        // A failed close leaves its slot to the engine's next sync (lichen-fs `reclaim`); a failing device shows in the
        // callers' requests, which `note` books.
        let Some(v) = self.vol.as_mut() else { return true };
        let mut ok = true;
        // Both, whatever the first one says: `all` would stop there and leave the files of the other open for good.
        for c in [cap, assets].into_iter().flatten() {
            if v.revoke(c).is_err() {
                ok = false;
            }
        }
        ok
    }

    /// Some PEER_CLOSED notices were lost (PEER_LOST): the table cannot tell which connections are alive, so it fails
    /// closed: every connection, file and directory goes. A live client's next request takes a new slot and capability,
    /// and its old ids answer EBADF, which is what a restarted server would say too. How many connections had a file that
    /// did not close.
    pub fn lost(&mut self) -> usize {
        let mut failed = 0;
        for i in 0..CONN_MAX {
            if let Some(b) = self.conns[i].used.then_some(self.conns[i].badge) {
                failed += usize::from(!self.closed(b));
            }
        }
        failed
    }

    /// One request in `buf[..len]` from `peer`: the reply message (a result or an error, whatever the request was) is
    /// written into `buf` and its length returned. 0: even an error reply did not encode (never for a valid buffer).
    pub fn serve(&mut self, peer: &Peer, buf: &mut [u8; MSG_MAX], len: usize) -> usize {
        match self.call_in(peer, buf, len, &mut Scratch::new()) {
            Ok(n) => n,
            Err((h, e)) => encode_error(&h, e, buf).unwrap_or(0),
        }
    }

    fn call_in(
        &mut self,
        c: &Peer,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        s: &mut Scratch,
    ) -> Result<usize, (Header, isize)> {
        let Some(msg) = buf.get(..len) else { return Err((BLIND, err::EINVAL)) };
        let seen = Header::peek(msg).unwrap_or_else(|_| salvage(msg));
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            // the error goes out at a version we speak and as the answer to a request, whatever the message claimed
            Ok(_) => return Err((Header { version: fs::VERSION, kind: Kind::Request, ..seen }, err::EPROTO)),
            Err(e) => return Err((Header { version: fs::VERSION, kind: Kind::Request, ..seen }, e.errno())),
        };
        let reply = self.handle(c, req, s).map_err(|e| (h, e))?;
        encode_at(&reply, h.version, h.txn, buf).map_err(|e| (h, e.errno()))
    }
}

mod app;
mod inspect;
mod job;
mod maint;
mod quota;
#[cfg(test)]
mod tests;
