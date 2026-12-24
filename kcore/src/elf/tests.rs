//! #634: the ELF reader against the SDK's real output (two fixtures) and synthetic files, and a fuzz of mutated files:
//! whatever the bytes, `parse` and `load` never panic, and an accepted file writes only inside its image.
//!
//! Fixtures, made by `regen.sh` (host paths remapped, debug info stripped, then `-O binary` for the .bin), all linked
//! for place 8, the first SD place (`LICHEN_APP_TEXT=0x48400000 LICHEN_APP_DATA=0x48700000 LICHEN_APP_LEN=0x10000`):
//! - `hello-place8`: `sdk/examples` `hello`, three PT_LOADs (header, text, rodata), no data.
//! - `data-place8`: `fixture_data.rs`, initialised and zeroed statics: a `.data` PT_LOAD whose load address is in text
//!   and its address in data, and a `.bss` PT_LOAD with no file bytes.
//! - `stack-place8`: `fixture_data.rs` again, with the SDK since #978: a `.stack` PT_LOAD with no file bytes comes first
//!   in data. The other two are from before it and stay so: packages like them are on people's cards.
//!
//! The gate also checks the live `hello` against `objcopy` (`kcore/examples/elfcheck.rs` in sdk/check.sh).
extern crate std;
use super::*;
use crate::image::{HEADER_LEN, HEADER_LEN_V1};
use crate::life::link_slot;
use crate::palloc::LINK_STRIDE;
use lichen_abi::manifest::{cap, Manifest, SD_LIMITS};
use lichen_abi::{ABI_VERSION, IMAGE_MAGIC};
use proptest::prelude::*;
use std::vec::Vec;

const HELLO: &[u8] = include_bytes!("hello-place8.elf");
const HELLO_BIN: &[u8] = include_bytes!("hello-place8.bin");
const DATA: &[u8] = include_bytes!("data-place8.elf");
const DATA_BIN: &[u8] = include_bytes!("data-place8.bin");
const STACK: &[u8] = include_bytes!("stack-place8.elf");
const STACK_BIN: &[u8] = include_bytes!("stack-place8.bin");

fn slot8() -> Slot {
    link_slot(8).unwrap()
}

fn flat(f: &[u8], s: &Slot) -> Result<Vec<u8>, ElfError> {
    let e = parse(f, s)?;
    let mut out = std::vec![0xEEu8; s.len];
    let n = e.write_image(&mut out)?;
    out.truncate(n);
    Ok(out)
}

#[test]
fn the_sdk_fixtures_flatten_to_what_objcopy_makes() {
    assert_eq!(flat(HELLO, &slot8()).unwrap(), HELLO_BIN);
    assert_eq!(flat(DATA, &slot8()).unwrap(), DATA_BIN);
    assert_eq!(text_base(DATA), Ok(0x4840_0000));
    assert_eq!(sd_place_of(text_base(HELLO).unwrap()), Some(8));
    let e = parse(DATA, &slot8()).unwrap();
    assert_eq!(e.segments().len(), 5, "header, text, rodata, data, bss");
    let data = e.segments()[3];
    assert_eq!((data.vaddr, data.paddr, data.filesz), (0x4870_0000, 0x4840_107C, 36), ".data: in data, loaded in text");
    let bss = e.segments()[4];
    assert_eq!((bss.vaddr, bss.filesz, bss.memsz), (0x4870_0024, 0, 256), ".bss: no file bytes");
}

/// #978: the stack lies below the static data. It costs an address range, no bytes in the file or in the text place.
#[test]
fn an_image_with_its_stack_at_the_bottom_of_the_data_place_loads() {
    let s = slot8();
    assert_eq!(flat(STACK, &s).unwrap(), STACK_BIN);
    let e = parse(STACK, &s).unwrap();
    assert_eq!(e.segments().len(), 6, "header, text, rodata, stack, data, bss");
    let [stack, data, bss] = [e.segments()[3], e.segments()[4], e.segments()[5]];
    assert_eq!((stack.vaddr, stack.filesz, stack.memsz), (0x4870_0000, 0, 16 * 1024));
    assert_eq!((data.vaddr, data.filesz), (0x4870_4000, 36));
    assert_eq!((bss.vaddr, bss.filesz, bss.memsz), (0x4870_4024, 0, 256));
    let mut out = std::vec![0u8; s.len];
    let a = load(STACK, &s, Origin::Sd, &mut out).unwrap();
    assert_eq!(a.image_len, STACK_BIN.len());
    // the kernel starts the heap above the static data, wherever the stack is
    let heap = u32::from_le_bytes(out[12..16].try_into().unwrap());
    assert_eq!(heap, 0x4870_4130, "stack, 36 bytes of .data and 256 of .bss, rounded up to 16");
}

