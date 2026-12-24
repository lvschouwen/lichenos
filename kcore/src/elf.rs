//! SD app images as ELF files (#634): a strict reader for what the SDK's linker script emits, turned into the flat image
//! the kernel already loads (`image::validate`, the reaper's place, load and view). Pure logic.
//!
//! - **What is accepted:** ELF32, little endian, RISC-V, `ET_EXEC`, linked at fixed addresses (`sdk/lichen-sdk/link/
//!   app.ld.in`: no PIE, no dynamic section). An app can say which of its words move with it (`moves`, #756); the table
//!   is checked here with everything else, and used only after that.
//!   Program headers are `PT_LOAD`, `PT_GNU_STACK` and `PT_NULL` only; anything else (dynamic, interp, TLS, unknown)
//!   refuses the file.
//! - **Placement by load address:** a segment's file bytes go to its `p_paddr`, which lies in the text window: the
//!   header, code, rodata and the `.data` initialisers (`AT> TEXT`). Its `p_vaddr .. + p_memsz` lies in the text window
//!   (code, R and X, never W) or the data window (`.data`, `.bss`: R and W, never X). The app's `_start` copies `.data`
//!   from its load address and zeroes `.bss` (lichen-abi rt), and the data block is zeroed when it is allocated, so a
//!   segment's zero fill needs no write here. The result is byte for byte what `objcopy -O binary` makes of the file
//!   (the gate checks it on the SDK's example), so it goes through `image::validate` like any built-in image.
//! - **The manifest** is the non-alloc section `.lichen.manifest` (sdk link script); a file without one is refused.
//! - **Arithmetic** is u64 or checked: on the badge `usize` is 32 bits, where an unchecked `offset + size` wraps.
use crate::image::{header_abi, validate, LoadError, Slot};
use crate::palloc::{Kind, CACHED_BASE, EXEC_LINK, LINK_STRIDE};
use crate::procman::{sd_place, PROC_SLOTS};
use lichen_abi::manifest::{Manifest, Origin};
use lichen_abi::wire::WireError;
use lichen_abi::{image_header_len, PLACE_LEN_ABI};

/// `PT_LOAD` segments at most: the SDK's script makes 3 to 5 (header, text, rodata, data, bss).
pub const MAX_LOADS: usize = 8;
/// Program headers at most (loads plus `PT_GNU_STACK` and padding).
pub const MAX_PHDRS: usize = 16;
/// The manifest section's name (sdk link script, lichen-pack `SECTION`).
pub const MANIFEST_SECTION: &[u8] = b".lichen.manifest";

const EHDR: u64 = 52;
const PHDR: u64 = 32;
const SHDR: u64 = 40;
const ET_EXEC: u16 = 2;
const EM_RISCV: u16 = 243;
/// `e_flags`: only the compressed-instruction bit (soft float, no RVE, no TSO), what riscv32imac emits.
const EF_RISCV_RVC: u32 = 1;
const PT_NULL: u32 = 0;
const PT_LOAD: u32 = 1;
const PT_GNU_STACK: u32 = 0x6474_E551;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const SHT_NOBITS: u32 = 8;
const SHF_ALLOC: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    /// The file is shorter than a header or table it names.
    Short,
    /// Not ELF32, little endian, version 1, System V or GNU.
    Ident,
    /// Not an executable (`ET_DYN` and the rest: nothing is relocated).
    Type,
    Machine,
    /// `e_flags` other than RVC (float ABI, RVE, TSO).
    Flags,
    /// Header sizes or counts this reader does not take.
    Header,
    /// A program header type other than load, GNU stack or null (dynamic, interp, TLS, ...).
    SegmentType,
    /// No loadable byte, or more `PT_LOAD`s than `MAX_LOADS`.
    Segments,
    /// A segment's file bytes are not inside the file, or its file size is over its memory size.
    File,
    /// A segment outside its window: load bytes outside text, or memory outside text and data.
    Window,
    /// W and X together, X in the data window, W in the text window, or neither R.
    Perm,
    /// Two segments' load bytes or memory overlap.
    Overlap,
    /// The image does not start at the text window's base (its header must be the first bytes).
    Base,
    /// The section table or its names are malformed.
    Section,
    /// No `.lichen.manifest` section, or it is allocated (it must stay out of the loaded image; so must the table of
    /// `moves`).
    Manifest,
    /// The destination is shorter than the image.
    Dest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Segment {
    pub offset: u32,
    pub filesz: u32,
    pub paddr: u32,
    pub vaddr: u32,
    pub memsz: u32,
    pub flags: u32,
}

