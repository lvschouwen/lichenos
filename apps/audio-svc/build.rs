//! Writes the manifest blob (`.lichen.manifest`, see main.rs) with the encoder the kernel decodes with, and passes
//! the system-window linker script build.sh wrote (no script: a host build for clippy and tests).
use lichen_abi::manifest::{Manifest, SVC_HEAP_BLOCK_MIN};
use lichen_abi::svc::{audio, id};

/// Connections with shared memory at once (`lichen_audio::service::CLIENTS`; main.rs asserts that they agree).
const CLIENTS: u32 = 4;

fn main() {
    let m = Manifest {
        abi: lichen_abi::ABI_VERSION,
        caps: 0,
        // the kernel's sound output, which no other manifest names (`SD_SERVICES`), and the system service for the volume
        services: 1 << id::SNDOUT | 1 << id::SYSTEM,
        // the smallest block of its own (`manifest::service_heap_block`): the clients and streams do not fit in the data place
        // beside the stack
        heap_max: SVC_HEAP_BLOCK_MIN,
        shm_max: CLIENTS * audio::BLOCK_BYTES as u32,
        // the endpoint, the notification, the sound output, the system service, a block for each client, and the one on its
        // way to a client
        handles: 11,
        // it works only while something plays. Seven streams take a small part of this; what counts is that a busy app does
        // not make the next block late
        cpu_permille: 400,
        name: "audio-svc",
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
