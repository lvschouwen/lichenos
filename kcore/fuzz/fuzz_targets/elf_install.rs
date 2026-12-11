//! The ELF admission an install and a launch make (`elf::load_installed`, #634): any bytes, never a panic or an
//! out-of-bounds write, and an Ok result is an image that fits its place.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut out = vec![0u8; 0x10000];
    let _ = lichen_kcore::elf::text_base(data);
    if let Ok((_, app)) = lichen_kcore::elf::load_installed(data, b"hello", &mut out) {
        assert!(app.image_len <= out.len());
    }
});
