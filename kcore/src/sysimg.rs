//! The system image table (#782, ADR-001 section 3): what the kernel may start from the bundle in its own slot, and
//! the only source of those images' rights. Pure logic: the kernel reads the flash, this module checks the bytes.
//!
//! # Binary table format (version 1, all integers little endian)
//!
//! The generator (build tooling) writes it, the kernel embeds it (`include_bytes!`) as its `SYSTEM_IMAGES`. A
//! prod build without stand-in images embeds a header with `count` 0.
//!
//! ```text
//! header, 12 bytes
//!   0  magic      [u8; 4]  "LSIT"
//!   4  version    u16      1
//!   6  count      u16      entries, at most MAX_ENTRIES
//!   8  entry_len  u16      84 (ENTRY_LEN); a different size is refused
//!   10 reserved   u16      0
//! entries, count * 84 bytes, right after the header
//!   0  name       [u8; 16] UTF-8, NUL padded, no inner NUL, not empty
//!   16 offset     u32      image start, in bytes from the start of the bundle
//!   20 length     u32      image length in bytes, not 0
//!   24 sha256     [u8; 32] of exactly those `length` bytes
//!   56 role       u8       0 CoreApp, 1 Service
//!   57 place      u8       link place: system window (1), below palloc::SYS_PLACES; a core app takes one of `CORE_APP_PLACES`, a service any other
//!   58 service    u16      the service id for role 1; 0 for role 0
//!   60 caps       u32      the capabilities the process gets (no manifest cut: the entry is the grant)
//!   64 services   u32      the service mask it may connect to
//!   68 heap_max   u32
//!   72 shm_max    u32
//!   76 handles    u16
//!   78 cpu_permille u16
//!   80 restart    u8       0 Never, 1 Backoff (restart.rs)
//!   81 window     u8       0 the app link window (role 0 only), 1 the system window (role 1 only, ADR Q2)
//!   82 reserved   [u8; 2]  0
//! ```
//!
//! Every field is checked on parse: unknown enum bytes, nonzero reserved bytes, a name that is not UTF-8, an `offset + length` that wraps, a service
//! role without an id or a core app with one, two entries with the same name, place (per window) or service id, and
//! a table whose length is not exactly `12 + count * 84` are all refused. The table has no checksum of its own: it is
//! compiled into the kernel, and each image's SHA-256 is what `verify` checks before the image runs (invariant 1).
use lichen_abi::manifest::{Limits, Manifest};

pub const MAGIC: [u8; 4] = *b"LSIT";
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 12;
pub const ENTRY_LEN: usize = 84;
/// Entries at most (the kernel's process table is smaller still).
pub const MAX_ENTRIES: usize = 16;
pub const NAME_LEN: usize = 16;

/// What an image is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A core app (#711): started by the kernel, no service id.
    CoreApp,
    /// The process behind service id `n` (bound with `Router::bind_service`).
    Service(u16),
}

/// The system places a core app may take (#814): S2 (64 KiB), S3 (32 KiB), S4 and S6 (16 KiB), one per `procman::CORE_APPS`. A place is one physical text
/// and data region, so two images can never share one (`Duplicate`); the split keeps services (fs S0, gfx S1, net S7, a spare S5; the
/// bench stand-ins use S5 and S7) and core apps out of each other's places, so adding a core app cannot collide with a service.
pub const CORE_APP_PLACES: [u8; 4] = [2, 3, 4, 6];
const _: () = assert!(CORE_APP_PLACES.len() == crate::procman::CORE_APPS.len(), "one place per core app");

/// What the kernel does when the process ends (restart.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    Never,
    Backoff,
}

/// The link window an image's place indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// `life::link_slot`'s places.
    App,
    /// `elf::system_slot`'s places (ADR Q2).
    System,
}

/// One table entry: everything the image runs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysImage<'a> {
    pub name: &'a str,
    pub offset: u32,
    pub length: u32,
    pub sha256: [u8; 32],
    pub role: Role,
    pub window: Window,
    pub place: u8,
    pub caps: u32,
    pub services: u32,
    pub limits: Limits,
    pub restart: Restart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableError {
    /// Shorter than the header, or not exactly header plus entries.
    Size,
    Magic,
    Version,
    /// `entry_len` is not `ENTRY_LEN`, or `count` is past `MAX_ENTRIES`.
    Shape,
    /// A reserved byte is not 0.
    Reserved,
    /// An unknown role, restart or window byte, or a role/service id mismatch.
    Field,
    /// An empty or non-UTF-8 name, or a zero length.
    Name,
    /// The role does not fit the window (both roles run in the system window), the place is past `palloc::SYS_PLACES`,
    /// or the role does not fit the place (a core app outside `CORE_APP_PLACES`, a service inside it, #814).
    Place,
    /// More `Service` entries than the process table has service indices (`procman::SERVICE_SLOTS`).
    Services,
    /// `offset + length` wraps a u32.
    Range,
    /// Two entries share a name, a place in one window, or a service id.
    Duplicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The entry's range is not inside the bundle.
    Range,
    /// The bytes' SHA-256 is not the entry's.
    Hash,
    /// The image's `.lichen.manifest` differs from the entry (name, caps, services or limits).
    Manifest,
}

