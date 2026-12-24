// The C6 stage is linked where IDF's C6 bootloader keeps its loader and data (boot_core::c6::STAGE_RAM): the ROM loads
// it there from flash 0x0, and the kernel's window ends below it.
fn main() {
    println!("cargo:rerun-if-env-changed=LICHEN_STAGE_BUILD");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=src/boot.S");
    // relative to the workspace root, where rustc links: a build directory that moves to another checkout stays good (#737)
    println!("cargo:rustc-link-arg=-Tboot-esp32c6/link.ld");
}
