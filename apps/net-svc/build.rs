//! Writes the manifest blob (`.lichen.manifest`, see main.rs) with the encoder the kernel decodes with, and passes
//! the system-window linker script build.sh wrote (no script: a host build for clippy and tests).
use lichen_abi::manifest::Manifest;
use lichen_abi::svc::id;

/// The heap grant: `Class::STANDARD.heap_grant(SERVICE_OVERHEAD)` = 176,128 B of socket buffers + 64 KiB for the typed state and
/// the stack (main.rs asserts the two agree). The kernel rounds it up to a 256 KiB heap block (`manifest::service_heap_block`).
const HEAP_MAX: u32 = 176_128 + 65_536;

fn main() {
    let m = Manifest {
        abi: lichen_abi::ABI_VERSION,
        // TIME_SET: the time sync (#872) sets the network clock; no other image holds it (tools/test_time_set_holders.py)
        caps: lichen_abi::manifest::cap::TIME_SET,
        // the kernel's frame side (named by no other manifest), the random service (the stack's sequence-number seed and
        // the time sync's nonces) and the system service (TIME_GET, TIME_SET, TIME_SYNC)
        services: 1 << id::NETLINK | 1 << id::RNG | 1 << id::SYSTEM,
        heap_max: HEAP_MAX,
        shm_max: 0,
        handles: 8,
        cpu_permille: 300,
        name: "net-svc",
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