/// A checked ELF app: its segments, the flat image they make and the manifest bytes. The fields are `parse`'s and
/// private: `write_image` indexes by them, so no caller may change them (rev-634 L4).
#[derive(Clone, Debug)]
pub struct Elf<'a> {
    file: &'a [u8],
    segs: [Segment; MAX_LOADS],
    n: usize,
    entry: usize,
    /// The lowest load address: the text window's base the image was linked for.
    text: usize,
    /// Bytes from `text` to the end of the last load byte: the flat image's length.
    image_len: usize,
    own: Own<'a>,
}

/// The sections of an app that are not loaded and that the kernel reads.
#[derive(Clone, Copy, Debug)]
struct Own<'a> {
    manifest: &'a [u8],
    /// The table of words that move with the image (`moves`), if the app has one.
    moves: Option<&'a [u8]>,
}

fn u16_at(b: &[u8], at: u64) -> Option<u16> {
    let at = usize::try_from(at).ok()?;
    Some(u16::from_le_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: u64) -> Option<u32> {
    let at = usize::try_from(at).ok()?;
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}
fn r16(b: &[u8], at: u64) -> Result<u16, ElfError> {
    u16_at(b, at).ok_or(ElfError::Short)
}
fn r32(b: &[u8], at: u64) -> Result<u32, ElfError> {
    u32_at(b, at).ok_or(ElfError::Short)
}
/// `a .. a + al` and `b .. b + bl` share a byte (u64: no wrap).
fn overlap(a: u64, al: u64, b: u64, bl: u64) -> bool {
    al > 0 && bl > 0 && a < b + bl && b < a + al
}
/// `a .. a + l` inside `w .. w + wl`.
fn inside(a: u64, l: u64, w: u64, wl: u64) -> bool {
    a >= w && a + l <= w + wl
}

/// The ELF header: identity, type, machine, flags; returns (entry, phoff, phnum).
fn ehdr(f: &[u8]) -> Result<(u32, u32, u16), ElfError> {
    if (f.len() as u64) < EHDR {
        return Err(ElfError::Short);
    }
    // magic, ELFCLASS32, ELFDATA2LSB, EV_CURRENT, ELFOSABI_SYSV or GNU (what lld writes)
    if f[..4] != *b"\x7fELF" || f[4] != 1 || f[5] != 1 || f[6] != 1 || (f[7] != 0 && f[7] != 3) {
        return Err(ElfError::Ident);
    }
    if r16(f, 16)? != ET_EXEC {
        return Err(ElfError::Type);
    }
    if r16(f, 18)? != EM_RISCV {
        return Err(ElfError::Machine);
    }
    if r32(f, 20)? != 1 || r16(f, 40)? as u64 != EHDR || r16(f, 42)? as u64 != PHDR {
        return Err(ElfError::Header);
    }
    if r32(f, 36)? & !EF_RISCV_RVC != 0 {
        return Err(ElfError::Flags);
    }
    let phnum = r16(f, 44)?;
    if phnum == 0 || phnum as usize > MAX_PHDRS {
        return Err(ElfError::Header);
    }
    Ok((r32(f, 24)?, r32(f, 28)?, phnum))
}

/// The `PT_LOAD` segments, file bounds checked, nothing about windows yet.
fn loads(f: &[u8]) -> Result<([Segment; MAX_LOADS], usize, u32), ElfError> {
    let (entry, phoff, phnum) = ehdr(f)?;
    let mut segs = [Segment::default(); MAX_LOADS];
    let mut n = 0;
    for i in 0..phnum as u64 {
        let at = phoff as u64 + i * PHDR;
        let ty = r32(f, at)?;
        let s = Segment {
            offset: r32(f, at + 4)?,
            vaddr: r32(f, at + 8)?,
            paddr: r32(f, at + 12)?,
            filesz: r32(f, at + 16)?,
            memsz: r32(f, at + 20)?,
            flags: r32(f, at + 24)?,
        };
        match ty {
            PT_NULL | PT_GNU_STACK => continue,
            PT_LOAD => {}
            _ => return Err(ElfError::SegmentType),
        }
        if s.filesz > s.memsz || s.offset as u64 + s.filesz as u64 > f.len() as u64 {
            return Err(ElfError::File);
        }
        if s.memsz == 0 {
            continue;
        }
        *segs.get_mut(n).ok_or(ElfError::Segments)? = s;
        n += 1;
    }
    Ok((segs, n, entry))
}

/// The text window base an ELF app was linked for: its lowest load address with file bytes. The caller picks the place
/// (and, with #749, the group) from it, then `parse`s against that place's slot.
pub fn text_base(f: &[u8]) -> Result<usize, ElfError> {
    let (segs, n, _) = loads(f)?;
    segs[..n].iter().filter(|s| s.filesz > 0).map(|s| s.paddr as usize).min().ok_or(ElfError::Segments)
}

/// The PSRAM link place whose text starts at `text` (`life::link_slot(i).text == text`), if a process can run there:
/// places past the kernel's process table (`procman::PROC_SLOTS`) are refused here, before anything is loaded
/// (rev-634 L1).
pub fn place_of(text: usize) -> Option<usize> {
    let off = text.checked_sub(CACHED_BASE + EXEC_LINK.0)?;
    let i = off / LINK_STRIDE;
    (off.is_multiple_of(LINK_STRIDE) && i < crate::life::PLACES && i < PROC_SLOTS).then_some(i)
}

/// `place_of` for an app from SD: only a place no system image is linked for (`procman::sd_place`, rev-634 M2).
pub fn sd_place_of(text: usize) -> Option<usize> {
    place_of(text).filter(|&i| sd_place(i))
}

pub use crate::palloc::{SysPlace, SYS_DATA, SYS_EXEC, SYS_PLACES, SYS_TABLE, SYS_TAIL};

/// The slot of system place `i` (`sysimg::Window::System`), or None past `SYS_PLACES`: `len` is the place's text size
/// class, `data_len` its data size class (`.data` and `.bss` only: the heap and stack come from grants), which the
/// reader enforces for each (#789).
pub fn system_slot(i: usize) -> Option<Slot> {
    let p = SYS_TABLE.get(i)?;
    Some(Slot { text: CACHED_BASE + p.text.0, data: CACHED_BASE + p.data.0, len: p.text.1, data_len: p.data.1 })
}

/// The `Palloc::alloc_at` requests for system place `i`: (kind, physical offset, length), text then data. Not
/// `image::psram_place`: that takes one length for both blocks and only the app windows.
pub fn system_blocks(i: usize) -> Option<[(Kind, usize, usize); 2]> {
    let p = SYS_TABLE.get(i)?;
    Some([(Kind::Exec, p.text.0, p.text.1), (Kind::Data, p.data.0, p.data.1)])
}

/// The system place whose text starts at `text`, if any. Only the table path asks: `sd_place_of` never answers for
/// these addresses, so an SD file linked here has no place (and `load` refuses `Origin::Sd` for a system slot anyway).
pub fn system_place_of(text: usize) -> Option<usize> {
    let off = text.checked_sub(CACHED_BASE)?;
    SYS_TABLE.iter().position(|p| p.text.0 == off)
}

/// Check every segment of `f` against slot `s` (the text window `s.len` bytes, the data window `s.data_len`) and find its
/// manifest.
pub fn parse<'a>(f: &'a [u8], s: &Slot) -> Result<Elf<'a>, ElfError> {
    let (segs, n, entry) = loads(f)?;
    let (tw, dw, len, dlen) = (s.text as u64, s.data as u64, s.len as u64, s.data_len as u64);
    let mut base = u64::MAX;
    let mut end = 0u64;
    for (i, g) in segs[..n].iter().enumerate() {
        let (fl, ml, pa, va) = (g.filesz as u64, g.memsz as u64, g.paddr as u64, g.vaddr as u64);
        if fl > 0 && !inside(pa, fl, tw, len) {
            return Err(ElfError::Window);
        }
        let in_text = inside(va, ml, tw, len);
        if !in_text && !inside(va, ml, dw, dlen) {
            return Err(ElfError::Window);
        }
        let f = g.flags;
        let bad = f & PF_R == 0 || f & (PF_W | PF_X) == PF_W | PF_X || (in_text && f & PF_W != 0)
            || (!in_text && f & PF_X != 0)
            // code's memory is its load bytes: a text segment is never zero filled or moved
            || (in_text && (ml != fl || va != pa));
        if bad {
            return Err(ElfError::Perm);
        }
        for h in &segs[..i] {
            let lo = overlap(pa, fl, h.paddr as u64, h.filesz as u64);
            if lo || overlap(va, ml, h.vaddr as u64, h.memsz as u64) {
                return Err(ElfError::Overlap);
            }
        }
        if fl > 0 {
            base = base.min(pa);
            end = end.max(pa + fl);
        }
    }
    if base == u64::MAX {
        return Err(ElfError::Segments);
    }
    if base != tw {
        return Err(ElfError::Base);
    }
    let own = own_sections(f)?;
    Ok(Elf { file: f, segs, n, entry: entry as usize, text: base as usize, image_len: (end - base) as usize, own })
}

