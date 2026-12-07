//! #634 gate tool (sdk/check.sh): load an SDK app ELF the way the kernel will (`elf::text_base`, `elf::sd_place_of`,
//! `life::link_slot`, `elf::load` as an SD app) and require its flat image to be byte for byte the `objcopy -O binary`
//! file built from it. Usage: `elfcheck <app.elf> <app.bin>`.
use lichen_abi::manifest::Origin;
use lichen_kcore::{elf, life};
use std::process::exit;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let [_, elf_path, bin_path] = &a[..] else {
        eprintln!("usage: elfcheck <app.elf> <app.bin>");
        exit(2)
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
    let place = elf::sd_place_of(text).unwrap_or_else(|| fail(format!("text {text:#x} is no SD link place")));
    let slot = life::link_slot(place).unwrap_or_else(|| fail(format!("no slot for place {place}")));
    let mut out = vec![0u8; slot.len];
    let app = elf::load(&f, &slot, Origin::Sd, &mut out).unwrap_or_else(|e| fail(format!("{e:?}")));
    if out[..app.image_len] != bin[..] {
        fail(format!("flat image ({} B) differs from {bin_path} ({} B)", app.image_len, bin.len()));
    }
    println!(
        "elfcheck: {} {} at place {place} ({text:#x}): image {} B = objcopy, entry {:#x}, caps as SD {:#x}",
        app.manifest.name, app.manifest.version, app.image_len, app.entry, app.grant.caps
    );
}
