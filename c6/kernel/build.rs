// The C6 kernel is a RAM image the stage loads into boot_core::c6::KERNEL_WINDOW (0x40800000..0x4086E610).
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-env-changed=LICHEN_C6_BUILD");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=src/start.S");
    println!("cargo:rustc-link-arg=-T{dir}/link.ld");
}