/// The bytes of the non-alloc sections `.lichen.manifest` and, if there is one, `moves::SECTION`; the first of each name.
// Cold code by its name (kernel/build.rs, KCOLD #793), like `load`, and out of line: the install reads a manifest with it too.
#[inline(never)]
fn own_sections(f: &[u8]) -> Result<Own<'_>, ElfError> {
    let shoff = r32(f, 32)? as u64;
    let (shentsize, shnum, shstrndx) = (r16(f, 46)? as u64, r16(f, 48)? as u64, r16(f, 50)?);
    let bytes = |off: u64, size: u64| -> Result<&[u8], ElfError> {
        let end = usize::try_from(off + size).map_err(|_| ElfError::Section)?;
        f.get(off as usize..end).ok_or(ElfError::Section)
    };
    if shentsize != SHDR {
        return Err(ElfError::Section);
    }
    let (table, _) = bytes(shoff, shnum * SHDR)?.as_chunks::<{ SHDR as usize }>();
    // name, type, flags, address, offset, size, ... of a section header
    let word = |h: &[u8; SHDR as usize], i: usize| h.as_chunks::<4>().0.get(i).map_or(0, |w| u32::from_le_bytes(*w));
    let part = |h| bytes(word(h, 4) as u64, word(h, 5) as u64);
    let strtab = part(table.get(shstrndx as usize).ok_or(ElfError::Section)?)?;
    let (mut manifest, mut moves) = (None, None);
    for h in table {
        let name = strtab.get(word(h, 0) as usize..).ok_or(ElfError::Section)?;
        let is = |n: &[u8]| name.strip_prefix(n).is_some_and(|rest| rest.first() == Some(&0));
        let found = if is(MANIFEST_SECTION) {
            &mut manifest
        } else if is(crate::moves::SECTION) {
            &mut moves
        } else {
            continue;
        };
        if found.is_none() {
            if word(h, 2) & SHF_ALLOC != 0 || word(h, 1) == SHT_NOBITS {
                return Err(ElfError::Manifest);
            }
            *found = Some(part(h)?);
        }
    }
    Ok(Own { manifest: manifest.ok_or(ElfError::Manifest)?, moves })
}

