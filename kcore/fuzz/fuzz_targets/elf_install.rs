//! The ELF admission an install and a launch make (`elf::load_installed`, #634): any bytes, never a panic or an
//! out-of-bounds write, and an Ok result is an image that fits its place. One with a table of words that move (#756)
//! moves to every place its size may have, and is there an image of that place and of no other.
#![no_main]
use libfuzzer_sys::fuzz_target;
use lichen_abi::manifest::Manifest;
use lichen_kcore::life::{group_for, link_group, PLACES};
use lichen_kcore::{elf, image, moves};

fuzz_target!(|data: &[u8]| {
    let mut out = vec![0u8; 0x40000];
    let _ = elf::text_base(data);
    // under the name it gives itself, or every app but one would stop at its name
    let name = elf::manifest_of(data).ok().and_then(|m| Manifest::decode(m).ok()).map_or("hello", |m| m.name);
    let Ok((own, app)) = elf::load_installed(data, name.as_bytes(), &mut out) else { return };
    assert!(app.image_len <= out.len());
    let Some(table) = app.moves else { return };
    let img = &out[..app.image_len];
    let (_, k) = group_for(own, img).expect("an admitted image names its group");
    let slots = || (0..PLACES).filter_map(|i| Some((i, link_group(i, k).ok()?)));
    for (to, _) in slots() {
        let mut there = img.to_vec();
        assert!(moves::apply(table, &mut there, own, to), "a checked table applies");
        for (i, slot) in slots() {
            assert_eq!(image::validate(&there, &slot).is_ok(), i == to, "moved from {own} to {to}, asked at {i}");
        }
    }
});
