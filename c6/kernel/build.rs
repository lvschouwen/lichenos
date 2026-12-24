// The C6 kernel is a RAM image the stage loads into boot_core::c6::KERNEL_WINDOW (0x40800000..0x4086E610).
fn main() {
    println!("cargo:rerun-if-env-changed=LICHEN_C6_BUILD");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=src/start.S");
    // relative to the workspace root, where rustc links: a build directory that moves to another checkout stays good (#737)
    println!("cargo:rustc-link-arg=-Tkernel/link.ld");
    // the radio's symbols (the PAC's vector, esp-hal's runtime names): only when esp-radio is linked (#734's recovery
    // build is radio-less)
    println!("cargo:rerun-if-changed=radio.ld");
    if std::env::var("CARGO_FEATURE_RADIO").is_ok() {
        println!("cargo:rustc-link-arg=-Tkernel/radio.ld");
        // what became of each frame, for the transmit power (acks.rs)
        println!("cargo:rustc-link-arg=--wrap=esp_wifi_set_tx_done_cb");
    }
    println!("cargo:rerun-if-changed=ble.ld");
    if std::env::var("CARGO_FEATURE_BLE").is_ok() {
        println!("cargo:rustc-link-arg=-Tkernel/ble.ld");
    }
}
