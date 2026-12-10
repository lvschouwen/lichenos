use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(armv6m)");
    if env::var("TARGET").expect("Cargo target").starts_with("thumbv6m-") {
        println!("cargo:rustc-cfg=armv6m");
    }
}
