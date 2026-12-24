// The stage lives where the ROM loads the second stage: 0x4FF28ED0..0x4FF3ABD0 (#615). The RAM proof can be linked
// lower (LICHEN_BOOT_BASE=0x4FF10000, never below: the pre-#740 handoff page ends there, #740) when the ROM download
// mode does not leave that window alone; the length is
// the same either way. The region holds the loaded image, then bss and the stack.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-env-changed=LICHEN_BOOT_BASE");
    println!("cargo:rerun-if-env-changed=LICHEN_STAGE_BUILD");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=src/boot.S");
    let base = std::env::var("LICHEN_BOOT_BASE").unwrap_or_else(|_| "0x4FF28ED0".into());
    let base = u32::from_str_radix(base.trim_start_matches("0x"), 16).expect("LICHEN_BOOT_BASE is hex");
    assert!(
        base.is_multiple_of(16) && (0x4FF1_0000..=0x4FF2_8ED0).contains(&base),
        "LICHEN_BOOT_BASE outside 0x4FF10000..0x4FF28ED0"
    );
    std::fs::write(format!("{out}/region.ld"), format!("STAGE_BASE = {base:#x};\nSTAGE_LEN = 0x11D00;\n")).unwrap();
    // The public release keys (#886): the record the kernel reads at boot_core::fwkeys::FLASH_OFFSET.
    println!("cargo:rerun-if-changed=release-keys.txt");
    let keys = std::fs::read_to_string(format!("{dir}/release-keys.txt")).unwrap();
    let slots = boot_core::fwkeys::parse_source(&keys).unwrap_or_else(|e| panic!("release-keys.txt: {e}"));
    std::fs::write(format!("{out}/fwkeys.bin"), boot_core::fwkeys::record(&slots)).unwrap();
    println!("cargo:rustc-link-search={out}");
    // relative to the workspace root, where rustc links: a build directory that moves to another checkout stays good (#737)
    println!("cargo:rustc-link-arg=-Tboot-esp32p4/link.ld");
}
