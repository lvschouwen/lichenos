#!/usr/bin/env bash
# Rebuild the ELF fixtures of kcore/src/elf/tests.rs: `moves` (#756, `fixture_moves.rs`: linked for place 8 and packed by
# `lichen-pack app`, and the flat image of the same app linked for place 11) and `stack-place8` (#634, #978): `fixture_data.rs` with today's SDK, linked
# for place 8 (the first SD place, procman::SYSTEM_PLACES), stripped of debug info, plus its `objcopy -O binary` image.
# `hello-place8` and `data-place8` stay as they are: made the same way with the SDK from before #978, whose apps keep their
# stack at the top of the data place, they stand for the packages people already have. Every host path is remapped, so the committed bytes name no user, home or worktree (the gate refuses a
# committed binary under v3 that holds "/home/"). Run it after a change to the SDK, its link script or the image header.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
v3=$(cd "$here/../../.." && pwd)
host=x86_64-unknown-linux-gnu
target=riscv32imac-unknown-none-elf
sysroot=$(rustc --print sysroot)
bin=$sysroot/lib/rustlib/$host/bin
work=$v3/target/elf-fixtures # gitignored
mkdir -p "$work/app"
(cd "$v3/sdk/examples" && tar --exclude=target -cf - .) | (cd "$work/app" && tar -xf -)
sed -i "s|path = \"../lichen-sdk\"|path = \"$v3/sdk/lichen-sdk\"|" "$work/app/Cargo.toml"
cp "$here/fixture_data.rs" "$work/app/src/bin/data.rs"
cp "$here/fixture_moves.rs" "$work/app/src/bin/moves.rs"
# RUSTFLAGS replaces the examples' target rustflags, so the link script argument is repeated here.
export RUSTFLAGS="-C link-arg=-Tlichen-app.ld --remap-path-prefix=$v3=v3 --remap-path-prefix=$work=app \
--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo --remap-path-prefix=$sysroot=rust"
(cd "$work/app" && LICHEN_APP_TEXT=0x48400000 LICHEN_APP_DATA=0x48700000 LICHEN_APP_LEN=0x10000 \
  cargo build --offline -q --release --bin data --target-dir "$work/target")
for app in stack; do
  "$bin/llvm-objcopy" --strip-debug --strip-unneeded "$work/target/$target/release/data" "$here/$app-place8.elf"
  "$bin/llvm-objcopy" -O binary "$here/$app-place8.elf" "$here/$app-place8.bin"
  chmod -x "$here/$app-place8.elf" "$here/$app-place8.bin"
  if grep -aq /home/ "$here/$app-place8.elf" "$here/$app-place8.bin"; then
    echo "regen: $app still holds a host path" >&2
    exit 1
  fi
  echo "regen: $app-place8.elf $(stat -c %s "$here/$app-place8.elf") B, .bin $(stat -c %s "$here/$app-place8.bin") B"
done

export RUSTFLAGS="$RUSTFLAGS -C link-arg=--emit-relocs"
moves() { # text data target-dir
  (cd "$work/app" && LICHEN_APP_TEXT=$1 LICHEN_APP_DATA=$2 LICHEN_APP_LEN=0x10000 \
    cargo build --offline -q --release --bin moves --target-dir "$work/$3")
}
moves 0x48400000 0x48700000 moves8
moves 0x48460000 0x48760000 moves11
(cd "$v3/sdk" && env -u RUSTFLAGS cargo run -q -p lichen-pack --target $host --target-dir target/pack -- \
  app "$work/moves8/$target/release/moves" --elf "$here/moves-place8.elf")
"$bin/llvm-objcopy" -O binary "$work/moves11/$target/release/moves" "$here/moves-place11.bin"
chmod -x "$here/moves-place11.bin"
if grep -aq /home/ "$here/moves-place8.elf" "$here/moves-place11.bin"; then
  echo "regen: moves still holds a host path" >&2
  exit 1
fi
