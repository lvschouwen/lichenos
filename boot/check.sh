#!/usr/bin/env bash
# The v3 boot stage gate (#615): fmt, clippy -D warnings, host tests (proptest), the stage build, the trampoline's
# position independence, the real packer's output verified by the core parser, the 24 KB size gate and the licence
# check. v3/check.sh runs it. Never `--workspace` for the target build (boot-core is host code).
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
STAGE_LIMIT=24576 # the ROM reads the stage from flash 0x2000..0x7FFF
step() { printf '\n== %s\n' "$*"; }
export CARGO_TERM_COLOR=never
# BootInfo stage_build: the commit the stage is built from (8 hex digits)
export LICHEN_STAGE_BUILD=${LICHEN_STAGE_BUILD:-$(git rev-parse --short=8 HEAD 2>/dev/null || echo 0)}

step "rustfmt"
cargo fmt --all -- --check

step "host tests (boot-core; proptest; the kernel's writer and the c6img format included, #665, #719)"
cargo test --locked -q -p boot-core --features writer,c6img --target $HOST

step "clippy -D warnings"
CL=(cargo clippy --locked -q --target-dir target/clippy)
"${CL[@]}" -p boot-core --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p boot-core --features writer --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p boot-core --features writer,c6img --all-targets --target $HOST -- -D warnings
# the kernel's view of boot-core (layout, bootstate, BootInfo, the writer; no hash crates), today and with the c6img
# format the C6 restore path will add (#719)
for f in writer writer,c6img; do
  "${CL[@]}" -p boot-core --no-default-features --features $f --all-targets --target $HOST -- -D warnings
  cargo build --locked -q -p boot-core --no-default-features --features $f --target $TARGET --target-dir target/clippy
done
"${CL[@]}" -p boot-esp32p4 --target $TARGET -- -D warnings
# every feature of the chip crate, alone and on top of the defaults (review-615b L5)
"${CL[@]}" -p boot-esp32p4 --no-default-features --target $TARGET -- -D warnings
for f in handover download-on-fail wdttest dltest trace; do
  "${CL[@]}" -p boot-esp32p4 --no-default-features --features $f --target $TARGET -- -D warnings
  "${CL[@]}" -p boot-esp32p4 --features $f --target $TARGET -- -D warnings
done

step "the stage stays flash-read-only: no bootstate writer in its tree (#665)"
stage_tree=$(cargo tree --locked -p boot-esp32p4 -e features)
grep -q 'feature "loader"' <<<"$stage_tree" || { echo "guard self-test failed: no loader feature in the stage tree" >&2; exit 1; }
if grep -q 'feature "writer"' <<<"$stage_tree"; then
  echo "the stage's boot-core has the writer feature" >&2; exit 1
fi
echo "stage: boot-core without writer"

step "stage build (esp32p4, release)"
cargo build --locked -q --release -p boot-esp32p4 --target $TARGET --target-dir target/stage
ELF=target/stage/$TARGET/release/boot-esp32p4
OUT=target/stage/stage.bin
./pack.sh "$ELF" "$OUT"

step "the trampoline is position-independent (same bytes at two link addresses)"
LOW=target/variant--low/$TARGET/release/boot-esp32p4
LICHEN_BOOT_BASE=0x4FF10000 cargo build --locked -q --release -p boot-esp32p4 --target $TARGET --target-dir target/variant--low
# every bench variant still builds
for v in --no-handover --park-on-fail --wdttest --dltest; do ./pack.sh $v target/stage/stage$v.bin >/dev/null; done
SYSROOT_BIN=$(rustc --print sysroot)/lib/rustlib/$HOST/bin
"$SYSROOT_BIN/llvm-objcopy" -O binary --only-section=.tramp "$ELF" target/stage/tramp.bin
"$SYSROOT_BIN/llvm-objcopy" -O binary --only-section=.tramp "$LOW" target/stage/tramp-low.bin
[ -s target/stage/tramp.bin ] || { echo "no .tramp section" >&2; exit 1; }
cmp target/stage/tramp.bin target/stage/tramp-low.bin || { echo "trampoline bytes depend on the link address" >&2; exit 1; }
echo "trampoline: $(stat -c %s target/stage/tramp.bin) bytes, identical at both link addresses"

step "the real packer's image passes the core parser"
cargo run --locked -q -p boot-core --example verify --target $HOST -- "$OUT"

step "the image header matches the stock bootloader's (DIO, 80 MHz, 16 MB: bytes 2-3 = 02 4f)"
HDR=$(od -An -tx1 -j2 -N2 "$OUT" | tr -d ' ')
[ "$HDR" = 024f ] || { echo "stage header bytes 2-3 are $HDR, want 024f" >&2; exit 1; }
echo "header bytes 2-3: $HDR"

