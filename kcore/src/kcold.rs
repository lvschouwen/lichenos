//! Cold kernel code in PSRAM (#793, W2-c in `docs/psram-architecture.md`): the kernel's rarely run paths (the C6
//! manager's writer, the bundle verify path, the ROM-loader framing) live in KCOLD (`palloc::KCOLD`, 256 KiB, one NAPOT
//! M-mode entry that is R+X and never W, `pma::kcold_entry`) instead of the SRAM LOAD window. Pure logic: the blob
//! format, the verify-then-copy-then-verify install, and the call table, so every refusal runs on the host.
//!
//! - **Blob** (`parse`): a 256-byte header, then the body. Header: magic `LKCD`, format version, entry count, body
//!   length, the SHA-256 of the header and the body, and a table of entry offsets into the body. Entries are halfword aligned and lie
//!   inside the body; the body fits KCOLD. The blob is refused whole on any other shape.
//! - **Install** (`Table::install`): the blob is verified (SHA-256) where it came from, copied into the region while it
//!   is still writable, and the copy is verified again (a PSRAM write that did not stick, or a copy from the wrong
//!   place, is caught before the first call). Only then does the kernel lock the region R+X (`pma::kcold_entry`); an
//!   M-mode write fails after that (W^X), so there is nothing to verify later. A failed install leaves the table empty.
//! - **Calls** go through `Table::addr(id)`: None before a successful install, for an id past the table, and after
//!   `fail_closed`. The kernel's trampoline turns None into an error (ENOTREADY), never into a jump to address 0, so a
//!   call before install fails safely. Nothing else holds a KCOLD address (`check_image` refuses a direct call from
//!   resident code).

/// `LKCD` as a little-endian word.
pub const MAGIC: u32 = u32::from_le_bytes(*b"LKCD");
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 256;
/// Where the blob sits in a kernel slot: the top of the 2 MiB slot, clear of the kernel image (below 0x4_0000) and the
/// bundle (`sysimg::BUNDLE_OFFSET` up to here, so the bundle's room ends here). Header and body, at most
/// `HEADER_LEN + BODY_MAX` bytes: 0x1B_F000 + 0x4_0100 is inside the slot.
pub const SLOT_OFFSET: u32 = 0x1B_F000;
const _: () = assert!(SLOT_OFFSET as usize + HEADER_LEN + BODY_MAX <= 0x20_0000, "the blob runs past the kernel slot");
const _: () = assert!(SLOT_OFFSET > crate::sysimg::BUNDLE_OFFSET, "the blob must lie above the bundle");

/// Entries a blob may name (ids are indices).
pub const MAX_ENTRIES: usize = 32;
/// The table word of an id this image has no cold function for (ids are fixed in the source, which functions exist
/// depends on the profile): never callable.
pub const ABSENT: u32 = u32::MAX;
/// The body must fit the region after the header is kept out of it: KCOLD holds the body only.
pub const BODY_MAX: usize = crate::palloc::KCOLD.1;

const OFF_VERSION: usize = 4;
const OFF_ENTRIES: usize = 6;
const OFF_BODY_LEN: usize = 8;
const OFF_SHA: usize = 16;
const OFF_TABLE: usize = 48;
const _: () = assert!(OFF_TABLE + 4 * MAX_ENTRIES <= HEADER_LEN);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than its header, wrong magic, version or reserved bytes.
    Header,
    /// More entries than `MAX_ENTRIES`, or none.
    Entries,
    /// The body is empty, longer than the region, or not the length the header says.
    Length,
    /// An entry offset outside the body or not halfword aligned.
    Offset,
    /// The SHA-256 differs.
    Hash,
    /// The region is not exactly the blob's size class (the destination slice is too short).
    Region,
    /// The copy in the region does not match the blob.
    Copy,
    /// Already installed: one install per boot.
    Installed,
}

/// A parsed, verified blob.
#[derive(Clone, Copy, Debug)]
pub struct Blob<'a> {
    pub body: &'a [u8],
    entries: [u32; MAX_ENTRIES],
    n: usize,
}

impl Blob<'_> {
    pub fn entries(&self) -> &[u32] {
        &self.entries[..self.n]
    }
}

/// The header's own checks (shape, counts, offsets against the body length it names); the hash is checked with the body.
fn parse_header(head: &[u8]) -> Result<([u32; MAX_ENTRIES], usize, usize), Error> {
    if head.len() < HEADER_LEN {
        return Err(Error::Header);
    }
    let w = |o: usize| u32::from_le_bytes([head[o], head[o + 1], head[o + 2], head[o + 3]]);
    let h = |o: usize| u16::from_le_bytes([head[o], head[o + 1]]);
    if w(0) != MAGIC || h(OFF_VERSION) != VERSION {
        return Err(Error::Header);
    }
    let n = h(OFF_ENTRIES) as usize;
    if n == 0 || n > MAX_ENTRIES {
        return Err(Error::Entries);
    }
    let len = w(OFF_BODY_LEN) as usize;
    // bytes past the table are reserved zeros: a header is exactly what it says
    if head[OFF_TABLE + 4 * n..HEADER_LEN].iter().any(|&b| b != 0) || head[12..OFF_SHA].iter().any(|&b| b != 0) {
        return Err(Error::Header);
    }
    if len == 0 || len > BODY_MAX {
        return Err(Error::Length);
    }
    let mut entries = [0u32; MAX_ENTRIES];
    for (i, e) in entries[..n].iter_mut().enumerate() {
        *e = w(OFF_TABLE + 4 * i);
        if *e != ABSENT && (*e as usize >= len || *e % 2 != 0) {
            return Err(Error::Offset);
        }
    }
    Ok((entries, n, len))
}

