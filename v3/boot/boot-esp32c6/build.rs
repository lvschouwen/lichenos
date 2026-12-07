// The C6 stage is linked where IDF's C6 bootloader keeps its loader and data (boot_core::c6::STAGE_RAM): the ROM loads
// it there from flash 0x0, and the kernel's window ends below it.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-env-changed=LICHEN_STAGE_BUILD");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=src/boot.S");
    println!("cargo:rustc-link-arg=-T{dir}/link.ld");
}
