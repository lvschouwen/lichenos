#!/usr/bin/env bash
# The app SDK gate (#627): fmt, host tests (mock kernel), clippy -D warnings on both targets, the example apps built
# in tree and again from a temp directory outside the repo (the out-of-tree proof), each image checked by lichen-pack,
# and the licence check. v3/check.sh runs it. Never `--workspace` for the target build.
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
SYSROOT_BIN=$(rustc --print sysroot)/lib/rustlib/$HOST/bin
step() { printf '\n== sdk: %s\n' "$*"; }
export CARGO_TERM_COLOR=never

step "the template's toolchain pin is the repo's"
cmp examples/rust-toolchain.toml ../rust-toolchain.toml

step "rustfmt"
cargo fmt --all -- --check
(cd examples && cargo fmt -- --check)

step "host tests (mock kernel; linker script drift; packer)"
cargo test --locked -q --target $HOST

step "clippy -D warnings"
CL=(cargo clippy --locked -q --target-dir target/clippy)
"${CL[@]}" --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-sdk --all-targets --features mock --target $HOST -- -D warnings
"${CL[@]}" -p lichen-sdk --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-sdk --no-default-features --target $TARGET -- -D warnings # an app that never allocates
(cd examples && cargo clippy --locked -q --target-dir target/clippy -- -D warnings)

# lichen-pack on a built app: the manifest decodes, names the ABI of the image header, and the header's image end is
# the text start plus the file length (the check build.sh makes for the kernel's apps).
# Every example (#978): this is where a heap that the data place cannot give is refused.
pack() { # target-dir
  local out=$1/$TARGET/release app
  for app in examples/src/bin/*.rs; do
    app=$(basename "$app" .rs)
    "$SYSROOT_BIN/llvm-objcopy" -O binary "$out/$app" "$out/$app.bin"
    cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- "$out/$app" "$out/$app.bin" -o "$out/$app.manifest"
  done
}

step "example apps, in tree"
(cd examples && cargo build --locked -q --release)
pack "$PWD/examples/target"

step "every example becomes an app that moves, from the build alone (#756)"
mkdir -p target/move
for app in examples/src/bin/*.rs; do
  app=$(basename "$app" .rs)
  # kept whole: a refusal says why on stderr, and an app without a table must not pass
  said=$(cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- \
    app "examples/target/$TARGET/release/$app" --elf "target/move/$app.elf")
  grep -q 'runs at any free place' <<<"$said" || { echo "$app: no table of words that move" >&2; exit 1; }
done

step "the default link place is an SD place the kernel's ELF loader takes (#634): place 8, flat image = objcopy's"
(cd .. && cargo run --locked -q -p lichen-kcore --example elfcheck --target $HOST --target-dir target/elfcheck -- \
  "sdk/examples/target/$TARGET/release/hello" "sdk/examples/target/$TARGET/release/hello.bin")

step "example apps at another load address (P4 PSRAM place 9, via the environment)"
(cd examples && LICHEN_APP_TEXT=0x48420000 LICHEN_APP_DATA=0x48720000 LICHEN_APP_LEN=0x10000 \
  cargo build --locked -q --release --target-dir "$PWD/../target/slot")
"$SYSROOT_BIN/llvm-objcopy" -O binary "target/slot/$TARGET/release/hello" target/slot/hello.bin
slot=$(cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- target/slot/$TARGET/release/hello target/slot/hello.bin)
echo "$slot"
grep -q 'at 0x48420000' <<<"$slot" || { echo "the app was not linked at LICHEN_APP_TEXT" >&2; exit 1; }

step "the second link (#756): each example moved from place 8 to 9 is, byte for byte, the example linked for 9"
for app in target/move/*.elf; do
  app=$(basename "$app" .elf)
  "$SYSROOT_BIN/llvm-objcopy" -O binary "target/slot/$TARGET/release/$app" "target/slot/$app.bin"
  (cd .. && cargo run --locked -q -p lichen-kcore --example elfcheck --target $HOST --target-dir target/elfcheck -- \
    "sdk/target/move/$app.elf" "sdk/target/slot/$app.bin" 9)
done

step "the kernel's ELF loader takes that app at place 9 too (#634)"
(cd .. && cargo run --locked -q -p lichen-kcore --example elfcheck --target $HOST --target-dir target/elfcheck -- \
  "sdk/target/slot/$TARGET/release/hello" sdk/target/slot/hello.bin)

step "example apps, out of tree (a copy in a temp directory, the SDK by absolute path, offline)"
tmp=$(mktemp -d)
mkdir -p "$tmp/app"
(cd examples && tar --exclude=target -cf - .) | (cd "$tmp/app" && tar -xf -)
sed -i "s|path = \"../lichen-sdk\"|path = \"$PWD/lichen-sdk\"|" "$tmp/app/Cargo.toml"
# the sources are outside the repo; the build output goes to sdk/target (gitignored), not into /tmp
(cd "$tmp/app" && CARGO_TARGET_DIR="$OLDPWD/target/oot" cargo build --locked --offline -q --release)
trap 'rm -rf -- "$tmp"' EXIT # the sources were only a build input (#820)
pack "$PWD/target/oot"

step "a fresh app from new-app.sh, in a temp directory outside the repo (the documented path, #627)"
fresh=$(mktemp -d)
trap 'rm -rf -- "$tmp" "$fresh"' EXIT
./new-app.sh "$fresh/extapp" extapp > /dev/null
(cd "$fresh/extapp" && CARGO_TARGET_DIR="$OLDPWD/target/fresh" cargo build --offline -q --release)
fout=$PWD/target/fresh/$TARGET/release
"$SYSROOT_BIN/llvm-objcopy" -O binary "$fout/extapp" "$fout/extapp.bin"
cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- "$fout/extapp" "$fout/extapp.bin" -o "$fout/extapp.manifest"
(cd .. && cargo run --locked -q -p lichen-kcore --example elfcheck --target $HOST --target-dir target/elfcheck -- \
  "sdk/target/fresh/$TARGET/release/extapp" "sdk/target/fresh/$TARGET/release/extapp.bin")
# the signed package an app is installed from (#875), with a throwaway publisher seed: the packer checks what it wrote
# with the kernel's own signature check, so these instructions (docs/sdk.md) cannot rot
od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > "$fresh/publisher.seed"
cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- package "$fout/extapp" "$fout/extapp.bin" \
  --seed-file "$fresh/publisher.seed" --title "External app" -o "$fout/extapp.pkg"
cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- publisher-id --seed-file "$fresh/publisher.seed"
# and in one step from the build (#756)
cargo run --locked -q -p lichen-pack --target $HOST --target-dir target/pack -- app "$fout/extapp" \
  --seed-file "$fresh/publisher.seed" --title "External app" -o "$fout/extapp.pkg" > "$fresh/said"
grep -q 'runs at any free place' "$fresh/said" || { echo "the fresh app cannot move" >&2; exit 1; }
bash -n new-app.sh

step "licences (MIT, Apache-2.0, Unicode-3.0 or ISC)"
python3 -I ../tools/check_licences.py
(cd examples && python3 -I ../../tools/check_licences.py)

printf '\nsdk/check.sh: OK\n'