/// A parsed table. Entries are decoded on access, so no copy of the bytes is kept.
#[derive(Clone, Copy, Debug)]
pub struct SysTable<'a> {
    bytes: &'a [u8],
    count: usize,
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl<'a> SysTable<'a> {
    /// The empty table (no stand-in images in prod, no bundle).
    pub const EMPTY: SysTable<'static> = SysTable { bytes: &[], count: 0 };

    /// Parse and fully validate `bytes` (every entry, so `get` cannot fail on a parsed table).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, TableError> {
        let h = bytes.get(..HEADER_LEN).ok_or(TableError::Size)?;
        if h[..4] != MAGIC {
            return Err(TableError::Magic);
        }
        if u16_at(h, 4) != VERSION {
            return Err(TableError::Version);
        }
        let (count, entry_len) = (u16_at(h, 6) as usize, u16_at(h, 8) as usize);
        if entry_len != ENTRY_LEN || count > MAX_ENTRIES {
            return Err(TableError::Shape);
        }
        if u16_at(h, 10) != 0 {
            return Err(TableError::Reserved);
        }
        if bytes.len() != HEADER_LEN + count * ENTRY_LEN {
            return Err(TableError::Size);
        }
        let t = SysTable { bytes, count };
        let (mut services, mut cores) = (0, 0);
        for i in 0..count {
            let e = t.decode(i)?;
            services += matches!(e.role, Role::Service(_)) as usize;
            cores += matches!(e.role, Role::CoreApp) as usize;
            if services > crate::procman::SERVICE_SLOTS || cores > crate::procman::CORE_APPS.len() {
                return Err(TableError::Services);
            }
            for j in 0..i {
                let o = t.decode(j)?;
                let same_service = matches!((e.role, o.role), (Role::Service(a), Role::Service(b)) if a == b);
                if e.name == o.name || (e.window == o.window && e.place == o.place) || same_service {
                    return Err(TableError::Duplicate);
                }
            }
        }
        Ok(t)
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Entry `i`.
    pub fn get(&self, i: usize) -> Option<SysImage<'a>> {
        if i < self.count {
            self.decode(i).ok()
        } else {
            None
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = SysImage<'a>> + '_ {
        (0..self.count).filter_map(|i| self.get(i))
    }

    fn decode(&self, i: usize) -> Result<SysImage<'a>, TableError> {
        let at = HEADER_LEN + i * ENTRY_LEN;
        let e = &self.bytes[at..at + ENTRY_LEN];
        let raw = &e[..NAME_LEN];
        let n = raw.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
        if n == 0 || raw[n..].iter().any(|&b| b != 0) {
            return Err(TableError::Name);
        }
        let name = core::str::from_utf8(&raw[..n]).map_err(|_| TableError::Name)?;
        let (offset, length) = (u32_at(e, 16), u32_at(e, 20));
        offset.checked_add(length).ok_or(TableError::Range)?;
        if length == 0 {
            return Err(TableError::Name);
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&e[24..56]);
        let service = u16_at(e, 58);
        let role = match (e[56], service) {
            (0, 0) => Role::CoreApp,
            (1, s) if s != 0 && s < crate::svcsup::CORE_KEY => Role::Service(s),
            _ => return Err(TableError::Field),
        };
        let restart = match e[80] {
            0 => Restart::Never,
            1 => Restart::Backoff,
            _ => return Err(TableError::Field),
        };
        let window = match e[81] {
            0 => Window::App,
            1 => Window::System,
            _ => return Err(TableError::Field),
        };
        if e[82] != 0 || e[83] != 0 {
            return Err(TableError::Reserved);
        }
        // both roles run in the system window; the places are split by role (#814). The core apps' own process indices
        // 0-3 (`procman::CORE_APPS`) are the supervisor's, not a place.
        let core_place = CORE_APP_PLACES.contains(&e[57]);
        let place_ok = window == Window::System
            && (e[57] as usize) < crate::palloc::SYS_PLACES
            && core_place == matches!(role, Role::CoreApp);
        if !place_ok {
            return Err(TableError::Place);
        }
        let limits = Limits {
            heap_max: u32_at(e, 68),
            shm_max: u32_at(e, 72),
            handles: u16_at(e, 76),
            cpu_permille: u16_at(e, 78),
        };
        Ok(SysImage {
            name,
            offset,
            length,
            sha256,
            role,
            window,
            place: e[57],
            caps: u32_at(e, 60),
            services: u32_at(e, 64),
            limits,
            restart,
        })
    }
}