step "the slice image: the default build (handover, download-on-fail; #681), exactly 24576 B, same header"
./pack.sh --slice target/stage/stage-slice.bin
[ "$(stat -c %s target/stage/stage-slice.bin)" -eq "$STAGE_LIMIT" ] || { echo "slice image is not $STAGE_LIMIT B" >&2; exit 1; }
[ "$(od -An -tx1 -j2 -N2 target/stage/stage-slice.bin | tr -d ' ')" = 024f ] || { echo "slice header" >&2; exit 1; }
# which build hands over the RWDT and which goes to download mode, from the console strings each one keeps
has() { grep -qaF "$2" "$1"; }
for b in "$OUT" target/stage/stage-slice.bin; do
  has "$b" 'RWDT 10 s for the kernel' && ! has "$b" 'RWDT off for the kernel' ||
    { echo "$b does not hand the kernel the RWDT (#681 default)" >&2; exit 1; }
  has "$b" 'forcing ROM download mode' || { echo "$b has no download-on-fail (#681 default)" >&2; exit 1; }
done
has target/stage/stage--no-handover.bin 'RWDT off for the kernel' && ! has target/stage/stage--no-handover.bin 'RWDT 10 s' ||
  { echo "--no-handover still hands over the RWDT" >&2; exit 1; }
! has target/stage/stage--park-on-fail.bin 'forcing ROM download mode' || { echo "--park-on-fail still resets to download" >&2; exit 1; }
echo "default and slice: RWDT handed over, download-on-fail; --no-handover and --park-on-fail drop one each"
# #669: download mode is reached only with the RWDT off (download_reset takes rwdt_off's proof, which only rwdt_off
# makes), and the no-boot path switches it off before either exit
grep -q '^pub fn download_reset(_off: RwdtOff) -> ! {' boot-esp32p4/src/hw.rs || { echo "download_reset lost its RwdtOff proof (#669)" >&2; exit 1; }
grep -q '^pub struct RwdtOff(());' boot-esp32p4/src/hw.rs || { echo "RwdtOff can be made outside hw.rs (#669)" >&2; exit 1; }
grep -q '    let off = hw::rwdt_off();' boot-esp32p4/src/main.rs || { echo "no_boot does not switch the RWDT off first (#669)" >&2; exit 1; }
# #681: the stage reads the kernel's crash record and clears it at a new run
grep -q 'crash: hw::crash_read(),' boot-esp32p4/src/main.rs || { echo "the stage no longer reads the crash record (#681)" >&2; exit 1; }
grep -q 'hw::crash_clear();' boot-esp32p4/src/main.rs || { echo "the stage no longer clears the crash record at a new run (#681)" >&2; exit 1; }
grep -q 'hw::crash_write(w);' boot-esp32p4/src/main.rs || { echo "the stage no longer counts an RWDT reset or clears the crash mark (#696)" >&2; exit 1; }
grep -q 'backstop: hw::backstop_read(),' boot-esp32p4/src/main.rs || { echo "the stage no longer reads the backstop (review-615 H1)" >&2; exit 1; }
grep -q '&mut hw::rwdt_feed)' boot-esp32p4/src/main.rs || { echo "the stage no longer feeds the RWDT while it hashes (review-615 H2)" >&2; exit 1; }
# #695: core 1 held and its boot word cleared before the stage writes its bss (and long before the kernel copy)
# on its stack (la sp first, review-695 L2)
awk '/^ *la sp, _stack_top/&&!s{s=NR} /^ *call stage_core1_hold/{h=NR} /^ *la t0, _sbss/{b=NR}
  END{exit !(s && h && b && s<h && h<b)}' boot-esp32p4/src/boot.S ||
  { echo "the stage no longer holds core 1 on its stack before the bss clear (#695)" >&2; exit 1; }

step "the C6 stage (#735): clippy, build, pack, parse, header, size, and its RAM agrees with boot_core::c6"
for f in "" "--features dio"; do
  # shellcheck disable=SC2086 # $f is empty or one flag pair
  "${CL[@]}" -p boot-esp32c6 $f --target $TARGET -- -D warnings
done
cargo build --locked -q --release -p boot-esp32c6 --target $TARGET --target-dir target/c6stage
cargo build --locked -q --release -p boot-esp32c6 --features dio --target $TARGET --target-dir target/c6stage-dio
C6ELF=target/c6stage/$TARGET/release/boot-esp32c6
C6OUT=target/c6stage/stage-c6.bin
./pack-c6.sh "$C6ELF" "$C6OUT"
./pack-c6.sh target/c6stage-dio/$TARGET/release/boot-esp32c6 target/c6stage/stage-c6-dio.bin
cargo run --locked -q -p boot-core --example verify --target $HOST -- "$C6OUT" c6
# the stage is not a kernel: the C6 kernel check must refuse it (guards the check itself)
if cargo run --locked -q -p boot-core --example verify --target $HOST -- "$C6OUT" c6-kernel >/dev/null; then
  echo "guard self-test failed: the C6 stage passes as a kernel" >&2; exit 1
