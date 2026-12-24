//! The table of words that move with an app (#756, `kcore::moves`), from the relocations the linker leaves in the ELF with
//! `--emit-relocs`.
//!
//! Text and data lie the same distance apart at every place, so only absolute addresses move: `R_RISCV_32` words and the
//! `lui` of `R_RISCV_HI20`. Every other relocation of a loaded section has to be of a kind known to be right at every place;
//! anything else is refused by its name, because an app that is moved wrongly fails somewhere far from here.
use crate::elf::{Built, Section, Symbol};
use lichen_kcore::moves::VERSION;
use std::collections::BTreeMap;

const SHT_RELA: u32 = 4;
const SHT_REL: u32 = 9;
const OP_LUI: u32 = 0x37;

/// What a relocation asks of the table.
enum Kind {
    /// Nothing to do with a place, or the second half of a pair whose first half says it all.
    Still,
    /// The distance from the instruction to its target, which must be the app's own.
    Relative,
    Word,
    Lui,
    /// Half of a difference of two addresses, +1 or -1: the halves at one offset must cancel.
    Half(i32),
}

fn kind(ty: u32) -> Option<Kind> {
    Some(match ty {
        // NONE, PCREL_LO12_I/S (of a PCREL_HI20), LO12_I/S (the low 12 bits), ALIGN, RELAX
        0 | 24 | 25 | 27 | 28 | 43 | 51 => Kind::Still,
        // BRANCH, JAL, CALL, CALL_PLT, PCREL_HI20, RVC_BRANCH, RVC_JUMP, 32_PCREL
        16 | 17 | 18 | 19 | 23 | 44 | 45 | 57 => Kind::Relative,
        1 => Kind::Word,
        26 => Kind::Lui,
        35 => Kind::Half(1),
        39 => Kind::Half(-1),
        _ => return None,
    })
}

/// The name of a relocation this tool does not take, as far as one may meet it.
fn name(ty: u32) -> String {
    let n = match ty {
        2 => "R_RISCV_64",
        3 => "R_RISCV_RELATIVE",
        20 => "R_RISCV_GOT_HI20",
        21 => "R_RISCV_TLS_GOT_HI20",
        22 => "R_RISCV_TLS_GD_HI20",
        29 => "R_RISCV_TPREL_HI20",
        33 => "R_RISCV_ADD8",
        34 => "R_RISCV_ADD16",
        37 => "R_RISCV_SUB8",
        38 => "R_RISCV_SUB16",
        46 => "R_RISCV_RVC_LUI",
        52 => "R_RISCV_SUB6",
        53 => "R_RISCV_SET6",
        54 => "R_RISCV_SET8",
        55 => "R_RISCV_SET16",
        56 => "R_RISCV_SET32",
        60 => "R_RISCV_SET_ULEB128",
        61 => "R_RISCV_SUB_ULEB128",
        _ => return format!("relocation type {ty}"),
    };
    n.into()
}

/// The words of the flat image that move, by offset from its start, rising. None when the ELF has no relocations of a
/// loaded section: it was linked without `--emit-relocs`, or stripped.
pub fn words(b: &Built) -> Result<Option<Vec<usize>>, String> {
    let (mut found, mut halves, mut seen) = (BTreeMap::new(), BTreeMap::new(), false);
    for rel in b.sections.iter().filter(|s| s.ty == SHT_RELA || s.ty == SHT_REL) {
        let sec = b.sections.get(rel.info as usize).ok_or("a relocation section names no section")?;
        if !sec.alloc() {
            continue;
        }
        if rel.ty == SHT_REL || !rel.size.is_multiple_of(12) {
            return Err(format!("{}: relocations of a form that RISC-V does not use", sec.name));
        }
        seen = true;
        let (words, _) = b.bytes(rel)?.as_chunks::<4>();
        let (relocations, _) = words.as_chunks::<3>();
        for r in relocations {
            one(b, sec, rel, r.map(u32::from_le_bytes), &mut found, &mut halves)?;
        }
    }
    if let Some((at, _)) = halves.iter().find(|(_, n)| **n != 0) {
        return Err(format!("the word at image offset {at:#x} is half of an address difference (R_RISCV_ADD32/SUB32)"));
    }
    Ok(seen.then(|| found.into_keys().collect()))
}

/// One relocation `[offset, info, addend]` of section `sec`.
fn one(
    b: &Built,
    sec: &Section,
    rel: &Section,
    [offset, info, addend]: [u32; 3],
    found: &mut BTreeMap<usize, ()>,
    halves: &mut BTreeMap<usize, i32>,
) -> Result<(), String> {
    let ty = info & 0xFF;
    let kind = kind(ty).ok_or_else(|| {
        format!("{} at {offset:#x} in {}: this kind cannot be moved to another place", name(ty), sec.name)
    })?;
    if matches!(kind, Kind::Still) {
        return Ok(());
    }
    let sym = b.symbol(rel.link, info >> 8)?;
    let target = sym.value.wrapping_add(addend);
    // a symbol without a section is a constant, unless it lies in the app (the linker script's own symbols)
    let own = match sym.section {
        Some(i) => b.sections.get(i as usize).is_some_and(Section::alloc),
        None => b.in_windows(target),
    };
    let at = || b.image_offset(offset).ok_or_else(|| format!("{offset:#x} in {} is not in the image", sec.name));
    match kind {
        Kind::Relative if !own => Err(outside(&sym, offset, sec)),
        Kind::Half(n) => {
            *halves.entry(at()?).or_insert(0) += if own { n } else { 0 };
            Ok(())
        }
        Kind::Word | Kind::Lui if own => {
            let at = at()?;
            let word = b.word(at).ok_or("a relocation past the image's end")?;
            // the linker has put the address there: what is read back must be it, or this is not the word meant
            let is = match kind {
                Kind::Word => word == target,
                _ => word & 0x7F == OP_LUI && word >> 12 == target.wrapping_add(0x800) >> 12,
            };
            if !is {
                return Err(format!("the word at {offset:#x} in {} is not the address {target:#x}", sec.name));
            }
            if found.insert(at, ()).is_some() {
                return Err(format!("two addresses at {offset:#x} in {}", sec.name));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn outside(sym: &Symbol, offset: u32, sec: &Section) -> String {
    format!(
        "the code at {offset:#x} in {} reaches {:#x} by its distance, and that is not in the app: it would miss it at \
         another place",
        sec.name, sym.value
    )
}

/// The table's bytes for `words` (rising).
pub fn encode(words: &[usize]) -> Vec<u8> {
    let mut out = VERSION.to_le_bytes().to_vec();
    out.extend_from_slice(&(words.len() as u32).to_le_bytes());
    let mut last = 0;
    for &w in words {
        let mut step = w - last;
        last = w;
        while step >= 0x80 {
            out.push(step as u8 | 0x80);
            step >>= 7;
        }
        out.push(step as u8);
    }
    out
}
