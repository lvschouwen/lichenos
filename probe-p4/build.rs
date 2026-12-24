fn main() {
    // relative to the workspace root, where rustc links: a build directory that moves to another checkout stays good (#737)
    println!("cargo::rustc-check-cfg=cfg(probe_app)");
    if std::env::var("LICHEN_PROBE_RUN").as_deref() == Ok("app") {
        // #608 step 3b: an app image for the bootloader, with its esp_app_desc_t (app_desc.rs)
        println!("cargo:rustc-cfg=probe_app");
        println!("cargo:rustc-link-arg=-Lprobe-p4");
        println!("cargo:rustc-link-arg=-Tprobe-p4/link-app.ld");
    } else {
        println!("cargo:rustc-link-arg=-Tprobe-p4/link.ld");
    }
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=link-app.ld");
    println!("cargo:rerun-if-changed=src/asm.S");
    println!("cargo:rerun-if-env-changed=LICHEN_PROBE_RUN");
}