fi
C6HDR=$(od -An -tx1 -j2 -N2 "$C6OUT" | tr -d ' ')
[ "$C6HDR" = 0230 ] || { echo "C6 stage header bytes 2-3 are $C6HDR, want 0230 (as the esp_hosted bootloader)" >&2; exit 1; }
C6SIZE=$(stat -c %s "$C6OUT")
echo "C6 stage image: $C6SIZE bytes (limit 32768, boot_core::c6::STAGE_SLOT); header bytes 2-3: $C6HDR"
[ "$C6SIZE" -le 32768 ] || { echo "C6 stage image too large for 0x0..0x8000" >&2; exit 1; }
grep -q 'pub const STAGE_SLOT: u32 = 0x8000;' boot-core/src/c6.rs || { echo "drift: STAGE_SLOT is no longer 32 KB" >&2; exit 1; }
grep -q 'STAGE (rwx) : ORIGIN = 0x4086E610, LENGTH = 0xE000' boot-esp32c6/link.ld &&
  grep -q 'pub const STAGE_RAM: Range = Range::new(0x4086_E610, 0x4087_C610);' boot-core/src/c6.rs ||
  { echo "drift: the C6 stage's link region and boot_core::c6::STAGE_RAM differ" >&2; exit 1; }
# rev-735 L5: the stage reads the crash-loop record and parks on a crash loop before it starts the kernel
grep -q 'let (rec, decision) = c6::next_boot(hw::boot_record_read(), rst);' boot-esp32c6/src/main.rs &&
  grep -q 'if decision == c6::BootDecision::CrashLoop {' boot-esp32c6/src/main.rs ||
  { echo "the C6 stage no longer checks the crash-loop record (rev-735 L5)" >&2; exit 1; }
grep -q 'hw::boot_record_clear()' ../c6/kernel/src/main.rs || { echo "the C6 kernel no longer clears the crash-loop count" >&2; exit 1; }
"$SYSROOT_BIN/llvm-size" "$C6ELF"

step "size gate (<= $STAGE_LIMIT bytes, the 0x2000..0x7FFF slot)"
SIZE=$(stat -c %s "$OUT")
echo "stage image: $SIZE bytes (limit $STAGE_LIMIT)"
[ "$SIZE" -le "$STAGE_LIMIT" ] || { echo "stage image too large" >&2; exit 1; }
"$SYSROOT_BIN/llvm-size" "$ELF"

step "the layout's partition table round-trips through IDF's gen_esp32part.py"
GEN=${IDF_PATH:-${BADGE_IDF_PATH:-$HOME/esp/esp-idf-v6.1-head}}/components/partition_table/gen_esp32part.py
[ -f "$GEN" ] || { echo "gen_esp32part.py not found: set IDF_PATH or BADGE_IDF_PATH" >&2; exit 2; }
cargo run --locked -q -p boot-core --example layout_table --target $HOST -- target/stage/table.bin
python3 -I "$GEN" -q target/stage/table.bin target/stage/table.csv
python3 -I "$GEN" -q --flash-size 16MB target/stage/table.csv target/stage/table-idf.bin
cmp target/stage/table.bin target/stage/table-idf.bin || { echo "layout table differs from gen_esp32part's" >&2; exit 1; }
grep -v '^#' target/stage/table.csv

