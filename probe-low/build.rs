fn main() {
    // relative to the workspace root, where rustc links: a build directory that moves to another checkout stays good (#737)
    println!("cargo::rustc-check-cfg=cfg(low_load)");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rerun-if-changed=link-runtime.ld");
    println!("cargo:rerun-if-env-changed=LICHEN_PROBE_LOW_MODE");
    // One image, one job (build.sh): load = the ROM loads the pattern itself; arm/verify = runtime only, for the
    // retention check across a reset (both pass the current load-ram gate, which ends at 0x4FF10000).
    let mode = std::env::var("LICHEN_PROBE_LOW_MODE").unwrap_or_else(|_| "load".into());
    assert!(matches!(mode.as_str(), "load" | "arm" | "verify"), "LICHEN_PROBE_LOW_MODE: load | arm | verify");
    if mode == "load" {
        println!("cargo:rustc-cfg=low_load");
        println!("cargo:rustc-link-arg=-Tprobe-low/link.ld");
    } else {
        println!("cargo:rustc-link-arg=-Tprobe-low/link-runtime.ld");
    }
    println!("cargo:rustc-env=LICHEN_PROBE_LOW_MODE={mode}");
}
