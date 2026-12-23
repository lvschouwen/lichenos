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
cargo test --locked -q -p lichen-home -p lichen-status -p lichen-settings -p lichen-updater -p lichen-appmgr -p lichen-files -p lichen-logs -p lichen-notices --target $HOST

step "clippy -D warnings"
cargo clippy --locked -q -p lichen-home -p lichen-status -p lichen-settings -p lichen-updater -p lichen-appmgr -p lichen-notices --all-targets --target $HOST --target-dir target/clippy -- -D warnings
cargo clippy --locked -q -p lichen-home -p lichen-home-app -p lichen-status -p lichen-status-app -p lichen-settings -p lichen-settings-app -p lichen-updater -p lichen-updater-app -p lichen-appmgr -p lichen-apps-app -p lichen-wifi-app -p lichen-files -p lichen-files-app -p lichen-logs -p lichen-logs-app -p lichen-notices -p lichen-notices-app --target $TARGET --target-dir target/clippy -- -D warnings
# #863: the bench's redraw log is off by default, so no other build compiles it
cargo clippy --locked -q -p lichen-home-app --features redraw-log --target $TARGET --target-dir target/clippy -- -D warnings

step "app images, checked by lichen-pack"
cargo build --locked -q --release -p lichen-status-app -p lichen-updater-app -p lichen-wifi-app -p lichen-logs-app -p lichen-notices-app
# Home (#948), Files (#960), Settings (#836) and Apps (#968) as ../build.sh ships them: ui and gfx built for size, or
# they do not fit their 64 KiB
cargo build --locked -q --release -p lichen-home-app -p lichen-files-app -p lichen-settings-app -p lichen-apps-app \
  --config 'profile.release.package.lichen-ui.opt-level="z"' --config 'profile.release.package.lichen-gfx.opt-level="z"'
out=$PWD/target/$TARGET/release
for app in home status settings updater apps wifi files logs notices; do
  "$SYSROOT_BIN/llvm-objcopy" -O binary "$out/$app" "$out/$app.bin"
  cargo run --locked -q --manifest-path ../sdk/Cargo.toml -p lichen-pack --target $HOST --target-dir ../sdk/target/pack \
    -- "$out/$app" "$out/$app.bin" -o "$out/$app.manifest"
done

step "licences (MIT or Apache-2.0 only)"
python3 -I ../tools/check_licences.py

printf '\ncoreapps/check.sh: OK\n'