step "the stage and the kernel agree (one BootInfo definition, load window, staging base)"
num() { sed -n "s/^$2 = \(0x[0-9A-Fa-f_]*\|[0-9]*\);.*/\1/p" "$1" | head -1; }
same() {
  [ -n "$1" ] && [ "$1" = "$2" ] || { echo "drift: $3 ($1 vs $2)" >&2; exit 1; }
  echo "$3: $1"
}
K=../kernel/src/bringup.rs MEM=../platform/esp32p4/src/mem.rs HW=boot-esp32p4/src/hw.rs
# BootInfo, bootstate and the layout have one definition, boot-core, which the kernel depends on without its `loader`
# feature (the stage's flash reader and SHA-256). The kernel carries sha2 since #782, only through kcore's system image
# check (default features off). Rules: (a) the stage's tree shows boot-core's loader feature (self-test), (b) the
# kernel's does not, (c) an allowlist in the kernel's normal tree: the only dependent of `digest` is `sha2` and the only
# dependent of `sha2` is lichen-kcore (so keccak, hmac, ring or xxhash through digest fail), and no named hash crate
# appears. Every cargo output is captured first: a cargo error fails the guard instead of passing an `if`.
grep -q 'boot_core::bootinfo' $K || { echo "drift: the kernel no longer reads BootInfo through boot_core" >&2; exit 1; }
KP="--manifest-path ../Cargo.toml"
KF="-p lichen-kernel --no-default-features --features esp32p4"
ST_F=$(cargo tree --locked -p boot-esp32p4 -e features)
KF_T=$(cargo tree --locked $KP $KF -e features)
KT=$(cargo tree --locked $KP $KF -e normal)
KI_SHA=$(cargo tree --locked $KP $KF -e normal -i sha2 --depth 1)
KI_DIG=$(cargo tree --locked $KP $KF -e normal -i digest --depth 1)
loader_rule() { grep -q 'boot-core feature "loader"' <<<"$1" && echo "boot-core's loader feature is enabled"; true; }
dependents() { sed '1d' <<<"$1" | sed 's/^[^a-zA-Z]*//; s/ .*//' | tr '\n' ' '; }
hash_rule() { # tree-text sha2-inverse-text digest-inverse-text: prints a finding, nothing when clean
  if grep -Eiq '(^|[^a-z])(md-?5|sha-?1|sha3|blake[0-9a-z]*|ripemd|whirlpool|streebog|groestl|tiger|shabal|sm3) v[0-9]' <<<"$1"; then
    echo "a named hash crate in the kernel's tree"
  fi
  [ "$(dependents "$2")" = "lichen-kcore " ] || echo "sha2's direct dependents are '$(dependents "$2")', not only lichen-kcore"
  [ "$(dependents "$3")" = "sha2 " ] || echo "digest's direct dependents are '$(dependents "$3")', not only sha2"
}
good_s=$'sha2 v0.11.3\n└── lichen-kcore v0.1.0 (/x)'
good_d=$'digest v0.11.3\n└── sha2 v0.11.3'
# self-tests, both ways
[ -n "$(loader_rule "$ST_F")" ] || { echo "guard self-test failed: the stage's tree does not show the loader feature" >&2; exit 1; }
[ -z "$(loader_rule $'lichen-kernel\n└── boot-core feature "writer"')" ] || { echo "guard self-test failed: a clean kernel feature tree is refused" >&2; exit 1; }
[ -n "$(loader_rule $'lichen-kernel\n├── boot-core feature "loader"')" ] || { echo "guard self-test failed: the loader feature passes" >&2; exit 1; }
[ -z "$(hash_rule "$KT" "$good_s" "$good_d")" ] || { echo "guard self-test failed: a clean tree is refused" >&2; exit 1; }
[ -n "$(hash_rule "$KT" "$good_s"$'\n'"└── lichen-kernel v0.1.0" "$good_d")" ] || { echo "guard self-test failed: a second sha2 dependent passes" >&2; exit 1; }
[ -n "$(hash_rule "$KT" "$good_s" "$good_d"$'\n'"└── sha3 v0.11.0")" ] || { echo "guard self-test failed: a second digest dependent passes" >&2; exit 1; }
[ -n "$(hash_rule "$KT"$'\n'"├── md-5 v0.11.0" "$good_s" "$good_d")" ] || { echo "guard self-test failed: md-5 passes" >&2; exit 1; }
[ -n "$(hash_rule "$KT" "sha2 v0.11.3" "$good_d")" ] || { echo "guard self-test failed: no sha2 dependent passes" >&2; exit 1; }
found="$(loader_rule "$KF_T")$(hash_rule "$KT" "$KI_SHA" "$KI_DIG")"
[ -z "$found" ] || { echo "$found" >&2; exit 1; }
echo "kernel: boot-core without the loader feature"
WIN=$(sed -n 's/^pub const WINDOW: Range = Range::new(\(0x[0-9A-F_]*\), \(0x[0-9A-F_]*\));/\1 \2/p' $HW)
same "${WIN% *}" "$(num $MEM 'pub const LOAD_BASE: usize')" "window start = kernel LOAD_BASE"
same "${WIN#* }" "$(num $MEM 'pub const LOAD_LIMIT: usize')" "window end = kernel LOAD_LIMIT"
same "$(sed -n 's/^pub const STAGING: Range = Range::new(\(0x[0-9A-F_]*\),.*/\1/p' $HW)" "$(num $MEM 'pub const NOLOAD_BASE: usize')" "staging = kernel NOLOAD_BASE"

step "licences (MIT, Apache-2.0, Unicode-3.0 or ISC)"
cargo metadata --locked --format-version 1 | python3 -I ../tools/check_licences.py --stdin

printf '\nboot/check.sh: OK\n'
