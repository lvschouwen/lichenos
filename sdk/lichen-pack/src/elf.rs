//! The ELF that `cargo build` left, read with its symbols and relocations, and the small ELF that goes to the badge (#756):
//! the loaded bytes, the manifest and the table of words that move, nothing else.
//!
//! What the badge's loader makes of a file is not decided here: `app` hands the result to `kcore::elf`.
use lichen_kcore::life::link_slot;

const PT_LOAD: u32 = 1;
const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_NOBITS: u32 = 8;
const SHF_ALLOC: u32 = 2;
/// `st_shndx` from here on names no section (absolute, common); 0 is an undefined symbol.
const SHN_LORESERVE: u16 = 0xFF00;
const EHDR: usize = 52;
const PHDR: usize = 32;
const SHDR: usize = 40;

#[derive(Clone, Debug)]
pub struct Section {
    pub name: String,
    pub ty: u32,
    flags: u32,
    addr: u32,
    offset: u32,
    pub size: u32,
    pub link: u32,
    pub info: u32,
}

impl Section {
    /// Whether it takes memory when the app runs.
    pub fn alloc(&self) -> bool {
        self.flags & SHF_ALLOC != 0
    }
}

pub struct Symbol {
    pub value: u32,
    /// None: an absolute or undefined symbol.
    pub section: Option<u16>,
}

/// type, offset, vaddr, paddr, filesz, memsz, flags, align.
type Ph = [u32; 8];

