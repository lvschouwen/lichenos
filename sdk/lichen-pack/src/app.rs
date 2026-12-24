//! From what `cargo build` left to what the badge takes, in one step (#756): the small ELF with the table of words that
//! move, checked by the badge's own loader (`kcore::elf`), and tried at another place.
use crate::elf::Built;
use crate::{reloc, SECTION};
use lichen_abi::manifest::Manifest;
use lichen_kcore::{elf, life, moves};

/// What the kernel's staging memory holds of a flat image (`kernel/src/prod/svc.rs`, `FLAT_MAX`).
const FLAT_MAX: usize = 256 * 1024;

#[derive(Debug)]
pub struct App {
    pub elf: Vec<u8>,
    /// The flat image, as `objcopy -O binary` makes it.
    pub bin: Vec<u8>,
    /// How many words move, and the table's bytes; None: the app runs only at the place it was linked for.
    pub moves: Option<(usize, usize)>,
}

/// What an author is told when the ELF has no relocations.
pub const FIXED: &str = "this app runs only at the place it was linked for, and not while another app is there: the ELF \
    has no relocations. Add \"-C\", \"link-arg=--emit-relocs\" to the rustflags in .cargo/config.toml, do not strip the \
    ELF, and build again.";

/// Makes the badge's ELF of `built`, the unstripped ELF of a release build.
pub fn app(built: &[u8]) -> Result<App, String> {
    let b = Built::read(built)?;
    let words = reloc::words(&b)?;
    let table = words.as_ref().map(|w| reloc::encode(w));
    let out = b.slim(&[".stack", SECTION], table.as_deref())?;
    crate::pack(&out, &b.image)?;
    if table.is_some() {
        moved_and_back(&out, &b.image)?;
    }
    Ok(App { elf: out, bin: b.image, moves: words.zip(table).map(|(w, t)| (w.len(), t.len())) })
}

/// The place an app is linked for, its flat image and its table of words that move.
type Admitted<'a> = (usize, Vec<u8>, Option<&'a [u8]>);

/// The loader's own answer to `file`: the place it is linked for, its flat image and its table. The kernel does this at
/// the install and at every launch, so a file it would refuse is refused here.
pub fn admit(file: &[u8]) -> Result<Admitted<'_>, String> {
    let blob = crate::section(file, SECTION)?.ok_or("no manifest")?;
    let m = Manifest::decode(blob).map_err(|e| format!("the manifest does not decode: {e:?}"))?;
    let mut out = vec![0u8; FLAT_MAX];
    let (place, app) = elf::load_installed(file, m.name.as_bytes(), &mut out)
        .map_err(|e| format!("the badge's loader refuses this app: {e:?}"))?;
    let (n, table) = (app.image_len, app.moves);
    out.truncate(n);
    Ok((place, out, table))
}

/// `file`'s flat image as the kernel makes it for place `to`.
pub fn image_at(file: &[u8], to: usize) -> Result<Vec<u8>, String> {
    let (from, mut img, table) = admit(file)?;
    let table = table.ok_or(FIXED)?;
    let (slot, _) = life::group_for(to, &img).map_err(|e| format!("place {to}: {e:?}"))?;
    if !moves::apply(table, &mut img, from, to) {
        return Err("the table does not fit the image".into());
    }
    lichen_kcore::image::validate(&img, &slot).map_err(|e| format!("moved to place {to}: {e:?}"))?;
    Ok(img)
}

/// The image passes the loader's checks at every place its size may have, and is itself again when it comes back.
fn moved_and_back(file: &[u8], bin: &[u8]) -> Result<(), String> {
    let (from, img, table) = admit(file)?;
    let table = table.ok_or("the table is not in the file")?;
    for to in life::GROUP_FIRST..life::PLACES {
        if life::group_for(to, &img).is_err() {
            continue;
        }
        let mut there = image_at(file, to)?;
        if !moves::apply(table, &mut there, to, from) || there != bin {
            return Err(format!("the image moved to place {to} and back is not itself"));
        }
    }
    Ok(())
}
