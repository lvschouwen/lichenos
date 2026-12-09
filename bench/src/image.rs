//! Image checks: the v3 RAM image limits (port of `v3/tools/check_image.py`, #611/#658) and the load-ram gate (port of
//! `tools/v3_load_ram_check.py`, #614). The two keep their own load limits on purpose, as their Python originals do:
//! the kernel image's window is 0x4FF01000..0x4FF3ABD0 (#740, #658; platform/esp32p4/src/mem.rs), the load-ram gate
//! lets any probe write from the base of L2MEM up to 0x4FF38FC0 (#800, was 0x4FF3A000 in #777; the ROM stack is at 0x4FF3AFC0). A kernel from before #740 (linked
//! at 0x4FF10000) is inside the window too: deploy still takes it, for a rollback across the move.

pub const LOAD_BASE: u32 = 0x4FF0_1000;
pub const LOAD_LIMIT: u32 = 0x4FF3_ABD0;
pub const NOLOAD_BASE: u32 = 0x4FF4_0000;
pub const NOLOAD_LIMIT: u32 = 0x4FF8_0000;
pub const L2MEM_BASE: u32 = 0x4FF0_0000;
pub const L2MEM_LIMIT: u32 = 0x4FFC_0000;
/// v3_load_ram_check.py: every loaded byte inside this window, from the base of L2MEM (#740: the kernel loads from
/// 0x4FF01000, the probe-low image checks the handoff page too; nothing else runs under load-ram) up to the ROM stack.
pub const LR_LOAD_LO: u32 = 0x4FF0_0000;
pub const LR_LOAD_HI: u32 = 0x4FF3_8FC0;
/// #792, #800: the ROM's RAM download corrupts what it loads past this end (the ROM zeroes 16 bytes at 0x4FF38FC0, measured; see
/// docs/v3-memory-map.md). An image above it is flashed or slot-booted instead. This is
/// a copy of `__map_ram_intact` in kernel/link-esp32p4.ld; tools/test_check_image.py fails when the two differ.
const MAX_SEGMENTS: u8 = 16;
const PT_LOAD: u32 = 1;

fn u16_at(d: &[u8], o: usize) -> Result<u16, String> {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or_else(|| "truncated".to_string())
}

fn u32_at(d: &[u8], o: usize) -> Result<u32, String> {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or_else(|| "truncated".to_string())
}

pub fn is_elf(d: &[u8]) -> bool {
    d.len() >= 52 && d.starts_with(b"\x7fELF")
}

