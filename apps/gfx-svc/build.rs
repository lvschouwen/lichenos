//! Writes the manifest blob (`.lichen.manifest`, see main.rs) with the encoder the kernel decodes with, and passes
//! the system-window linker script build.sh wrote (no script: a host build for clippy and tests).
use lichen_abi::manifest::Manifest;
use lichen_abi::svc::id;

fn main() {
    let m = Manifest {
        abi: lichen_abi::ABI_VERSION,
        // it keeps the notices and shows them as a banner (#953): the kernel tells it who posted and when it may
        caps: lichen_abi::manifest::cap::NOTICES,
        // the kernel's display side, which no other manifest names (`SD_SERVICES`), and for the notices the system service and
        // the audio service, which makes their tone (#874)
        services: 1 << id::DISPLAY | 1 << id::SYSTEM | 1 << id::AUDIO,
        heap_max: 0,
        // four surfaces of at most a screen each (the object table's per-process cap), with the room a pool needs
        shm_max: 4 * 1_048_576,
        handles: 24,
        cpu_permille: 600,
        name: "gfx-svc",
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