/// Parse and verify `bytes` (header + body).
pub fn parse(bytes: &[u8]) -> Result<Blob<'_>, Error> {
    let (entries, n, len) = parse_header(bytes)?;
    if bytes.len() != HEADER_LEN + len {
        return Err(Error::Length);
    }
    let body = &bytes[HEADER_LEN..];
    if digest(&bytes[..HEADER_LEN], body).as_slice() != &bytes[OFF_SHA..OFF_SHA + 32] {
        return Err(Error::Hash);
    }
    Ok(Blob { body, entries, n })
}

/// A header the image's descriptor vouches for, before its body is read: how the kernel installs without a staging
/// copy. The header is read from the slot (256 bytes), `plan` checks it against the descriptor, the body is read straight
/// into the writable region, and `verify_placed` hashes the bytes where they now sit (through the uncached alias, so a PSRAM
/// write that did not stick is caught) before the region is locked.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    entries: [u32; MAX_ENTRIES],
    n: usize,
    body_len: usize,
}

impl Plan {
    pub fn body_len(&self) -> usize {
        self.body_len
    }
}

/// Check `head` (the first `HEADER_LEN` bytes of the slot blob) against the descriptor: the blob length the image names must
/// be exactly this header plus the body length the header names.
pub fn plan(desc: &Desc, head: &[u8]) -> Result<Plan, Error> {
    let Desc::Blob { len, .. } = desc else { return Err(Error::Header) };
    let (entries, n, body_len) = parse_header(head)?;
    if HEADER_LEN + body_len != *len as usize {
        return Err(Error::Length);
    }
    Ok(Plan { entries, n, body_len })
}

/// Both hashes over the header and the body in their final place: the image's SHA-256 of the whole blob, then the blob's
/// own. Any difference is refused; nothing is believed before this passes.
pub fn verify_placed(desc: &Desc, head: &[u8], plan: &Plan, body: &[u8]) -> Result<(), Error> {
    let Desc::Blob { sha256, .. } = desc else { return Err(Error::Header) };
    if head.len() != HEADER_LEN || body.len() != plan.body_len {
        return Err(Error::Length);
    }
    if crate::sha::sha256_parts(&[head, body]) != *sha256 {
        return Err(Error::Hash);
    }
    if digest(head, body).as_slice() != &head[OFF_SHA..OFF_SHA + 32] {
        return Err(Error::Hash);
    }
    Ok(())
}

/// The hash covers the header (its hash field zeroed) and the body, so a changed entry count or table is caught too.
fn digest(header: &[u8], body: &[u8]) -> [u8; 32] {
    crate::sha::sha256_parts(&[&header[..OFF_SHA], &[0u8; 32], &header[OFF_SHA + 32..HEADER_LEN], body])
}