#[test]
fn an_sdk_app_loads_with_its_manifest_cut_to_the_sd_ceiling() {
    let s = slot8();
    let mut out = std::vec![0u8; s.len];
    let a = load(HELLO, &s, Origin::Sd, &mut out).unwrap();
    assert_eq!(a.image_len, HELLO_BIN.len());
    assert_eq!(&out[..a.image_len], HELLO_BIN);
    assert_eq!(a.entry, s.text + HEADER_LEN, "the ABI 2 header");
    assert_eq!((a.manifest.name, a.manifest.version), ("hello", "0.1.0"));
    assert_eq!(a.grant.origin, Origin::Sd);
    assert_eq!(a.grant.limits.heap_max, 16 * 1024);
    assert!(load(DATA, &s, Origin::Sd, &mut out).is_ok());
    // Linked for place 8: refused at every other place.
    for i in [0, 3, 5, 9, 15] {
        let o = link_slot(i).unwrap();
        assert_eq!(load(HELLO, &o, Origin::Sd, &mut out).map(|_| ()), Err(AppError::Elf(ElfError::Window)), "{i}");
    }
}

// ---- synthetic files ----

/// One program header of a synthetic file: type, flags, vaddr, paddr, file bytes, memory size.
#[derive(Clone)]
struct Ph {
    ty: u32,
    flags: u32,
    vaddr: u32,
    paddr: u32,
    bytes: Vec<u8>,
    memsz: u32,
}