/// The manifest section of `f` alone, without admitting the image (`load_installed` does that): what the install reads
/// the grants from before it writes anything.
pub fn manifest_of(f: &[u8]) -> Result<&[u8], ElfError> {
    own_sections(f).map(|o| o.manifest)
}

impl<'a> Elf<'a> {
    pub fn segments(&self) -> &[Segment] {
        &self.segs[..self.n]
    }
    /// The ELF entry (`e_entry`).
    pub fn entry(&self) -> usize {
        self.entry
    }
    /// The text window base the image starts at.
    pub fn text(&self) -> usize {
        self.text
    }
    /// The flat image's length.
    pub fn image_len(&self) -> usize {
        self.image_len
    }
    /// The `.lichen.manifest` bytes.
    pub fn manifest(&self) -> &'a [u8] {
        self.own.manifest
    }

    /// Write the flat image into `out[..image_len]` (gaps zeroed, nothing past it touched); returns `image_len`.
    pub fn write_image(&self, out: &mut [u8]) -> Result<usize, ElfError> {
        let img = out.get_mut(..self.image_len).ok_or(ElfError::Dest)?;
        img.fill(0);
        for g in self.segments().iter().filter(|g| g.filesz > 0) {
            // parse checked: paddr - text + filesz <= image_len, offset + filesz <= file length
            let (at, src, n) = (g.paddr as usize - self.text, g.offset as usize, g.filesz as usize);
            img[at..at + n].copy_from_slice(&self.file[src..src + n]);
        }
        Ok(self.image_len)
    }
}

