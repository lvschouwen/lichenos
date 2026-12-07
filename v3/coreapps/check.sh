#!/usr/bin/env bash
# The core apps gate (#635): fmt, host tests of the app logic (scripted platform and the SDK's mock kernel), clippy -D
# warnings on both targets, the app images built and checked by lichen-pack, and the licence check. v3/check.sh runs
# it. Own workspace like sdk/ and boot/; never `--workspace` for the target build.
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
SYSROOT_BIN=$(rustc --print sysroot)/lib/rustlib/$HOST/bin
step() { printf '\n== coreapps: %s\n' "$*"; }
export CARGO_TERM_COLOR=never

step "the toolchain pin is the repo's"
cmp rust-toolchain.toml ../rust-toolchain.toml

step "rustfmt"
cargo fmt --all -- --check

step "host tests"
cargo test --locked -q -p lichen-home --target $HOST

step "clippy -D warnings"
cargo clippy --locked -q -p lichen-home --all-targets --target $HOST --target-dir target/clippy -- -D warnings
cargo clippy --locked -q -p lichen-home -p lichen-home-app --target $TARGET --target-dir target/clippy -- -D warnings

step "app images, checked by lichen-pack"
cargo build --locked -q --release -p lichen-home-app
out=$PWD/target/$TARGET/release
"$SYSROOT_BIN/llvm-objcopy" -O binary "$out/home" "$out/home.bin"
cargo run --locked -q --manifest-path ../sdk/Cargo.toml -p lichen-pack --target $HOST --target-dir ../sdk/target/pack \
  -- "$out/home" "$out/home.bin" -o "$out/home.manifest"

step "licences (MIT or Apache-2.0 only)"
python3 -I ../tools/check_licences.py

printf '\ncoreapps/check.sh: OK\n'
