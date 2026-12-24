//! Writes the app linker script to OUT_DIR and puts OUT_DIR on the link search path, so an app links with
//! `-C link-arg=-Tlichen-app.ld` (its .cargo/config.toml) and needs no build script of its own.
//!
//! Apps are linked at fixed addresses (their slot), and the kernel moves one that lichen-pack made a table for to any free
//! place (#756), so an author need not choose: LICHEN_APP_TEXT, LICHEN_APP_DATA
//! and LICHEN_APP_LEN (hex or decimal) override the defaults: the badge's PSRAM link place 8, the first place an SD app
//! may run at (kcore `procman::SYSTEM_PLACES` keeps 0-2 for the core apps and 3-7 for the services; #634).
use std::{env, fs, path::PathBuf};

const DEFAULTS: [(&str, &str, u64); 3] = [
    ("@TEXT@", "LICHEN_APP_TEXT", 0x4840_0000),
    ("@DATA@", "LICHEN_APP_DATA", 0x4870_0000),
    ("@LEN@", "LICHEN_APP_LEN", 0x1_0000),
];

/// What the kernel keeps free at the top of the data place (kcore image.rs `STACK_RESERVE`; tests/link_script.rs compares).
const RESERVE: &str = "4096";

fn number(var: &str, default: u64) -> u64 {
    match env::var(var) {
        Err(_) => default,
        Ok(s) => {
            let s = s.trim();
            let parsed = match s.strip_prefix("0x") {
                Some(hex) => u64::from_str_radix(hex, 16),
                None => s.parse(),
            };
            parsed.unwrap_or_else(|_| panic!("{var}={s:?} is not a number"))
        }
    }
}

fn main() {
    let mut ld = fs::read_to_string("link/app.ld.in").expect("link/app.ld.in");
    ld = ld.replace("@ABI@", &lichen_abi::ABI_VERSION.to_string());
    ld = ld.replace("@RESERVE@", RESERVE);
    for (key, var, default) in DEFAULTS {
        ld = ld.replace(key, &format!("{:#x}", number(var, default)));
        println!("cargo:rerun-if-env-changed={var}");
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out.join("lichen-app.ld"), ld).unwrap();
    println!("cargo:rerun-if-changed=link/app.ld.in");
    println!("cargo:rustc-link-search=native={}", out.display());
}
