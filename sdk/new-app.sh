#!/usr/bin/env bash
# Starts a Lichen app in a fresh directory, outside any repository (#627):
#
#     sdk/new-app.sh <dir> <name> [--sdk <path to sdk/lichen-sdk>]
#
# writes <dir>/{Cargo.toml, rust-toolchain.toml, .cargo/config.toml, src/main.rs}: a hello app with its manifest, built
# with plain `cargo build --release` (target and linker script come from .cargo/config.toml and the SDK's build.rs).
# No cargo-generate, nothing but this script and the sdk/ directory. `sdk/check.sh` runs it into a temp directory and
# builds the result, so these instructions cannot rot.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
dir=${1:?usage: new-app.sh <dir> <name> [--sdk <path>]}
name=${2:?usage: new-app.sh <dir> <name> [--sdk <path>]}
sdk=$here/lichen-sdk
if [ "${3:-}" = --sdk ]; then sdk=$(cd "${4:?--sdk needs a path}" && pwd); fi
# The name is also the manifest's: lowercase letters, digits and '-', at most 16 (the manifest allows 32; a short name fits every list).
if ! [[ $name =~ ^[a-z][a-z0-9-]{0,15}$ ]]; then
  echo "new-app: the name must be 1-16 characters of a-z, 0-9 and '-', starting with a letter" >&2
  exit 2
fi
[ ! -e "$dir" ] || [ -z "$(ls -A "$dir")" ] || { echo "new-app: $dir is not empty" >&2; exit 2; }
mkdir -p "$dir/src" "$dir/.cargo"
cp "$here/examples/rust-toolchain.toml" "$dir/rust-toolchain.toml"
cp "$here/examples/.cargo/config.toml" "$dir/.cargo/config.toml"
# A lock file to start from keeps an offline build reproducible (cargo prunes what the app does not use).
[ ! -f "$here/examples/Cargo.lock" ] || cp "$here/examples/Cargo.lock" "$dir/Cargo.lock"
cat > "$dir/Cargo.toml" <<TOML
[package]
name = "$name"
version = "0.1.0"
edition = "2024"
license = "Apache-2.0"
publish = false

[workspace]

[dependencies]
lichen-sdk = { path = "$sdk" }

[profile.release]
opt-level = "s"
debug = true
panic = "abort"
lto = true
codegen-units = 1

[profile.dev]
panic = "abort"
TOML
cat > "$dir/src/main.rs" <<RS
#![no_std]
#![no_main]
use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println};

const SPEC: Spec = Spec {
    name: "$name",
    version: "0.1.0",
    caps: 0,
    services: 0, // no service: the console (WRITE) needs none
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 50,
};
manifest!(SPEC);

fn main(_: Args) {
    println!("$name: hello from outside the repo");
}
entry!(main);
RS
echo "new app in $dir: cd $dir && cargo build --release  (image: target/riscv32imac-unknown-none-elf/release/$name)"
echo "for the badge: lichen-pack app <image> --seed-file <file> --title <title> -o $name.pkg  (docs/sdk.md, Packaging an app)"