pub struct Built<'a> {
    file: &'a [u8],
    pub sections: Vec<Section>,
    loads: Vec<Ph>,
    /// The text base the app was linked for.
    text: u32,
    /// Its data place's base.
    data: u32,
    /// The flat image, as `objcopy -O binary` makes it.
    pub image: Vec<u8>,
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, String> {
    let s = at.checked_add(2).and_then(|e| b.get(at..e)).ok_or("the ELF ends inside a header")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, String> {
    let s = at.checked_add(4).and_then(|e| b.get(at..e)).ok_or("the ELF ends inside a header")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn span(b: &[u8], offset: u32, size: u32) -> Result<&[u8], String> {
    let (o, n) = (offset as usize, size as usize);
    o.checked_add(n).and_then(|e| b.get(o..e)).ok_or_else(|| "a part of the ELF lies past its end".into())
}

fn text_of(strings: &[u8], at: u32) -> Result<String, String> {
    let tail = strings.get(at as usize..).ok_or("a name past the ELF's names")?;
    Ok(String::from_utf8_lossy(tail.split(|&c| c == 0).next().unwrap_or(tail)).into_owned())
}

fn sections(f: &[u8]) -> Result<Vec<Section>, String> {
    let (at, size, n, names) =
        (u32_at(f, 32)? as usize, u16_at(f, 46)? as usize, u16_at(f, 48)? as usize, u16_at(f, 50)? as usize);
    if size != SHDR || names >= n {
        return Err("the ELF has no section table to read".into());
    }
    let field = |i: usize, k: usize| u32_at(f, at.saturating_add(i * SHDR + 4 * k));
    let strings = span(f, field(names, 4)?, field(names, 5)?)?;
    (0..n)
        .map(|i| {
            Ok(Section {
                name: text_of(strings, field(i, 0)?)?,
                ty: field(i, 1)?,
                flags: field(i, 2)?,
                addr: field(i, 3)?,
                offset: field(i, 4)?,
                size: field(i, 5)?,
                link: field(i, 6)?,
                info: field(i, 7)?,
            })
        })
        .collect()
}

fn loads(f: &[u8]) -> Result<Vec<Ph>, String> {
    let (at, size, n) = (u32_at(f, 28)? as usize, u16_at(f, 42)? as usize, u16_at(f, 44)? as usize);
    if size != PHDR {
        return Err("the ELF has no program headers to read".into());
    }
    let mut out = Vec::new();
    for i in 0..n {
        let mut p: Ph = [0; 8];
        for (k, w) in p.iter_mut().enumerate() {
            *w = u32_at(f, at.saturating_add(i * PHDR + 4 * k))?;
        }
        if p[0] == PT_LOAD && p[5] > 0 {
            out.push(p);
        }
    }
    Ok(out)
}

impl<'a> Built<'a> {
    pub fn read(file: &'a [u8]) -> Result<Self, String> {
        if file.get(..6) != Some(b"\x7fELF\x01\x01") {
            return Err("not a 32-bit little-endian ELF".into());
        }
        let loads = loads(file)?;
        let filled = || loads.iter().filter(|p| p[4] > 0);
        let text = filled().map(|p| p[3]).min().ok_or("the ELF has nothing to load")?;
        // the loader says why the size or the place is wrong; here it only has to be small enough to build
        let mut image = Vec::new();
        for p in filled() {
            let (at, bytes) = ((p[3] - text) as usize, span(file, p[1], p[4])?);
            if at + bytes.len() > lichen_abi::PLACE_LEN_MAX as usize {
                return Err("the app is larger than any place, or its parts lie too far apart".into());
            }
            image.resize(image.len().max(at + bytes.len()), 0);
            image[at..at + bytes.len()].copy_from_slice(bytes);
        }
        let first = link_slot(0).ok_or("no places")?;
        let data = text.wrapping_add((first.data - first.text) as u32);
        Ok(Self { file, sections: sections(file)?, loads, text, data, image })
    }

    pub fn bytes(&self, s: &Section) -> Result<&'a [u8], String> {
        span(self.file, s.offset, s.size)
    }

    /// Symbol `i` of symbol table `table`.
    pub fn symbol(&self, table: u32, i: u32) -> Result<Symbol, String> {
        let t = self.bytes(self.sections.get(table as usize).ok_or("a relocation without a symbol table")?)?;
        let s =
            (i as usize).checked_mul(16).and_then(|at| t.get(at..at + 16)).ok_or("a relocation without a symbol")?;
        let section = u16_at(s, 14)?;
        Ok(Symbol { value: u32_at(s, 4)?, section: (1..SHN_LORESERVE).contains(&section).then_some(section) })
    }

    /// Whether `addr` lies in the app's text or data place, or just behind it.
    pub fn in_windows(&self, addr: u32) -> bool {
        let len = lichen_kcore::image::header_place_len(&self.image, lichen_abi::PLACE_LEN_MIN as usize).unwrap_or(0);
        [self.text, self.data].into_iter().any(|base| addr >= base && (addr - base) as usize <= len)
    }

    /// Where the byte that will be at `addr` lies in the flat image.
    pub fn image_offset(&self, addr: u32) -> Option<usize> {
        let p = self.loads.iter().find(|p| addr >= p[2] && addr - p[2] < p[4])?;
        Some((p[3] - self.text + (addr - p[2])) as usize)
    }

    pub fn word(&self, at: usize) -> Option<u32> {
        u32_at(&self.image, at).ok()
    }

    /// The ELF for the badge: this one's loaded parts and its sections `keep`, with `table` as section `.lichen.move`. What has no
    /// bytes in the file (`.stack`) keeps its size.
    pub fn slim(&self, keep: &[&str], table: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let mut out = self.file[..EHDR].to_vec();
        let mut phdrs = self.loads.clone();
        let mut at = EHDR + phdrs.len() * PHDR;
        out.resize(at, 0);
        for p in phdrs.iter_mut() {
            let bytes = span(self.file, p[1], p[4])?;
            (p[1], p[7]) = (at as u32, 4);
            out.extend_from_slice(bytes);
            out.resize(out.len().next_multiple_of(4), 0);
            at = out.len();
        }
        for (i, w) in phdrs.iter().flatten().enumerate() {
            out[EHDR + 4 * i..EHDR + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        let (mut names, mut table_out) = (vec![0u8], vec![[0u32; 10]]);
        let mut add = |out: &mut Vec<u8>, name: &str, ty: u32, addr: u32, size: u32, bytes: &[u8], flags: u32| {
            table_out.push([names.len() as u32, ty, flags, addr, out.len() as u32, size, 0, 0, 1, 0]);
            names.extend_from_slice(name.as_bytes());
            names.push(0);
            out.extend_from_slice(bytes);
        };
        for s in self.sections.iter().filter(|s| keep.contains(&s.name.as_str())) {
            let bytes = if s.ty == SHT_NOBITS { &[][..] } else { self.bytes(s)? };
            add(&mut out, &s.name, s.ty, s.addr, s.size, bytes, s.flags);
        }
        if let Some(t) = table {
            let name = core::str::from_utf8(lichen_kcore::moves::SECTION).expect("an ASCII name");
            add(&mut out, name, SHT_PROGBITS, 0, t.len() as u32, t, 0);
        }
        // the names last: their own is among them
        let own = names.len() as u32;
        names.extend_from_slice(b".shstrtab\0");
        table_out.push([own, SHT_STRTAB, 0, 0, out.len() as u32, names.len() as u32, 0, 0, 1, 0]);
        out.extend_from_slice(&names);
        out.resize(out.len().next_multiple_of(4), 0);
        let shoff = out.len() as u32;
        out.extend(table_out.iter().flatten().flat_map(|w| w.to_le_bytes()));
        out[28..32].copy_from_slice(&(EHDR as u32).to_le_bytes());
        out[32..36].copy_from_slice(&shoff.to_le_bytes());
        for (at, v) in [(44, phdrs.len()), (48, table_out.len()), (50, table_out.len() - 1)] {
            out[at..at + 2].copy_from_slice(&(v as u16).to_le_bytes());
        }
        Ok(out)
    }
}