/// A synthetic app file: program headers in order, then the section table with `.shstrtab` and the manifest.
#[derive(Clone)]
struct File {
    etype: u16,
    machine: u16,
    flags: u32,
    entry: u32,
    phs: Vec<Ph>,
    /// (section name, manifest bytes, sh_flags)
    manifest: Option<(&'static [u8], Vec<u8>, u32)>,
}

fn manifest(abi: u32, caps: u32) -> Vec<u8> {
    let m = Manifest {
        abi,
        caps,
        services: 0,
        heap_max: 1 << 20,
        shm_max: 0,
        handles: 4,
        cpu_permille: 100,
        name: "synth",
        version: "1",
    };
    let mut b = [0u8; lichen_abi::manifest::MAX_LEN];
    let n = m.encode(&mut b).unwrap();
    b[..n].to_vec()
}

fn header_words(s: &Slot, image_len: usize, heap: usize, abi: u32) -> Vec<u8> {
    let w = [IMAGE_MAGIC, abi, (s.text + HEADER_LEN) as u32, heap as u32, (s.text + image_len) as u32, s.len as u32];
    let mut v: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
    v.resize(HEADER_LEN, 0);
    v
}

/// What the SDK makes: header (R), code (RX), rodata (R), .data (RW, loaded after rodata), .bss (RW, no bytes).
fn good(s: &Slot) -> File {
    good_sized(s, 64, ABI_VERSION)
}

/// `good` with `code_len` bytes of code, as an image of ABI `abi` (1: no place-len word in its header).
fn good_sized(s: &Slot, code_len: usize, abi: u32) -> File {
    let (t, d) = (s.text as u32, s.data as u32);
    let h = HEADER_LEN as u32;
    let cl = code_len as u32;
    let code: Vec<u8> = (0..code_len).map(|i| (i as u8).wrapping_mul(7) | 1).collect();
    let ro = std::vec![0x52u8; 32];
    let data = std::vec![0xDAu8; 16];
    let image_len = HEADER_LEN + code.len() + ro.len() + data.len();
    let ph = |ty, flags, vaddr, paddr, bytes: Vec<u8>, memsz| Ph { ty, flags, vaddr, paddr, bytes, memsz };
    File {
        etype: ET_EXEC,
        machine: EM_RISCV,
        flags: EF_RISCV_RVC,
        entry: t + h,
        phs: std::vec![
            ph(PT_LOAD, PF_R, t, t, header_words(s, image_len, s.data + 0x200, abi), h),
            ph(PT_LOAD, PF_R | PF_X, t + h, t + h, code, cl),
            ph(PT_LOAD, PF_R, t + h + cl, t + h + cl, ro, 32),
            ph(PT_LOAD, PF_R | PF_W, d, t + h + cl + 32, data, 16),
            ph(PT_LOAD, PF_R | PF_W, d + 16, d + 16, Vec::new(), 256),
            ph(PT_GNU_STACK, PF_R | PF_W, 0, 0, Vec::new(), 0),
        ],
        manifest: Some((MANIFEST_SECTION, manifest(abi, cap::SPAWN | cap::POWER), 0)),
    }
}

impl File {
    fn bytes(&self) -> Vec<u8> {
        let phoff = EHDR as usize;
        let mut data_off = phoff + self.phs.len() * PHDR as usize;
        let mut segs = Vec::new();
        let mut body = Vec::new();
        for p in &self.phs {
            segs.push((data_off as u32, p));
            body.extend_from_slice(&p.bytes);
            data_off += p.bytes.len();
        }
        // sections: null, .shstrtab, the manifest
        let mut strtab = std::vec![0u8];
        strtab.extend_from_slice(b".shstrtab\0");
        let man_name = strtab.len() as u32;
        let (name, man, man_flags) = self.manifest.clone().unwrap_or((b".comment", Vec::new(), 0));
        strtab.extend_from_slice(name);
        strtab.push(0);
        let str_off = data_off;
        let man_off = str_off + strtab.len();
        let shoff = man_off + man.len();
        let mut f = std::vec![0u8; EHDR as usize];
        f[..8].copy_from_slice(b"\x7fELF\x01\x01\x01\x00");
        let put16 = |f: &mut Vec<u8>, at: usize, v: u16| f[at..at + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |f: &mut Vec<u8>, at: usize, v: u32| f[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put16(&mut f, 16, self.etype);
        put16(&mut f, 18, self.machine);
        put32(&mut f, 20, 1);
        put32(&mut f, 24, self.entry);
        put32(&mut f, 28, phoff as u32);
        put32(&mut f, 32, shoff as u32);
        put32(&mut f, 36, self.flags);
        put16(&mut f, 40, EHDR as u16);
        put16(&mut f, 42, PHDR as u16);
        put16(&mut f, 44, self.phs.len() as u16);
        put16(&mut f, 46, SHDR as u16);
        put16(&mut f, 48, 3);
        put16(&mut f, 50, 1);
        for (off, p) in &segs {
            for w in [p.ty, *off, p.vaddr, p.paddr, p.bytes.len() as u32, p.memsz, p.flags, 4] {
                f.extend_from_slice(&w.to_le_bytes());
            }
        }
        f.extend_from_slice(&body);
        f.extend_from_slice(&strtab);
        f.extend_from_slice(&man);
        let mut sh = |name: u32, ty: u32, flags: u32, off: usize, size: usize| {
            for w in [name, ty, flags, 0, off as u32, size as u32, 0, 0, 1, 0] {
                f.extend_from_slice(&w.to_le_bytes());
            }
        };
        sh(0, 0, 0, 0, 0);
        sh(1, 3, 0, str_off, strtab.len());
        sh(man_name, 1, man_flags, man_off, man.len());
        f
    }
}

/// The flat image by a second, naive route: a zeroed text window, each segment's file bytes at its load address,
/// trimmed to the last load byte.
fn reference(file: &File, s: &Slot) -> Vec<u8> {
    let mut w = std::vec![0u8; s.len];
    let mut end = 0;
    for p in file.phs.iter().filter(|p| p.ty == PT_LOAD && !p.bytes.is_empty()) {
        let at = p.paddr as usize - s.text;
        w[at..at + p.bytes.len()].copy_from_slice(&p.bytes);
        end = end.max(at + p.bytes.len());
    }
    w.truncate(end);
    w
}

#[test]
fn a_synthetic_sdk_file_loads_and_matches_the_reference() {
    let s = slot8();
    let f = good(&s);
    let b = f.bytes();
    assert_eq!(flat(&b, &s).unwrap(), reference(&f, &s));
    let mut out = std::vec![0u8; s.len];
    let a = load(&b, &s, Origin::Sd, &mut out).unwrap();
    assert_eq!(a.entry, s.text + HEADER_LEN);
    assert_eq!(a.grant.caps, cap::SPAWN, "POWER asked, cut by the SD ceiling");
    assert_eq!(a.grant.limits, a.manifest.limits().min(SD_LIMITS));
    assert_eq!(load(&b, &s, Origin::System, &mut out).unwrap().grant.caps, cap::SPAWN | cap::POWER);
}

/// Each refusal, from the field that causes it.
#[test]
fn each_bad_file_is_refused_for_its_reason() {
    let s = slot8();
    let (t, d) = (s.text as u32, s.data as u32);
    let elf = |f: &File| parse(&f.bytes(), &s).map(|_| ());
    let with = |g: fn(&mut File)| {
        let mut f = good(&s);
        g(&mut f);
        f
    };
    assert_eq!(elf(&with(|f| f.etype = 3)), Err(ElfError::Type), "ET_DYN: nothing is relocated");
    assert_eq!(elf(&with(|f| f.machine = 0xF3 + 1)), Err(ElfError::Machine));
    assert_eq!(elf(&with(|f| f.flags = 0x5)), Err(ElfError::Flags), "double-float ABI");
    for ty in [2, 3, 7, 6, 0x7000_0003] {
        let mut f = good(&s);
        f.phs[5].ty = ty;
        assert_eq!(elf(&f), Err(ElfError::SegmentType), "p_type {ty:#x}");
    }
    let seg = |i: usize, g: &dyn Fn(&mut Ph)| {
        let mut f = good(&s);
        g(&mut f.phs[i]);
        elf(&f)
    };
    assert_eq!(seg(1, &|p| p.memsz = 10), Err(ElfError::File), "file size over memory size");
    assert_eq!(seg(1, &|p| p.flags = PF_R | PF_W | PF_X), Err(ElfError::Perm), "W+X");
    assert_eq!(seg(1, &|p| p.flags = PF_R | PF_W), Err(ElfError::Perm), "W in text");
    assert_eq!(seg(3, &|p| p.flags = PF_R | PF_X), Err(ElfError::Perm), "X in data");
    assert_eq!(seg(1, &|p| p.flags = PF_X), Err(ElfError::Perm), "not readable");
    assert_eq!(seg(1, &|p| p.vaddr += 4), Err(ElfError::Perm), "code moved from its load address");
    assert_eq!(seg(4, &|p| p.memsz = 0x1_0000), Err(ElfError::Window), "bss past the data window");
    assert_eq!(seg(3, &|p| p.paddr = d), Err(ElfError::Window), "data's load bytes outside text");
    assert_eq!(seg(2, &|p| (p.vaddr, p.paddr) = (t - 0x100, t - 0x100)), Err(ElfError::Window));
    assert_eq!(seg(2, &|p| (p.vaddr, p.paddr) = (t + 0x30, t + 0x30)), Err(ElfError::Overlap), "rodata over code");
    assert_eq!(seg(3, &|p| p.paddr = t + 0x40), Err(ElfError::Overlap), "data's load bytes over code");
    assert_eq!(seg(4, &|p| p.vaddr = d + 8), Err(ElfError::Overlap), "bss over data");
    let mut f = good(&s);
    f.phs.remove(0);
    assert_eq!(elf(&f), Err(ElfError::Base), "no header at the text base");
    let mut f = good(&s);
    f.phs = std::vec![f.phs[5].clone()];
    assert_eq!(elf(&f), Err(ElfError::Segments), "nothing to load");
    let mut f = good(&s);
    let extra = f.phs[4].clone();
    for k in 0..MAX_LOADS {
        let mut e = extra.clone();
        e.vaddr += 0x400 * (k as u32 + 1);
        f.phs.push(e);
    }
    assert_eq!(elf(&f), Err(ElfError::Segments), "more loads than MAX_LOADS");
    assert_eq!(elf(&with(|f| f.manifest = None)), Err(ElfError::Manifest));
    assert_eq!(elf(&with(|f| f.manifest.as_mut().unwrap().2 = SHF_ALLOC)), Err(ElfError::Manifest), "allocated");
    // past parse: the image and the manifest
    let ld = |f: &File| {
        let mut out = std::vec![0u8; s.len];
        load(&f.bytes(), &s, Origin::Sd, &mut out).map(|_| ())
    };
    assert_eq!(ld(&with(|f| f.entry += 2)), Err(AppError::Entry), "ELF entry is not the header's");
    assert_eq!(ld(&with(|f| f.phs[0].bytes[0] ^= 1)), Err(AppError::Image(LoadError::Magic)));
    assert_eq!(ld(&with(|f| f.manifest.as_mut().unwrap().1.push(0))), Err(AppError::Manifest(WireError::Trailing)));
    let wrong_abi = with(|f| f.manifest.as_mut().unwrap().1 = manifest(ABI_VERSION + 1, 0));
    assert_eq!(ld(&wrong_abi), Err(AppError::Abi));
    let mut short = std::vec![0u8; 8];
    assert_eq!(parse(&good(&s).bytes(), &s).unwrap().write_image(&mut short), Err(ElfError::Dest));
    // truncated anywhere: never accepted
    let b = good(&s).bytes();
    for cut in 0..b.len() {
        assert!(parse(&b[..cut], &s).is_err(), "cut at {cut}");
    }
}

/// rev-634 L1, M2: a place past the process table is no place, and an SD app takes only a place outside
/// `SYSTEM_PLACES`.
#[test]
fn place_of_names_only_link_places_a_process_can_run_at() {
    use crate::procman::{PROC_SLOTS, SYSTEM_PLACES};
    for i in 0..crate::life::PLACES {
        let t = link_slot(i).unwrap().text;
        assert_eq!(place_of(t), (i < PROC_SLOTS).then_some(i), "place {i}");
        assert_eq!(sd_place_of(t), (i < PROC_SLOTS && SYSTEM_PLACES & 1 << i == 0).then_some(i), "SD place {i}");
    }
    assert_eq!((0..4).filter_map(|i| sd_place_of(link_slot(i).unwrap().text)).count(), 0, "core app places");
    let t0 = link_slot(0).unwrap().text;
    assert_eq!(place_of(t0 + 0x1000), None);
    assert_eq!(place_of(t0 - LINK_STRIDE), None);
    assert_eq!(place_of(t0 + 16 * LINK_STRIDE), None);
    assert_eq!(place_of(0), None);
}

/// What an accepted file promises, checked independently of the reader: every segment in its windows with that
/// window's permissions (rev-634 L3: no W in text, no X in data), no two segments sharing a load byte or a memory
/// byte, the image written only inside `out[..image_len]` (canaries past it intact) and equal to the naive reference;
/// and a load that succeeds holds no capability past the SD ceiling and enters inside its image.
fn accepted_is_in_bounds(b: &[u8], s: &Slot) -> Result<(), TestCaseError> {
    let Ok(e) = parse(b, s) else { return Ok(()) };
    prop_assert!(e.image_len() <= s.len && e.text() == s.text);
    let (tw, dw, len) = (s.text as u64, s.data as u64, s.len as u64);
    for (i, g) in e.segments().iter().enumerate() {
        let (p, v, fl, ml) = (g.paddr as u64, g.vaddr as u64, g.filesz as u64, g.memsz as u64);
        prop_assert!(fl == 0 || (p >= tw && p + fl <= tw + len));
        let in_t = v >= tw && v + ml <= tw + len;
        let in_d = v >= dw && v + ml <= dw + len;
        prop_assert!(in_t || in_d);
        prop_assert!(g.flags & (PF_W | PF_X) != PF_W | PF_X);
        prop_assert!(!in_t || g.flags & PF_W == 0, "W in the text window");
        prop_assert!(in_t || g.flags & PF_X == 0, "X in the data window");
        for h in &e.segments()[..i] {
            let (hp, hv, hf, hm) = (h.paddr as u64, h.vaddr as u64, h.filesz as u64, h.memsz as u64);
            prop_assert!(fl == 0 || hf == 0 || p + fl <= hp || hp + hf <= p, "load bytes overlap");
            prop_assert!(v + ml <= hv || hv + hm <= v, "memory overlaps");
        }
    }
    let mut out = std::vec![0xC5u8; s.len + 64];
    let n = e.write_image(&mut out[..s.len]).unwrap();
    prop_assert!(out[n..].iter().all(|&c| c == 0xC5), "written past the image");
    let mut want = std::vec![0u8; n];
    for g in e.segments().iter().filter(|g| g.filesz > 0) {
        let at = g.paddr as usize - s.text;
        want[at..at + g.filesz as usize].copy_from_slice(&b[g.offset as usize..(g.offset + g.filesz) as usize]);
    }
    prop_assert_eq!(&out[..n], &want[..]);
    let mut out2 = std::vec![0u8; s.len];
    if let Ok(a) = load(b, s, Origin::Sd, &mut out2) {
        prop_assert_eq!(a.grant.caps & !lichen_abi::manifest::cap::SD_CEILING, 0);
        prop_assert!(a.entry >= s.text + HEADER_LEN_V1 && a.entry < s.text + a.image_len, "entry outside the image");
        prop_assert_eq!(a.image_len, n);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2048, ..ProptestConfig::default() })]