/// Build a blob (the tooling's and the tests' side): `entries` are offsets into `body`.
pub fn build(body: &[u8], entries: &[u32], out: &mut [u8]) -> Option<usize> {
    let total = HEADER_LEN.checked_add(body.len())?;
    if out.len() < total || entries.is_empty() || entries.len() > MAX_ENTRIES {
        return None;
    }
    out[..HEADER_LEN].fill(0);
    out[..4].copy_from_slice(&MAGIC.to_le_bytes());
    out[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(&VERSION.to_le_bytes());
    out[OFF_ENTRIES..OFF_ENTRIES + 2].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    out[OFF_BODY_LEN..OFF_BODY_LEN + 4].copy_from_slice(&(body.len() as u32).to_le_bytes());
    for (i, e) in entries.iter().enumerate() {
        out[OFF_TABLE + 4 * i..OFF_TABLE + 4 * i + 4].copy_from_slice(&e.to_le_bytes());
    }
    let d = digest(&out[..HEADER_LEN], body);
    out[OFF_SHA..OFF_SHA + 32].copy_from_slice(&d);
    out[HEADER_LEN..total].copy_from_slice(body);
    Some(total)
}

/// The descriptor the kernel image carries (section `.lichen.kcold`, 48 bytes, patched by `tools/kcold_pack.py` after the link
/// because the hash is of code that is linked against this very image): magic `LKCH`, the blob's length (header + body) and
/// its SHA-256. All zero means the image has no cold code (every image today, and every load-ram image).
pub const DESC_LEN: usize = 48;
pub const DESC_MAGIC: u32 = u32::from_le_bytes(*b"LKCH");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desc {
    /// All zero: no cold code, nothing is read, nothing is installed.
    None,
    Blob {
        len: u32,
        sha256: [u8; 32],
    },
}

impl Desc {
    /// Decode the descriptor bytes; an error for anything but all-zero or a well-formed descriptor.
    pub fn decode(b: &[u8; DESC_LEN]) -> Result<Desc, Error> {
        if b.iter().all(|&x| x == 0) {
            return Ok(Desc::None);
        }
        let w = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let len = w(4) as usize;
        if w(0) != DESC_MAGIC || w(8) != 0 || w(12) != 0 || !(HEADER_LEN + 1..=HEADER_LEN + BODY_MAX).contains(&len) {
            return Err(Error::Header);
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&b[16..48]);
        Ok(Desc::Blob { len: len as u32, sha256 })
    }

    pub fn encode(len: u32, sha256: &[u8; 32]) -> [u8; DESC_LEN] {
        let mut b = [0u8; DESC_LEN];
        b[..4].copy_from_slice(&DESC_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&len.to_le_bytes());
        b[16..48].copy_from_slice(sha256);
        b
    }
}

/// The blob bytes read from the slot against the image's descriptor: the length and the SHA-256 of the whole blob must
/// match before anything in it is believed (`parse` then checks the blob's own hash over its header and body).
pub fn check_against(desc: &Desc, bytes: &[u8]) -> Result<(), Error> {
    let Desc::Blob { len, sha256 } = desc else { return Err(Error::Header) };
    if bytes.len() != *len as usize {
        return Err(Error::Length);
    }
    if crate::sha::sha256_parts(&[bytes]) != *sha256 {
        return Err(Error::Hash);
    }
    Ok(())
}

/// What the boot does first, from what it can see before touching flash or PSRAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// Read the slot blob against this descriptor.
    Go(Desc),
    /// The image has no cold code.
    NoDescriptor,
    /// A load-ram boot: no slot to read the blob from.
    NoSlot,
    Refused(&'static str),
}

/// The boot's first decision. PSRAM must be up before anything is copied into KCOLD: a failed PSRAM bring-up leaves the region
/// unmapped, and a copy there would fault or go nowhere.
pub fn start(psram_up: bool, desc: Result<Desc, Error>, has_slot: bool) -> Start {
    match desc {
        Ok(Desc::None) => Start::NoDescriptor,
        Err(_) => Start::Refused("descriptor malformed"),
        Ok(_) if !has_slot => Start::NoSlot,
        Ok(_) if !psram_up => Start::Refused("PSRAM not up"),
        Ok(d) => Start::Go(d),
    }
}

/// The call table: where each entry is, once the blob is installed.
#[derive(Clone, Copy, Debug)]
pub struct Table {
    /// The region's address and the entry offsets, set by a successful install.
    base: usize,
    entries: [u32; MAX_ENTRIES],
    n: usize,
    installed: bool,
}

impl Table {
    pub const fn new() -> Self {
        Table { base: 0, entries: [0; MAX_ENTRIES], n: 0, installed: false }
    }

    /// Copy `blob` into `region` (the writable KCOLD bytes before the entry is locked; `base` is the address they will
    /// run at) and verify the copy. On any error the table stays empty and nothing may be called.
    pub fn install(&mut self, blob: &Blob<'_>, region: &mut [u8], base: usize) -> Result<(), Error> {
        if self.installed {
            return Err(Error::Installed);
        }
        if region.len() < blob.body.len() {
            return Err(Error::Region);
        }
        region[..blob.body.len()].copy_from_slice(blob.body);
        // the copy, read back, is what will run: a hash over the region, not the source
        if region[..blob.body.len()] != *blob.body {
            return Err(Error::Copy);
        }
        self.base = base;
        self.entries = blob.entries;
        self.n = blob.n;
        self.installed = true;
        Ok(())
    }

    /// The body is in the region, in its final place, and `verify_placed` passed: the entries become callable (once the
    /// kernel has locked the region on both harts).
    pub fn adopt(&mut self, plan: &Plan, base: usize) -> Result<(), Error> {
        if self.installed {
            return Err(Error::Installed);
        }
        self.base = base;
        self.entries = plan.entries;
        self.n = plan.n;
        self.installed = true;
        Ok(())
    }

    /// The address of entry `id`: None before an install, for an id outside the table or `ABSENT` in it, and after
    /// `fail_closed`.
    pub fn addr(&self, id: usize) -> Option<usize> {
        if !self.installed || id >= self.n || self.entries[id] == ABSENT {
            return None;
        }
        Some(self.base + self.entries[id] as usize)
    }

    /// The region failed a later check (a fault in it, a failed lock): no entry is callable any more.
    pub fn fail_closed(&mut self) {
        *self = Table::new();
    }

    pub fn installed(&self) -> bool {
        self.installed
    }
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