/// The bundle's first 12 bytes (build tooling `tools/sysbundle.py`, read by bench/src/bundle.rs): "LSYB", u16 version 1,
/// u16 image count, u32 total length (header block included). The rest of the 4 KiB header block is 0xFF.
pub const BUNDLE_MAGIC: [u8; 4] = *b"LSYB";
pub const BUNDLE_VERSION: u16 = 1;
/// Where the bundle starts inside a kernel slot (ADR-001 Q1) and how big its header block is.
pub const BUNDLE_OFFSET: u32 = 0x4_0000;
pub const BUNDLE_HEADER: usize = 0x1000;

/// Whether `head` (the first bytes at `BUNDLE_OFFSET`) is the header of the bundle the kernel's table describes:
/// `Some(total length)`. Erased flash (0xFF), zeros, another version, a length below the header block or past `room`
/// (this slot's own room), and an image count other than the table's `images` are all "no bundle": no services, never
/// a fault, and a stale bundle from another build is not read.
pub fn bundle_len(head: &[u8], room: u32, images: usize) -> Option<u32> {
    let h = head.get(..12)?;
    if h[..4] != BUNDLE_MAGIC || u16::from_le_bytes([h[4], h[5]]) != BUNDLE_VERSION {
        return None;
    }
    let (count, total) = (u16::from_le_bytes([h[6], h[7]]) as usize, u32::from_le_bytes([h[8], h[9], h[10], h[11]]));
    (count == images && total >= BUNDLE_HEADER as u32 && total <= room).then_some(total)
}

impl SysImage<'_> {
    /// `verify` for image bytes already read (the kernel reads one image from flash at a time): length and SHA-256.
    pub fn verify_bytes(&self, img: &[u8]) -> Result<(), VerifyError> {
        if img.len() != self.length as usize {
            return Err(VerifyError::Range);
        }
        if crate::sha::sha256_parts(&[img]) != self.sha256 {
            return Err(VerifyError::Hash);
        }
        Ok(())
    }

    /// What the process runs with: the entry only, never its manifest (invariant 2, ADR section 6).
    pub fn grant(&self) -> crate::grant::Grant {
        crate::grant::Grant {
            origin: lichen_abi::manifest::Origin::System,
            caps: self.caps,
            limits: self.limits,
            services: self.services,
        }
    }

    /// This image's bytes inside `bundle`, bounds checked (a stale or short bundle gives `Range`, never a fault).
    pub fn bytes<'b>(&self, bundle: &'b [u8]) -> Result<&'b [u8], VerifyError> {
        let end = (self.offset as usize).checked_add(self.length as usize).ok_or(VerifyError::Range)?;
        bundle.get(self.offset as usize..end).ok_or(VerifyError::Range)
    }

    /// The bundle's bytes for this entry, if their SHA-256 is the entry's (invariant 1): the only way to get an image
    /// the kernel may start.
    pub fn verify<'b>(&self, bundle: &'b [u8]) -> Result<&'b [u8], VerifyError> {
        let img = self.bytes(bundle)?;
        if crate::sha::sha256_parts(&[img]) != self.sha256 {
            return Err(VerifyError::Hash);
        }
        Ok(img)
    }

    /// The image's own manifest must say what the entry says: rights come from the entry only, so a difference means
    /// the wrong image (or a stale table) and the image is refused.
    pub fn check_manifest(&self, m: &Manifest) -> Result<(), VerifyError> {
        let ml = m.limits();
        let same = m.name == self.name
            && m.caps == self.caps
            && m.services == self.services
            && ml.heap_max == self.limits.heap_max
            && ml.shm_max == self.limits.shm_max
            && ml.handles == self.limits.handles
            && ml.cpu_permille == self.limits.cpu_permille;
        same.then_some(()).ok_or(VerifyError::Manifest)
    }
}

#[cfg(test)]
mod tests;