    /// Byte flips anywhere in a valid synthetic file and in the two SDK fixtures.
    #[test]
    fn mutated_files_are_refused_or_load_in_bounds(
        which in 0usize..3,
        flips in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
        cut in proptest::option::of(any::<prop::sample::Index>()),
    ) {
        let s = slot8();
        let mut b = match which { 0 => good(&s).bytes(), 1 => HELLO.to_vec(), _ => DATA.to_vec() };
        for (i, v) in flips {
            let at = i.index(b.len());
            b[at] = v;
        }
        if let Some(c) = cut {
            b.truncate(c.index(b.len() + 1));
        }
        accepted_is_in_bounds(&b, &s)?;
    }

    /// Whole program-header fields set to arbitrary words: the part of the file that steers every write.
    #[test]
    fn arbitrary_segment_fields_are_refused_or_load_in_bounds(
        ph in 0usize..6, field in 0usize..8, v in any::<u32>(), near in any::<bool>(),
    ) {
        let s = slot8();
        let mut b = good(&s).bytes();
        let at = EHDR as usize + ph * PHDR as usize + 4 * field;
        // half the values near the windows, where acceptance is possible at all
        let v = if near { (s.text as u32 & 0xFFF0_0000) | (v & 0x003F_FFFF) } else { v };
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        accepted_is_in_bounds(&b, &s)?;
    }

