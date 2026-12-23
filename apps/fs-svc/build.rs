//! Writes the manifest blob (`.lichen.manifest`, see main.rs) with the encoder the kernel decodes with, and passes
//! the system-window linker script build.sh wrote (no script: a host build for clippy and tests).
use lichen_abi::manifest::Manifest;
use lichen_abi::svc::id;

fn main() {
    let m = Manifest {
        abi: lichen_abi::ABI_VERSION,
        caps: 0,
        // the kernel's block side, which no other manifest names (`SD_SERVICES`)
        services: 1 << id::BLK,
        heap_max: 0,
        // the structural check's memory (#960), held only while one runs
        shm_max: 128 * 1024,
        handles: 8,
        cpu_permille: 300,
        name: "fs-svc",
        version: "0.1.0",
    };
    let mut buf = [0u8; lichen_abi::manifest::MAX_LEN];
    let n = m.encode(&mut buf).expect("manifest encodes");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("manifest.bin");
    std::fs::write(out, &buf[..n]).unwrap();
    println!("cargo:rerun-if-env-changed=LICHEN_APP_LD");
    if let Ok(ld) = std::env::var("LICHEN_APP_LD") {
        println!("cargo:rerun-if-changed={ld}");
        println!("cargo:rustc-link-arg=-T{ld}");
    }
}
