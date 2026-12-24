// The C6 kernel is a RAM image the stage loads into boot_core::c6::KERNEL_WINDOW (0x40800000..0x4086E610).
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-env-changed=LICHEN_C6_BUILD");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=src/start.S");
    println!("cargo:rustc-link-arg=-T{dir}/link.ld");
    // the radio's symbols (the PAC's vector, esp-hal's runtime names): only when esp-radio is linked (#734's recovery
    // build is radio-less)
    println!("cargo:rerun-if-changed=radio.ld");
    if std::env::var("CARGO_FEATURE_RADIO").is_ok() {
        println!("cargo:rustc-link-arg=-T{dir}/radio.ld");
    }
    println!("cargo:rerun-if-changed=ble.ld");
    if std::env::var("CARGO_FEATURE_BLE").is_ok() {
        println!("cargo:rustc-link-arg=-T{dir}/ble.ld");
    }
}