/// Why an app file was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum AppError {
    Elf(ElfError),
    /// The flat image's header (`image::validate`).
    Image(LoadError),
    /// The ELF's entry is not the image header's.
    Entry,
    /// An SD file for a slot in the system window (table images only, ADR-001 Q2).
    SystemWindow,
    /// The manifest does not decode.
    Manifest(WireError),
    /// The manifest's ABI is not the header's, or not one this kernel runs (`Manifest::check_abi`).
    Abi,
    /// The table of words that move is malformed, or names a word that is not the app's to move (`moves::check`).
    Moves,
}

/// An app ready to start: where its code begins, its heap start and image length, what it may do.
#[derive(Clone, Copy, Debug)]
pub struct App<'a> {
    pub entry: usize,
    pub heap: usize,
    pub image_len: usize,
    pub manifest: Manifest<'a>,
    pub grant: crate::grant::Grant,
    /// The checked table of words that move with the image (`moves::apply`); None: it runs only where it is linked.
    pub moves: Option<&'a [u8]>,
}

/// Check `f` against slot `s`, write its flat image into `out` (the text block, or a buffer of `s.len`) and judge it
/// like any image (`image::validate`), then its manifest. `origin` is where the kernel found the file, never what the
/// file says (`Grant::of`: an SD app gets at most the SD ceiling).
pub fn load<'a>(f: &'a [u8], s: &Slot, origin: Origin, out: &mut [u8]) -> Result<App<'a>, AppError> {
    if origin == Origin::Sd && system_place_of(s.text).is_some() {
        return Err(AppError::SystemWindow);
    }
    let e = parse(f, s).map_err(AppError::Elf)?;
    let n = e.write_image(out).map_err(AppError::Elf)?;
    let img = &out[..n];
    // validate bounds the heap start by the data window (`s.data_len`, saturating, rev-782a L3)
    let (entry, heap) = validate(img, s).map_err(AppError::Image)?;
    if entry != e.entry() {
        return Err(AppError::Entry);
    }
    let m = Manifest::decode(e.manifest()).map_err(AppError::Manifest)?;
    let abi = header_abi(img).unwrap_or(0);
    m.check_abi(abi).map_err(|_| AppError::Abi)?;
    let moves = e.own.moves;
    if moves.is_some_and(|t| !crate::moves::check(t, e.segments(), e.text, image_header_len(abi, PLACE_LEN_ABI))) {
        return Err(AppError::Moves);
    }
    Ok(App { entry, heap, image_len: n, manifest: m, grant: crate::grant::Grant::of(&m, origin), moves })
}

