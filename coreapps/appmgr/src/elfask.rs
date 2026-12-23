//! What an app copied to the card by hand asks for (#968): nobody is asked about it, so its details say what it gets.
//! The manifest is the ELF's section `.lichen.manifest`, found as the kernel finds it (`kcore::elf`): any other way of
//! looking could be shown something else than what is started. Read in small pieces; an app is not held in memory.
use lichen_sdk::abi::manifest::{cap, heap_block, FORMAT, MAGIC, SD_LIMITS};
use lichen_sdk::fs::{FileId, Fs, Whence};
use lichen_sdk::Os;

const SECTION: &[u8; 17] = b".lichen.manifest\0";
const HDR: usize = 52;
const SHDR: usize = 40;
/// More sections than an app has: a file that claims more is not read through.
const SECTIONS_MAX: u32 = 96;

/// What the app gets when it starts: its manifest's requests cut to what a card app may hold.
pub struct Asked {
    pub caps: u32,
    pub services: u32,
    pub heap: u32,
    pub shm: u32,
}

fn fill<O: Os>(fs: &mut Fs<O>, f: FileId, at: u64, out: &mut [u8]) -> Option<()> {
    fs.seek(f, Whence::Set, i64::try_from(at).ok()?).ok()?;
    (fs.read_to_end(f, out).ok()? == out.len()).then_some(())
}

fn word(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|w| w.try_into().ok()).map_or(0, u32::from_le_bytes)
}

fn half(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 2).and_then(|w| w.try_into().ok()).map_or(0, |w| u32::from(u16::from_le_bytes(w)))
}

/// None when `f` holds no manifest the kernel would read.
pub fn asked<O: Os>(fs: &mut Fs<O>, f: FileId) -> Option<Asked> {
    let mut h = [0; HDR];
    fill(fs, f, 0, &mut h)?;
    let (shoff, shnum, strndx) = (u64::from(word(&h, 32)), half(&h, 48), half(&h, 50));
    if !h.starts_with(b"\x7fELF") || half(&h, 46) != SHDR as u32 || shnum > SECTIONS_MAX || strndx >= shnum {
        return None;
    }
    let section = |fs: &mut Fs<O>, i: u32| {
        let mut s = [0; SHDR];
        fill(fs, f, shoff + u64::from(i) * SHDR as u64, &mut s).map(|()| s)
    };
    let names = u64::from(word(&section(fs, strndx)?, 16));
    for i in 0..shnum {
        let s = section(fs, i)?;
        let mut name = [0; SECTION.len()];
        // a shorter name at the very end of the file is not this one
        if fill(fs, f, names + u64::from(word(&s, 0)), &mut name).is_none() || name != *SECTION {
            continue;
        }
        // magic u32, format u16, abi u32, caps u32, services u32, heap_max u32, shm_max u32
        let mut m = [0; 26];
        fill(fs, f, u64::from(word(&s, 16)), &mut m)?;
        if word(&m, 0) != MAGIC || half(&m, 4) != u32::from(FORMAT) {
            return None;
        }
        let heap = word(&m, 18);
        return Some(Asked {
            caps: word(&m, 10) & cap::SD_CEILING,
            services: word(&m, 14),
            heap: heap_block(heap).unwrap_or(heap),
            shm: word(&m, 22).min(SD_LIMITS.shm_max),
        });
    }
    None
}
