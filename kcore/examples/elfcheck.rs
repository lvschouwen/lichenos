//! #634 gate tool (sdk/check.sh): load an SDK app ELF the way the kernel will (`elf::load_installed`: an SD
//! place or a group of them, as an SD app) and require its flat image to be byte for byte the `objcopy -O binary`
//! file built from it. Usage: `elfcheck <app.elf> <app.bin>`.
//!
//! With a place (#756), `elfcheck <app.elf> <app.bin> <place>`: the image is moved there as the kernel moves it, and
//! `<app.bin>` is the same app linked for that place. The two must be the same bytes.
use lichen_abi::manifest::Manifest;
use lichen_kcore::{elf, moves};
use std::process::exit;

/// The kernel's buffer for a flat image: a group of four places.
const FLAT_MAX: usize = 256 * 1024;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (elf_path, bin_path, to) = match &a[..] {
        [_, e, b] => (e, b, None),
        [_, e, b, p] if p.parse::<usize>().is_ok() => (e, b, p.parse::<usize>().ok()),
        _ => {
            eprintln!("usage: elfcheck <app.elf> <app.bin> [<place>]");
            exit(2)
        }
    };
    let (f, bin) = match (std::fs::read(elf_path), std::fs::read(bin_path)) {
        (Ok(f), Ok(b)) => (f, b),
        _ => {
            eprintln!("elfcheck: cannot read {elf_path} or {bin_path}");
            exit(2)
        }
    };
    let fail = |why: String| -> ! {
        eprintln!("elfcheck {elf_path}: {why}");
        exit(1)
    };
    let text = elf::text_base(&f).unwrap_or_else(|e| fail(format!("{e:?}")));
    let blob = elf::manifest_of(&f).unwrap_or_else(|e| fail(format!("{e:?}")));
    let name = Manifest::decode(blob).unwrap_or_else(|e| fail(format!("{e:?}"))).name;
    let mut out = vec![0u8; FLAT_MAX];
    let (place, app) = elf::load_installed(&f, name.as_bytes(), &mut out).unwrap_or_else(|e| fail(format!("{e:?}")));
    if let Some(to) = to {
        let table = app.moves.unwrap_or_else(|| fail("no table of words that move".into()));
        if to == place || !moves::apply(table, &mut out[..app.image_len], place, to) {
            fail(format!("not moved from place {place} to {to}"));
        }
    }
    if out[..app.image_len] != bin[..] {
        fail(format!("flat image ({} B) differs from {bin_path} ({} B)", app.image_len, bin.len()));
    }
    if let Some(to) = to {
        println!("elfcheck: {} moved from place {place} to {to} is the image linked there", app.manifest.name);
        return;
    }
    println!(
        "elfcheck: {} {} at place {place} ({text:#x}): image {} B = objcopy, entry {:#x}, caps as SD {:#x}",
        app.manifest.name, app.manifest.version, app.image_len, app.entry, app.grant.caps
    );
}