fn elf32_le(d: &[u8]) -> Result<(), String> {
    if d.len() < 52 || !d.starts_with(b"\x7fELF") || d[4] != 1 || d[5] != 1 {
        return Err("not a little-endian ELF32".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct Phdr {
    pub ptype: u32,
    pub offset: u32,
    pub vaddr: u32,
    pub paddr: u32,
    pub filesz: u32,
    pub memsz: u32,
}

pub fn phdrs(d: &[u8]) -> Result<Vec<Phdr>, String> {
    elf32_le(d)?;
    let phoff = u32_at(d, 0x1C)? as usize;
    let (entsize, num) = (u16_at(d, 0x2A)? as usize, u16_at(d, 0x2C)? as usize);
    if entsize < 32 || num > 64 || phoff.checked_add(entsize * num).is_none_or(|e| e > d.len()) {
        return Err("ELF program header table is malformed".into());
    }
    (0..num)
        .map(|i| {
            let o = phoff + i * entsize;
            Ok(Phdr {
                ptype: u32_at(d, o)?,
                offset: u32_at(d, o + 4)?,
                vaddr: u32_at(d, o + 8)?,
                paddr: u32_at(d, o + 12)?,
                filesz: u32_at(d, o + 16)?,
                memsz: u32_at(d, o + 20)?,
            })
        })
        .collect()
}

fn inside(lo: u32, size: u32, win_lo: u32, win_hi: u32) -> bool {
    lo >= win_lo && (lo as u64 + size as u64) <= win_hi as u64
}

/// check_image.py, ELF half: loaded segments in [LOAD_BASE, LOAD_LIMIT), NOLOAD ones in [NOLOAD_BASE, NOLOAD_LIMIT).
pub fn check_elf(d: &[u8]) -> Result<Vec<String>, String> {
    let mut errs = Vec::new();
    for (i, p) in phdrs(d)?.iter().enumerate() {
        if p.ptype != PT_LOAD || p.memsz == 0 {
            continue;
        }
        let (lo, hi, what, size) = if p.filesz != 0 {
            (LOAD_BASE, LOAD_LIMIT, "loaded", p.filesz)
        } else {
            (NOLOAD_BASE, NOLOAD_LIMIT, "NOLOAD", p.memsz)
        };
        if p.vaddr != p.paddr {
            errs.push(format!("elf segment {i}: vaddr {:#x} != paddr {:#x}", p.vaddr, p.paddr));
        }
        if !inside(p.paddr, size, lo, hi) {
            errs.push(format!(
                "elf segment {i} ({what}) {:#x}..{:#x} outside {lo:#x}..{hi:#x}",
                p.paddr,
                p.paddr as u64 + size as u64
            ));
        }
        if p.filesz != 0 && p.memsz != p.filesz {
            // a loaded segment with a zero tail would make the ROM load or skip bytes the linker meant to be bss
            errs.push(format!("elf segment {i}: memsz {:#x} != filesz {:#x}", p.memsz, p.filesz));
        }
    }
    Ok(errs)
}

/// esptool image segments: (addr, size, data offset).
pub fn bin_segments(d: &[u8]) -> Result<(u32, Vec<(u32, u32)>), String> {
    if d.len() < 24 || d[0] != 0xE9 {
        return Err("not an esptool image".into());
    }
    let entry = u32_at(d, 4)?;
    let mut segs = Vec::new();
    let mut off = 24usize;
    for _ in 0..d[1] {
        let (addr, size) =
            (u32_at(d, off).map_err(|_| "truncated image")?, u32_at(d, off + 4).map_err(|_| "truncated image")?);
        segs.push((addr, size));
        off = off.checked_add(8 + size as usize).ok_or("truncated image")?;
        if off > d.len() {
            return Err("truncated image".into());
        }
    }
    Ok((entry, segs))
}

/// check_image.py, BIN half.
pub fn check_bin(d: &[u8]) -> Result<Vec<String>, String> {
    let (entry, segs) = bin_segments(d)?;
    let mut errs = Vec::new();
    for (i, (addr, size)) in segs.iter().enumerate() {
        if !inside(*addr, *size, LOAD_BASE, LOAD_LIMIT) {
            errs.push(format!(
                "bin segment {i} {addr:#x}..{:#x} outside {LOAD_BASE:#x}..{LOAD_LIMIT:#x}",
                *addr as u64 + *size as u64
            ));
        }
    }
    if segs.is_empty() {
        errs.push("bin has no segments".into());
    }
    if !segs.iter().any(|(a, s)| *a <= entry && (entry as u64) < *a as u64 + *s as u64) {
        errs.push(format!("bin entry {entry:#x} is not inside a loaded segment"));
    }
    Ok(errs)
}

/// check_image.py --ram-text: `_ram_text_start`/`_ram_text_end` bound a non-empty range inside L2MEM.
pub fn check_ram_text(d: &[u8]) -> Result<Vec<String>, String> {
    elf32_le(d)?;
    let shoff = u32_at(d, 0x20)? as usize;
    let (entsize, num) = (u16_at(d, 0x2E)? as usize, u16_at(d, 0x30)? as usize);
    let sec = |i: usize, f: usize| u32_at(d, shoff + i * entsize + 4 * f);
    let (mut lo, mut hi) = (None, None);
    for i in 0..num {
        if sec(i, 1)? != 2 {
            continue; // SHT_SYMTAB only
        }
        let (off, size, link) = (sec(i, 4)? as usize, sec(i, 5)? as usize, sec(i, 6)? as usize);
        let stroff = sec(link, 4)? as usize;
        for s in 0..size / 16 {
            let name_off = stroff + u32_at(d, off + 16 * s)? as usize;
            let name = d.get(name_off..).and_then(|r| r.split(|&b| b == 0).next()).ok_or("bad symbol name")?;
            match name {
                b"_ram_text_start" => lo = Some(u32_at(d, off + 16 * s + 4)?),
                b"_ram_text_end" => hi = Some(u32_at(d, off + 16 * s + 4)?),
                _ => {}
            }
        }
    }
    let (Some(lo), Some(hi)) = (lo, hi) else {
        return Ok(
            vec!["_ram_text_start/_ram_text_end missing (the cache sync code must be placed explicitly)".into()],
        );
    };
    if !(lo < hi && L2MEM_BASE <= lo && hi <= L2MEM_LIMIT) {
        return Ok(vec![format!(
            ".text.ram {lo:#x}..{hi:#x} is empty or not inside L2MEM {L2MEM_BASE:#x}..{L2MEM_LIMIT:#x}"
        )]);
    }
    Ok(Vec::new())
}

fn flash_mapped(a: u32) -> bool {
    (0x4000_0000..=0x4BFF_FFFF).contains(&a) || a >= 0x8000_0000
}

fn lr_range(what: &str, lo: u32, size: u32, win: (u32, u32, &str), errs: &mut Vec<String>) {
    if size == 0 {
        return;
    }
    let hi = lo as u64 + size as u64;
    if flash_mapped(lo) || flash_mapped((hi - 1).min(u32::MAX as u64) as u32) {
        errs.push(format!("{what}: 0x{lo:08x}+0x{size:x} is in the flash-mapped range"));
    } else if lo < win.0 || hi > win.1 as u64 {
        errs.push(format!("{what}: 0x{lo:08x}-0x{hi:08x} is outside {} 0x{:08x}-0x{:08x}", win.2, win.0, win.1));
    }
}

/// v3_load_ram_check.py: refuse a RAM image that could touch flash or leave the kernel's RAM window. Empty = clean.
pub fn load_ram_problems(d: &[u8]) -> Vec<String> {
    let mut errs = Vec::new();
    let l2 = (L2MEM_BASE, L2MEM_LIMIT, "L2MEM");
    let loaded = (LR_LOAD_LO, LR_LOAD_HI, "the loaded window");
    if is_elf(d) {
        if d[4] != 1 || d[5] != 1 {
            return vec!["ELF is not 32-bit little-endian".into()];
        }
        let ph = match phdrs(d) {
            Ok(p) => p,
            Err(e) => return vec![e],
        };
        let mut loads = 0;
        for (i, p) in ph.iter().enumerate().filter(|(_, p)| p.ptype == PT_LOAD) {
            loads += 1;
            if p.offset as u64 + p.filesz as u64 > d.len() as u64 {
                errs.push(format!("segment {i}: file data runs past the end of the file"));
            }
            for (name, addr) in [("vaddr", p.vaddr), ("paddr", p.paddr)] {
                lr_range(&format!("segment {i} {name}"), addr, p.memsz, l2, &mut errs);
                lr_range(&format!("segment {i} loaded {name}"), addr, p.filesz, loaded, &mut errs);
            }
        }
        if loads == 0 {
            errs.push("ELF has no loadable segment".into());
        }
    } else if d.first() == Some(&0xE9) {
        if d.len() < 24 {
            return vec!["image is shorter than its header".into()];
        }
        let nseg = d[1];
        if nseg == 0 || nseg > MAX_SEGMENTS {
            return vec![format!("image claims {nseg} segments")];
        }
        let entry = u32_at(d, 4).unwrap_or(0);
        lr_range("entry", entry, 1, loaded, &mut errs);
        let mut pos = 24usize;
        for i in 0..nseg {
            let (Ok(addr), Ok(size)) = (u32_at(d, pos), u32_at(d, pos + 4)) else {
                errs.push(format!("segment {i}: header is cut off"));
                return errs;
            };
            if pos as u64 + 8 + size as u64 > d.len() as u64 {
                errs.push(format!("segment {i}: data runs past the end of the file"));
                return errs;
            }
            lr_range(&format!("segment {i}"), addr, size, loaded, &mut errs);
            pos += 8 + size as usize;
        }
    } else {
        errs.push("not an ELF and not an esptool image".into());
    }
    errs
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// segs: (paddr, filesz, memsz). Minimal ELF32 LE, program headers right after the 52-byte header.
    pub fn elf(segs: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut d = vec![0u8; 52 + 32 * segs.len()];
        d[..4].copy_from_slice(b"\x7fELF");
        d[4] = 1;
        d[5] = 1;
        d[0x1C..0x20].copy_from_slice(&52u32.to_le_bytes());
        d[0x2A..0x2C].copy_from_slice(&32u16.to_le_bytes());
        d[0x2C..0x2E].copy_from_slice(&(segs.len() as u16).to_le_bytes());
        for (i, (pa, fs, ms)) in segs.iter().enumerate() {
            let o = 52 + 32 * i;
            for (k, v) in [1u32, 0, *pa, *pa, *fs, *ms, 6, 4].iter().enumerate() {
                d[o + 4 * k..o + 4 * k + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        // file data at offset 0: the file must be at least as long as the largest segment
        let need = segs.iter().map(|s| s.1 as usize).max().unwrap_or(0);
        d.resize(d.len().max(need), 0);
        d
    }

    pub fn binimg(entry: u32, segs: &[(u32, u32)]) -> Vec<u8> {
        let mut d = vec![0xE9, segs.len() as u8, 0, 0];
        d.extend_from_slice(&entry.to_le_bytes());
        d.extend_from_slice(&[0; 16]);
        for (a, s) in segs {
            d.extend_from_slice(&a.to_le_bytes());
            d.extend_from_slice(&s.to_le_bytes());
            d.extend(std::iter::repeat_n(0u8, *s as usize));
        }
        d
    }

    #[test]
    fn elf_clean() {
        assert_eq!(
            check_elf(&elf(&[(0x4FF10000, 0x1000, 0x1000), (0x4FF40000, 0, 0x4800)])).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn elf_flash_segment_is_refused() {
        let e = check_elf(&elf(&[(0x42000000, 0x100, 0x100)])).unwrap();
        assert_eq!(e.len(), 1);
        assert!(e[0].contains("outside"));
    }

    #[test]
    fn elf_loaded_into_rom_stack_and_noload_misplaced() {
        assert!(!check_elf(&elf(&[(0x4FF10000, 0x2B000, 0x2B000)])).unwrap().is_empty());
        assert!(check_elf(&elf(&[(0x4FF10000, 0x19000, 0x19000)])).unwrap().is_empty(), "#658 window");
        // #740: the whole window from 0x4FF01000 (236,496 B), not the handoff page below it
        assert!(check_elf(&elf(&[(0x4FF01000, 0x39BD0, 0x39BD0)])).unwrap().is_empty(), "#740 window");
        assert!(!check_elf(&elf(&[(0x4FF01000, 0x39BD4, 0x39BD4)])).unwrap().is_empty());
        assert!(!check_elf(&elf(&[(0x4FF00C00, 0x80, 0x80)])).unwrap().is_empty(), "the handoff page");
        assert!(!check_elf(&elf(&[(0x4FF40000, 0, 0x50000)])).unwrap().is_empty());
        assert!(!check_elf(&elf(&[(0x4FF30000, 0, 0x1000)])).unwrap().is_empty());
        assert!(check_elf(&b"nope".repeat(20)).is_err());
    }

    fn elf_with_symbols(syms: &[(&[u8], u32)]) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut sym = vec![0u8; 16];
        for (name, value) in syms {
            sym.extend_from_slice(&(strtab.len() as u32).to_le_bytes());
            sym.extend_from_slice(&value.to_le_bytes());
            sym.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 0]);
            strtab.extend_from_slice(name);
            strtab.push(0);
        }
        let mut d = vec![0u8; 52];
        let (symoff, stroff) = (52u32, 52 + sym.len() as u32);
        d.extend_from_slice(&sym);
        d.extend_from_slice(&strtab);
        let shoff = d.len() as u32;
        d[..4].copy_from_slice(b"\x7fELF");
        d[4] = 1;
        d[5] = 1;
        d[0x20..0x24].copy_from_slice(&shoff.to_le_bytes());
        d[0x2E..0x30].copy_from_slice(&40u16.to_le_bytes());
        d[0x30..0x32].copy_from_slice(&3u16.to_le_bytes());
        d[0x32..0x34].copy_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&[0; 40]);
        for w in [0u32, 2, 0, 0, symoff, sym.len() as u32, 2, 0, 4, 16] {
            d.extend_from_slice(&w.to_le_bytes());
        }
        for w in [0u32, 3, 0, 0, stroff, strtab.len() as u32, 0, 0, 1, 0] {
            d.extend_from_slice(&w.to_le_bytes());
        }
        d
    }

    #[test]
    fn ram_text() {
        let ok = elf_with_symbols(&[(b"_ram_text_start", 0x4FF10200), (b"_ram_text_end", 0x4FF10280)]);
        assert!(check_ram_text(&ok).unwrap().is_empty());
        let out = elf_with_symbols(&[(b"_ram_text_start", 0x42000000), (b"_ram_text_end", 0x42000080)]);
        assert!(!check_ram_text(&out).unwrap().is_empty());
        let empty = elf_with_symbols(&[(b"_ram_text_start", 0x4FF10200), (b"_ram_text_end", 0x4FF10200)]);
        assert!(!check_ram_text(&empty).unwrap().is_empty());
        assert!(!check_ram_text(&elf_with_symbols(&[(b"other", 1)])).unwrap().is_empty());
    }

    #[test]
    fn bin_checks() {
        assert!(check_bin(&binimg(0x4FF10000, &[(0x4FF10000, 0x190C)])).unwrap().is_empty());
        assert!(check_bin(&binimg(0x4FF01000, &[(0x4FF01000, 0x39BD0)])).unwrap().is_empty(), "#740 window");
        assert!(!check_bin(&binimg(0x4FF00C00, &[(0x4FF00C00, 0x80)])).unwrap().is_empty(), "the handoff page");
        assert_eq!(check_bin(&binimg(0x4FF10000, &[(0x4FF10000, 16), (0x40000000, 16)])).unwrap().len(), 1);
        assert!(!check_bin(&binimg(0x4FF20000, &[(0x4FF10000, 16)])).unwrap().is_empty());
        assert!(check_bin(&binimg(0x4FF10000, &[(0x4FF10000, 16)])[..26]).is_err());
    }

    #[test]
    fn load_ram_gate() {
        assert!(load_ram_problems(&binimg(0x4FF10000, &[(0x4FF10000, 0x190C)])).is_empty());
        // up to LR_LOAD_HI is allowed here (not by check_elf/check_bin: their window is #658's)
        assert!(load_ram_problems(&binimg(0x4FF10000, &[(0x4FF10000, LR_LOAD_HI - 0x4FF1_0000)])).is_empty());
        assert!(!load_ram_problems(&binimg(0x4FF10000, &[(0x4FF10000, LR_LOAD_HI - 0x4FF1_0000 + 1)])).is_empty());
        let flash = load_ram_problems(&binimg(0x4FF10000, &[(0x42000000, 16)]));
        assert!(flash[0].contains("flash-mapped"), "{flash:?}");
        assert!(!load_ram_problems(&binimg(0x40000000, &[(0x4FF10000, 16)])).is_empty(), "entry in flash");
        assert!(!load_ram_problems(&binimg(0x4FF10000, &[])).is_empty());
        assert!(!load_ram_problems(&binimg(0x4FF10000, &[(0x4FF10000, 16)])[..30]).is_empty());
        assert!(!load_ram_problems(b"garbage").is_empty());
        // #740: the whole low 64 KB (probe-low, and the kernel from 0x4FF01000), but nothing below L2MEM
        assert!(load_ram_problems(&binimg(0x4FF10000, &[(0x4FF00000, 0x10000), (0x4FF10000, 16)])).is_empty());
        // #777, #800: the link window's top (0x4FF3ABD0) and the old #777 end 0x4FF39BB0 are refused (the download corrupts
        // them); an image ending at the intact bound loads
        assert!(!load_ram_problems(&binimg(0x4FF01000, &[(0x4FF01000, 0x39BD0)])).is_empty());
        assert!(!load_ram_problems(&binimg(0x4FF01000, &[(0x4FF01000, 0x4FF3_A9C0 - 0x4FF0_1000)])).is_empty());
        assert!(!load_ram_problems(&binimg(0x4FF01000, &[(0x4FF01000, 0x4FF3_9BB0 - 0x4FF0_1000)])).is_empty());
        assert!(load_ram_problems(&binimg(0x4FF01000, &[(0x4FF01000, 0x4FF3_8FC0 - 0x4FF0_1000)])).is_empty());
        assert!(!load_ram_problems(&binimg(0x4FF10000, &[(0x4FEFFFF0, 0x20)])).is_empty());
        assert!(!load_ram_problems(&binimg(0x4FEFFFFC, &[(0x4FF00000, 0x20)])).is_empty(), "entry below L2MEM");
        assert!(load_ram_problems(&elf(&[(0x4FF10000, 0x100, 0x100), (0x4FF40000, 0, 0x4000)])).is_empty());
        assert!(!load_ram_problems(&elf(&[(0x80000000, 0x100, 0x100)])).is_empty());
        assert!(!load_ram_problems(&elf(&[(0x4FF10000, 0, 0x100000)])).is_empty(), "bss past L2MEM");
        assert!(!load_ram_problems(&elf(&[])).is_empty(), "no loadable segment");
        let mut be = elf(&[(0x4FF10000, 0x100, 0x100)]);
        be[5] = 2;
        assert_eq!(load_ram_problems(&be), ["ELF is not 32-bit little-endian"]);
    }
}