    /// Random bytes behind a valid ELF identity and header prefix.
    #[test]
    fn random_tables_never_panic(tail in proptest::collection::vec(any::<u8>(), 0..512), phnum in 0u16..20) {
        let s = slot8();
        let mut b = good(&s).bytes()[..EHDR as usize].to_vec();
        b[44..46].copy_from_slice(&phnum.to_le_bytes());
        b.extend_from_slice(&tail);
        accepted_is_in_bounds(&b, &s)?;
        let _ = text_base(&b);
    }
}

/// The field fuzz above reaches acceptance, not only refusals: a share of single-field changes still loads.
#[test]
fn the_field_fuzz_reaches_accepted_files() {
    let s = slot8();
    let base = good(&s).bytes();
    let mut ok = 0;
    for ph in 0..6 {
        for field in 0..8 {
            for v in [0u32, 4, 0x10, 0x200] {
                let mut b = base.clone();
                let at = EHDR as usize + ph * PHDR as usize + 4 * field;
                let old = u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
                b[at..at + 4].copy_from_slice(&old.wrapping_add(v).to_le_bytes());
                ok += parse(&b, &s).is_ok() as usize;
            }
        }
    }
    assert!(ok > 20, "{ok} accepted");
}

/// rev-634c L2: `Procs` and the SD loader know single places only (`Procs::begin` takes no group; #749's groups are
/// the reaper's `life::link_group` and `Book::begin_group`). A file linked for a group of two at place 8 is refused
/// when it is loaded as a single place (the header's place len is not a single place's), never half-loaded.
#[test]
fn a_group_linked_file_is_refused_as_a_single_place() {
    let group = crate::life::link_group(8, 1).unwrap();
    let f = good(&group).bytes();
    let mut out = std::vec![0u8; group.len];
    assert!(load(&f, &group, Origin::Sd, &mut out).is_ok(), "the group slot itself takes it");
    let single = link_slot(8).unwrap();
    assert_ne!(single.len, group.len);
    let mut one = std::vec![0u8; single.len];
    assert_eq!(load(&f, &single, Origin::Sd, &mut one).map(|_| ()), Err(AppError::Image(LoadError::PlaceLen)));
    assert_eq!(sd_place_of(text_base(&f).unwrap()), Some(8), "the packager names the group by its first place");
}

/// ADR-001 Q2 and #789: the system places hold table images only. An SD-origin file linked in any of them (net's,
/// outside the Q2 window, included) has no SD place and `load` refuses it for a system slot; the same file loads as a
/// table image.
#[test]
fn an_sd_file_in_any_system_place_is_refused() {
    for i in 0..SYS_PLACES {
        let s = system_slot(i).unwrap();
        assert_eq!(sd_place_of(s.text), None, "{i}");
        assert_eq!(place_of(s.text), None, "{i}");
        assert_eq!(system_place_of(s.text), Some(i));
        let f = good(&s).bytes();
        let mut out = std::vec![0u8; s.len];
        assert_eq!(load(&f, &s, Origin::Sd, &mut out).map(|_| ()), Err(AppError::SystemWindow), "{i}");
        assert!(load(&f, &s, Origin::System, &mut out).is_ok(), "{i}");
    }
    assert!(system_slot(SYS_PLACES).is_none());
    let t = system_slot(0).unwrap().text;
    assert_eq!(system_place_of(t + 0x1000), None);
    assert_eq!(system_place_of(t - 1), None);
    // an app place is no system place
    assert_eq!(system_place_of(link_slot(8).unwrap().text), None);
}

/// #789: every system place enforces its own text and data size class. Data (`.data`, `.bss`) reaching exactly the end
/// of the place's data region is fine and one byte more is refused; so is code past the text region and a heap start
/// within the stack reserve of the data region's top. The blocks `system_blocks` asks for are the table's.
#[test]
fn every_system_place_enforces_its_own_text_and_data_lengths() {
    use crate::image::STACK_RESERVE;
    for (i, row) in SYS_TABLE.iter().enumerate() {
        let s = system_slot(i).unwrap();
        let (tl, dl) = (s.len, s.data_len);
        assert_eq!((tl, dl), (row.text.1, row.data.1), "{i}");
        let mut f = good(&s);
        let mut out = std::vec![0u8; tl];
        assert!(load(&f.bytes(), &s, Origin::System, &mut out).is_ok(), "{i}");
        // .bss reaching exactly the end of the data region is fine, one byte more is not
        f.phs[4].memsz = dl as u32 - 16;
        assert!(load(&f.bytes(), &s, Origin::System, &mut out).is_ok(), "{i}: to the end of the data region");
        f.phs[4].memsz = dl as u32 - 16 + 1;
        assert_eq!(
            load(&f.bytes(), &s, Origin::System, &mut out).map(|_| ()),
            Err(AppError::Elf(ElfError::Window)),
            "{i}: .bss one byte past"
        );
        // code reaching the end of the text region is fine, one byte more is not
        let mut g = good(&s);
        let room = tl - (HEADER_LEN + 64 + 32 + 16);
        g.phs[2].bytes = std::vec![0x52u8; 32];
        g.phs[2].bytes.resize(32 + room, 0x52);
        g.phs[2].memsz = (32 + room) as u32;
        g.phs[3].paddr = g.phs[2].paddr + 32 + room as u32;
        let mut big = std::vec![0u8; tl + 16];
        let gb = g.bytes();
        let inside_text = !matches!(load(&gb, &s, Origin::System, &mut big), Err(AppError::Elf(ElfError::Window)));
        assert!(inside_text, "{i}: text to the end is inside the window");
        g.phs[2].bytes.push(0x52);
        g.phs[2].memsz += 1;
        g.phs[3].paddr += 1;
        assert_eq!(
            load(&g.bytes(), &s, Origin::System, &mut big).map(|_| ()),
            Err(AppError::Elf(ElfError::Window)),
            "{i}: text one byte past"
        );
        // a heap start within STACK_RESERVE of the data region's top is refused by `validate`, the last good one is not
        let d = s.data;
        let mut h = good(&s);
        h.phs[0].bytes = header_words(&s, HEADER_LEN + 112, d + dl - STACK_RESERVE, ABI_VERSION);
        assert!(load(&h.bytes(), &s, Origin::System, &mut out).is_ok(), "{i}: heap start at the reserve");
        h.phs[0].bytes = header_words(&s, HEADER_LEN + 112, d + dl - STACK_RESERVE + 1, ABI_VERSION);
        assert!(load(&h.bytes(), &s, Origin::System, &mut out).is_err(), "{i}: heap start inside the reserve");
        let [(_, t, tl2), (_, dd, dl2)] = system_blocks(i).unwrap();
        assert_eq!((t, tl2, dd, dl2), (row.text.0, tl, row.data.0, dl), "{i}");
    }
    assert!(system_blocks(SYS_PLACES).is_none());
}

/// rev-782a L3: a data length shorter than the stack reserve cannot underflow the heap bound (saturating).
#[test]
fn a_data_window_smaller_than_the_stack_reserve_refuses_instead_of_wrapping() {
    let mut s = system_slot(3).unwrap();
    s.data_len = 16;
    let f = good(&s).bytes();
    let mut out = std::vec![0u8; s.len];
    assert!(load(&f, &s, Origin::System, &mut out).is_err());
}

/// #634/#838: the admission of an installed image. What the kernel vouches for afterwards (the id) is what this checks.
#[test]
fn an_installed_image_is_admitted_only_as_its_own_id_at_an_sd_place() {
    let mut out = std::vec![0u8; slot8().len];
    let (place, app) = load_installed(HELLO, b"hello", &mut out).unwrap();
    assert_eq!((place, app.grant.origin), (8, Origin::Sd));
    assert_eq!(&out[..app.image_len], HELLO_BIN);
    for other in [&b"hell"[..], b"hello2", b"settings", b""] {
        assert_eq!(load_installed(HELLO, other, &mut out).map(|_| ()), Err(CardError::Name), "{other:?}");
    }
    // linked for a core app's place or a service's: no card app goes there
    for i in [0, 3, 4, 7] {
        let f = good(&link_slot(i).unwrap()).bytes();
        assert_eq!(load_installed(&f, b"x", &mut out).map(|_| ()), Err(CardError::Place), "{i}");
    }
    let system = good(&system_slot(0).unwrap()).bytes();
    assert_eq!(load_installed(&system, b"x", &mut out).map(|_| ()), Err(CardError::Place));
    assert_eq!(load_installed(b"not an elf", b"x", &mut out).map(|_| ()), Err(CardError::Place));
}

#[test]
fn an_installed_image_never_gets_more_than_the_sd_ceiling() {
    let s = slot8();
    let f = good(&s).bytes();
    let mut out = std::vec![0u8; s.len];
    let name = load(&f, &s, Origin::Sd, &mut out).unwrap().manifest.name.as_bytes().to_vec();
    let (_, app) = load_installed(&f, &name, &mut out).unwrap();
    assert_eq!(app.grant.caps, cap::SPAWN, "POWER was asked for and is above the ceiling");
}

#[test]
fn an_installed_image_linked_for_a_group_is_admitted_as_that_group() {
    for (place, k) in [(8, 1), (8, 2), (8, 3), (12, 2)] {
        let s = crate::life::link_group(place, k).unwrap();
        let f = good(&s).bytes();
        let name = load(&f, &s, Origin::Sd, &mut std::vec![0u8; s.len]).unwrap().manifest.name.as_bytes().to_vec();
        let mut out = std::vec![0u8; 512 * 1024];
        let (p, app) = load_installed(&f, &name, &mut out).unwrap_or_else(|e| panic!("{place}/{k}: {e:?}"));
        assert_eq!(p, place);
        assert_eq!(crate::image::header_place_len(&out[..app.image_len], 0), Some(s.len));
        // another id than the manifest's is still refused
        assert_eq!(load_installed(&f, b"other", &mut out).map(|_| ()), Err(CardError::Name));
        // a buffer smaller than the group refuses it rather than overrunning
        let mut small = std::vec![0u8; s.len - 1];
        assert!(load_installed(&f, &name, &mut small).is_err());
    }
}

#[test]
fn an_image_is_admitted_only_at_the_group_its_header_names() {
    use lichen_abi::{IMAGE_MAGIC, PLACE_LEN_ABI};
    let word = |abi: u32, len: Option<u32>| {
        let mut w = std::vec![IMAGE_MAGIC, abi, 0, 0, 0];
        w.extend(len);
        w.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()
    };
    // ABI 1 has no place-len word: it is one place, whatever size it was admitted at
    assert!(header_names_group(&word(1, None), 0) && !header_names_group(&word(1, None), 1));
    for k in 0..=crate::life::GROUP_MAX_LOG2 {
        let img = word(PLACE_LEN_ABI, Some((crate::palloc::LINK_REGION << k) as u32));
        assert!(header_names_group(&img, k), "{k}");
        assert!(!header_names_group(&img, (k + 1) % 4), "{k}");
    }
}

#[test]
fn a_group_linked_at_an_unaligned_place_or_below_place_8_is_refused_for_its_own_reason() {
    let mut out = std::vec![0u8; 512 * 1024];
    // linked for place 9 with a two-place header: no slot exists for k=1 there, so the single place's refusal stands
    let s9 = crate::life::link_group(9, 0).unwrap();
    let wide = Slot::new(s9.text, s9.data, s9.len << 1);
    let f = good(&wide).bytes();
    let name = load(&f, &wide, Origin::Sd, &mut std::vec![0u8; wide.len]).unwrap().manifest.name.as_bytes().to_vec();
    let expect = load(&f, &s9, Origin::Sd, &mut std::vec![0u8; s9.len]).map(|_| ()).unwrap_err();
    assert_eq!(load_installed(&f, &name, &mut out).map(|_| ()), Err(CardError::App(expect)));
    // the same for a group below place 8
    let s4 = crate::life::link_group(4, 0).unwrap();
    let wide = Slot::new(s4.text, s4.data, s4.len << 1);
    let f = good(&wide).bytes();
    assert_eq!(load_installed(&f, b"x", &mut out).map(|_| ()), Err(CardError::Place));
    // a file that needs the 512 KiB group, with a buffer of 256 KiB: too big, said so
    let s8 = crate::life::link_group(8, 3).unwrap();
    let f = good(&s8).bytes();
    let mut half = std::vec![0u8; 256 * 1024];
    assert_eq!(
        load_installed(&f, b"x", &mut half).map(|_| ()),
        Err(CardError::App(AppError::Image(LoadError::TooBig)))
    );
}

#[test]
fn an_abi_1_elf_over_one_place_is_refused_not_admitted_at_a_group_it_would_never_launch_in() {
    let mut out = std::vec![0u8; 512 * 1024];
    let k1 = crate::life::link_group(8, 1).unwrap();
    // 100 KiB of code, linked for two places, with the ABI 1 header (no place-len word): it fits k=1 but launches as one
    let f = good_sized(&k1, 100 * 1024, 1).bytes();
    let name = load(&f, &k1, Origin::Sd, &mut std::vec![0u8; k1.len]).unwrap().manifest.name.as_bytes().to_vec();
    assert_eq!(
        load_installed(&f, &name, &mut out).map(|_| ()),
        Err(CardError::App(AppError::Image(LoadError::PlaceLen)))
    );
    // the same image small enough for one place is a plain single-place install
    let k0 = crate::life::link_group(8, 0).unwrap();
    let f = good_sized(&k0, 1024, 1).bytes();
    assert_eq!(load_installed(&f, &name, &mut out).map(|(p, _)| p), Ok(8));
}

#[test]
fn a_file_that_is_bad_is_reported_for_what_is_wrong_not_as_too_big() {
    let s = slot8();
    let mut file = good(&s);
    file.manifest = None;
    let f = file.bytes();
    // the buffer holds groups up to 256 KiB, as the kernel's does, so the 512 KiB size is never tried
    let mut out = std::vec![0u8; 256 * 1024];
    let e = load_installed(&f, b"x", &mut out).map(|_| ()).unwrap_err();
    assert_ne!(e, CardError::App(AppError::Image(LoadError::TooBig)), "{e:?}");
}