/// Why an installed app's image is not started.
#[derive(Debug, PartialEq, Eq)]
pub enum CardError {
    /// Not an ELF linked for a place an app from the card may have.
    Place,
    /// The file is refused (`load`): its ELF, image header or manifest.
    App(AppError),
    /// The manifest names another app than the one it is installed as.
    Name,
}

/// Admits the image installed as `id` (#634): the one check a launch and an install both make. The ELF says which
/// place it is linked for, which must be an SD place, as one 64 KiB block each of text and data or, from place 8, an aligned group of 2^k of them as its header's place len says (#749); it is loaded at SD
/// origin whatever it says of itself; and its manifest must name `id`, which is the identity the kernel then vouches for
/// (#838). The flat image goes into `out`; returns the place and the app.
// inline(always): the kernel's one caller is cold code, and out of line this would be in the loaded image
#[inline(always)]
pub fn load_installed<'a>(f: &'a [u8], id: &[u8], out: &mut [u8]) -> Result<(usize, App<'a>), CardError> {
    let place = text_base(f).ok().and_then(sd_place_of).ok_or(CardError::Place)?;
    // The group is the one whose length the image's own header names (#749): `load` validates the header against the
    // slot, so only the matching size can pass and trying them smallest first is unambiguous. The first refusal is
    // the one reported (a file that is bad is bad at every size).
    let mut first = None;
    for k in 0..=crate::life::GROUP_MAX_LOG2 {
        let Ok(slot) = crate::life::link_group(place, k) else { continue };
        let Some(buf) = out.get_mut(..slot.len) else {
            // the file did not fit the groups the buffer holds and a larger one exists: say it is too big, not why a
            // smaller size refused it
            // a larger group exists than the buffer holds: "too big" unless something more telling was found
            if first.as_ref().is_none_or(|f| rank(f) > 0) {
                first = Some(AppError::Image(LoadError::TooBig));
            }
            break;
        };
        match load(f, &slot, Origin::Sd, buf) {
            // an image older than the place-len word (ABI 1) fits a larger group but launches as one place
            // (`life::group_for`): admitted only at the size its header names
            Ok(app) if !header_names_group(&buf[..app.image_len], k) => {
                note(&mut first, AppError::Image(LoadError::PlaceLen))
            }
            Ok(app) if app.manifest.name.as_bytes() == id => return Ok((place, app)),
            Ok(_) => return Err(CardError::Name),
            Err(e) => note(&mut first, e),
        }
    }
    Err(CardError::App(first.unwrap_or(AppError::Elf(ElfError::Dest))))
}

/// How telling a refusal is across the group sizes tried: 0 says what is wrong with the file, 1 that its header names
/// another group, 2 only that it does not fit this size (the window, the destination, the size).
fn rank(e: &AppError) -> u8 {
    match e {
        AppError::Image(LoadError::PlaceLen) => 1,
        AppError::Elf(ElfError::Window | ElfError::Dest) | AppError::Image(LoadError::TooBig) => 2,
        _ => 0,
    }
}

/// Keep the most telling refusal over the sizes tried; the first among equals.
fn note(first: &mut Option<AppError>, e: AppError) {
    if first.as_ref().is_none_or(|f| rank(&e) < rank(f)) {
        *first = Some(e);
    }
}

/// Whether the flat image's header asks for the group of `2^k` places (an ABI 1 header names one place: `k` = 0).
#[inline(always)]
pub(crate) fn header_names_group(img: &[u8], k: u32) -> bool {
    use crate::life::group_log2;
    use crate::palloc::LINK_REGION;
    crate::image::header_place_len(img, LINK_REGION).and_then(group_log2) == Some(k)
}

#[cfg(test)]
mod tests;
