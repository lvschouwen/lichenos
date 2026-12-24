#!/usr/bin/env bash
# The v3 boot stage gate (#615): fmt, clippy -D warnings, host tests (proptest), the stage build, the trampoline's
# position independence, the real packer's output verified by the core parser, the 24 KB size gate and the licence
# check. v3/check.sh runs it. Never `--workspace` for the target build (boot-core is host code).
#
# The parts that do not need another's result run side by side (#919, ../tools/par.py): `parts` at the bottom lists
# them (label, what it waits for, command) and each command is this script again as `check.sh --step NAME`, so every
# step runs under its own `set -euo pipefail`. Parts that share a `--target-dir` stay in one step (cargo locks a
# target dir); the dirs are the ones that already existed, plus target/hostex for the host examples (verify, layout),
# because target/ is held by the host tests.
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
STAGE_LIMIT=24576 # the ROM reads the stage from flash 0x2000..0x7FFF
step() { printf '\n== %s\n' "$*"; }
export CARGO_TERM_COLOR=never
# BootInfo stage_build: the commit the stage is built from (8 hex digits)
export LICHEN_STAGE_BUILD=${LICHEN_STAGE_BUILD:-$(git rev-parse --short=8 HEAD 2>/dev/null || echo 0)}
SYSROOT_BIN=$(rustc --print sysroot)/lib/rustlib/$HOST/bin
CL=(cargo clippy --locked -q --target-dir target/clippy)
HX=(--target-dir target/hostex)
ELF=target/stage/$TARGET/release/boot-esp32p4
OUT=target/stage/stage.bin
C6ELF=target/c6stage/$TARGET/release/boot-esp32c6
C6OUT=target/c6stage/stage-c6.bin
C6VERBOSE=target/c6stage-verbose/$TARGET/release/boot-esp32c6
# which build hands over the RWDT and which goes to download mode, from the console strings each one keeps
has() { grep -qaF "$2" "$1"; }
# The ratchet (#784): stage-size.txt holds the production packed sizes. A stage may not grow past its baseline; raising
# a baseline is a commit that changes that file, allowed when required functionality needs it within the budgets (owner
# standing approval 2026-12-11), its body recording the bytes and the cause. A smaller stage prints the reminder to lower it.
ratchet() { # ratchet NAME SIZE BASELINE: 1 when SIZE grew, a reminder when it shrank
  if [ "$2" -gt "$3" ]; then
    echo "the $1 stage grew: $2 B against the baseline $3 B in boot/stage-size.txt. Raise it only for required functionality within the budgets, in a commit that records the bytes and the cause (#784)." >&2
    return 1
  fi
  [ "$2" -eq "$3" ] || echo "REMINDER: the $1 stage shrank to $2 B (baseline $3 B): lower $1 in boot/stage-size.txt to $2 (ratchet, #784)"
  return 0
}
# stage-size.txt is exactly one `p4 <digits>` and one `c6 <digits>` line (comments and blanks aside): anything else fails
valid_sizes() { # valid_sizes FILE
  awk '/^[[:space:]]*(#|$)/ {next} $1=="p4" && $2 ~ /^[0-9]+$/ && NF==2 {p++; next} $1=="c6" && $2 ~ /^[0-9]+$/ && NF==2 {c++; next} {bad++}
       END {exit !(p==1 && c==1 && !bad)}' "$1"
}
baseline() { awk -v k="$1" '$1==k {print $2}' stage-size.txt; }

step_fmt() {
  step "rustfmt"
  cargo fmt --all -- --check
}

step_host() {
  step "host tests (boot-core; proptest; the kernel's writer and the c6img format included, #665, #719)"
  cargo test --locked -q -p boot-core --features writer,c6img --target $HOST
}

step_host_verbose() {
  # the diagnostic build's log too (#784): the production tests assert the verbose lines are absent, these that they exist
  step "host tests with the verbose feature (#784)"
  cargo test --locked -q -p boot-core --features writer,c6img,verbose --target $HOST
}

step_clippy() {
  step "clippy -D warnings (boot-core, the P4 stage and the C6 stage, one target dir)"
  "${CL[@]}" -p boot-core --all-targets --target $HOST -- -D warnings
  "${CL[@]}" -p boot-core --features writer --all-targets --target $HOST -- -D warnings
  "${CL[@]}" -p boot-core --features writer,c6img --all-targets --target $HOST -- -D warnings
  "${CL[@]}" -p boot-core --features writer,c6img,verbose --all-targets --target $HOST -- -D warnings
  # the kernel's view of boot-core (layout, bootstate, BootInfo, the writer; no hash crates), today and with the c6img
  # format the C6 restore path will add (#719)
  local f
  for f in writer writer,c6img; do
    "${CL[@]}" -p boot-core --no-default-features --features $f --all-targets --target $HOST -- -D warnings
    cargo build --locked -q -p boot-core --no-default-features --features $f --target $TARGET --target-dir target/clippy
  done
  "${CL[@]}" -p boot-esp32p4 --target $TARGET -- -D warnings
  # every feature of the chip crate, alone and on top of the defaults (review-615b L5)
  "${CL[@]}" -p boot-esp32p4 --no-default-features --target $TARGET -- -D warnings
  for f in handover download-on-fail wdttest dltest trace verbose; do
    "${CL[@]}" -p boot-esp32p4 --no-default-features --features $f --target $TARGET -- -D warnings
    "${CL[@]}" -p boot-esp32p4 --features $f --target $TARGET -- -D warnings
  done
  # the C6 stage's clippy (#735)
  for f in "" "--features dio" "--features verbose"; do
    # shellcheck disable=SC2086 # $f is empty or one flag pair
    "${CL[@]}" -p boot-esp32c6 $f --target $TARGET -- -D warnings
  done
}

step_stage_tree() {
  step "the stage stays flash-read-only: no bootstate writer in its tree (#665)"
  local stage_tree
  stage_tree=$(cargo tree --locked -p boot-esp32p4 -e features)
  grep -q 'feature "loader"' <<<"$stage_tree" || { echo "guard self-test failed: no loader feature in the stage tree" >&2; exit 1; }
  if grep -q 'feature "writer"' <<<"$stage_tree"; then
    echo "the stage's boot-core has the writer feature" >&2; exit 1
  fi
  echo "stage: boot-core without writer"
}

step_stage() {
  step "stage build (esp32p4, release)"
  cargo build --locked -q --release -p boot-esp32p4 --target $TARGET --target-dir target/stage
  ./pack.sh "$ELF" "$OUT"
}

step_low() {
  step "the trampoline's second link address: the build at 0x4FF10000"
  LICHEN_BOOT_BASE=0x4FF10000 cargo build --locked -q --release -p boot-esp32p4 --target $TARGET --target-dir target/variant--low
}

step_variant() { # step_variant FLAG: every bench variant still builds
  step "bench variant $1 builds and packs"
  ./pack.sh "$1" "target/stage/stage$1.bin" >/dev/null
}

step_slice() {
  step "the slice image: the default build (handover, download-on-fail; #681)"
  ./pack.sh --slice target/stage/stage-slice.bin
}

step_tramp() {
  step "the trampoline is position-independent (same bytes at two link addresses)"
  local LOW=target/variant--low/$TARGET/release/boot-esp32p4
  "$SYSROOT_BIN/llvm-objcopy" -O binary --only-section=.tramp "$ELF" target/stage/tramp.bin
  "$SYSROOT_BIN/llvm-objcopy" -O binary --only-section=.tramp "$LOW" target/stage/tramp-low.bin
  [ -s target/stage/tramp.bin ] || { echo "no .tramp section" >&2; exit 1; }
  cmp target/stage/tramp.bin target/stage/tramp-low.bin || { echo "trampoline bytes depend on the link address" >&2; exit 1; }
  echo "trampoline: $(stat -c %s target/stage/tramp.bin) bytes, identical at both link addresses"
}

step_verify_p4() {
  step "the real packer's image passes the core parser"
  cargo run --locked -q -p boot-core --example verify --target $HOST "${HX[@]}" -- "$OUT"
}

step_stage_guards() {
  step "the image header matches the stock bootloader's (DIO, 80 MHz, 16 MB: bytes 2-3 = 02 4f)"
  local HDR b t bad
  HDR=$(od -An -tx1 -j2 -N2 "$OUT" | tr -d ' ')
  [ "$HDR" = 024f ] || { echo "stage header bytes 2-3 are $HDR, want 024f" >&2; exit 1; }
  echo "header bytes 2-3: $HDR"

  step "the release keys (#886): the stage and the slice hold those of release-keys.txt, where the kernel reads them"
  python3 -I ../tools/check_update_images.py --stage "$OUT" target/stage/stage-slice.bin

  step "the slice image: exactly $STAGE_LIMIT B, same header, and what each build keeps"
  [ "$(stat -c %s target/stage/stage-slice.bin)" -eq "$STAGE_LIMIT" ] || { echo "slice image is not $STAGE_LIMIT B" >&2; exit 1; }
  [ "$(od -An -tx1 -j2 -N2 target/stage/stage-slice.bin | tr -d ' ')" = 024f ] || { echo "slice header" >&2; exit 1; }
  for b in "$OUT" target/stage/stage-slice.bin; do
    has "$b" 'kernel RWDT: 10 s' && ! has "$b" 'kernel RWDT: off' ||
      { echo "$b does not hand the kernel the RWDT (#681 default)" >&2; exit 1; }
    has "$b" 'forcing ROM download mode' || { echo "$b has no download-on-fail (#681 default)" >&2; exit 1; }
  done
  has target/stage/stage--no-handover.bin 'kernel RWDT: off' && ! has target/stage/stage--no-handover.bin 'kernel RWDT: 10 s' ||
    { echo "--no-handover still hands over the RWDT" >&2; exit 1; }
  ! has target/stage/stage--park-on-fail.bin 'forcing ROM download mode' || { echo "--park-on-fail still resets to download" >&2; exit 1; }
  echo "default and slice: RWDT handed over, download-on-fail; --no-handover and --park-on-fail drop one each"

  # ---- #784: the P4 stage's size gates, the verbose build's containment and the stage stack bounds ----
  step "#784 P4 stage size: fail above 22528 B (2 KiB free), warn above 21504 B, hard limit $STAGE_LIMIT B"
  local P4_FAIL=22528 P4_WARN=21504 P4SIZE
  P4SIZE=$(stat -c %s "$OUT")
  echo "P4 stage image: $P4SIZE bytes (fail > $P4_FAIL, warn > $P4_WARN, hard $STAGE_LIMIT)"
  [ "$P4SIZE" -le "$P4_FAIL" ] || { echo "the P4 stage is $P4SIZE B, over the $P4_FAIL B acceptance limit (#784)" >&2; exit 1; }
  [ "$P4SIZE" -le "$P4_WARN" ] || echo "WARNING: the P4 stage is $P4SIZE B, over the $P4_WARN B (21 KiB) warning mark (#784)"
  local SZT
  SZT=$(mktemp)
  printf 'p4 1\nc6 2\n' >"$SZT"; valid_sizes "$SZT" || { echo "guard self-test failed: a good stage-size.txt is refused" >&2; exit 1; }
  for bad in 'p4 1\n' 'p4 1\nc6 2\nc6 3\n' 'p4 1\np4 2\nc6 3\n' 'p4 1\nc6 two\n' 'p4 1\nc6 2 3\n' 'p4 1\nc6 2\nx86 1\n' 'p4 1\nc6 -2\n'; do
    printf "$bad" >"$SZT"; ! valid_sizes "$SZT" || { echo "guard self-test failed: stage-size.txt accepts $bad" >&2; exit 1; }
  done
  rm -f "$SZT"
  valid_sizes stage-size.txt || { echo "boot/stage-size.txt must hold exactly one 'p4 <bytes>' and one 'c6 <bytes>' line (#784)" >&2; exit 1; }
  # self-test, both directions: growth fails and names the file, a shrink only reminds, equal is silent and passes
  ! ratchet t 101 100 2>/dev/null || { echo "guard self-test failed: the ratchet passes growth" >&2; exit 1; }
  grep -q 'records the bytes and the cause' <<<"$(ratchet t 101 100 2>&1 || true)" || { echo "guard self-test failed: the growth message" >&2; exit 1; }
  ratchet t 99 100 | grep -q 'lower t in boot/stage-size.txt to 99' || { echo "guard self-test failed: the shrink reminder" >&2; exit 1; }
  [ -z "$(ratchet t 100 100)" ] || { echo "guard self-test failed: an equal size is not silent" >&2; exit 1; }
  local P4_BASE
  P4_BASE=$(baseline p4)
  [ -n "$P4_BASE" ] || { echo "no p4 baseline in boot/stage-size.txt" >&2; exit 1; }
  ratchet p4 "$P4SIZE" "$P4_BASE" || exit 1

  step "#784 the verbose build never becomes the slice image or a release artefact"
  # pack.sh refuses the combination; the slice and the default image carry none of the verbose-only text; the verbose build
  # does (the self-test that proves the grep can see it)
  if ./pack.sh --slice --verbose target/stage/stage-slice-verbose.bin 2>/dev/null; then
    echo "pack.sh --slice --verbose produced an image" >&2; exit 1
  fi
  [ ! -e target/stage/stage-slice-verbose.bin ] || { echo "a verbose slice image exists" >&2; exit 1; }
  local VERBOSE_ONLY=('stack: used ' 'step: layout' 'pmpcfg ' 'wdt before: ' 'table md5 ok' 'LBOOT boot v2')
  for t in "${VERBOSE_ONLY[@]}"; do
    has target/stage/stage--verbose.bin "$t" || { echo "guard self-test failed: the verbose build has no \"$t\"" >&2; exit 1; }
    for b in "$OUT" target/stage/stage-slice.bin; do
      ! has "$b" "$t" || { echo "$b carries the verbose-only text \"$t\" (#784)" >&2; exit 1; }
    done
  done
  echo "the slice and default images carry none of ${#VERBOSE_ONLY[@]} verbose-only strings; the verbose build has them all"

  step "size gate (<= $STAGE_LIMIT bytes, the 0x2000..0x7FFF slot)"
  local SIZE
  SIZE=$(stat -c %s "$OUT")
  echo "stage image: $SIZE bytes (limit $STAGE_LIMIT)"
  [ "$SIZE" -le "$STAGE_LIMIT" ] || { echo "stage image too large" >&2; exit 1; }
  "$SYSROOT_BIN/llvm-size" "$ELF"
}

step_stack() {
  step "#784 stage stack bounds: the strict static gate (stack_check.py), its host tests and its self-tests"
  python3 test_stack_check.py >/dev/null || { echo "stack_check.py host tests failed" >&2; exit 1; }
  # stage_main runs on _stack_top; a trap resets sp to it (boot.S), so each root is bounded on its own and the gate adds
  # trap_entry on top of stage_main anyway (the owner asked for the trap path on top of the deepest point). Interrupts
  # stay off: stack_check.py fails on any write to mstatus/mie except `csrci mstatus` (boot.S's first act), so no
  # interrupt frame ever nests. The P4 stage keeps 4 KiB of its 24 KiB free, the C6 stage 2 KiB of its 8 KiB.
  local P4_STACK=24576 P4_STACK_MARGIN=4096
  local SC=(python3 -I stack_check.py "$SYSROOT_BIN/llvm-objdump")
  local P4_ROM=0x4fc00000-0x4fc20000 # the chip ROM (esp32p4.rom.ld)
  "${SC[@]}" "$ELF" boot-esp32p4/stack-annotations.txt $((P4_STACK - P4_STACK_MARGIN)) $P4_ROM stage_main trap_entry ||
    { echo "the P4 stage's static stack bound leaves under $P4_STACK_MARGIN B of its $P4_STACK B stack, or has an unannotated edge (#784)" >&2; exit 1; }
  # the gate itself: no annotations must fail (the ROM and dyn calls are unlisted), and an impossible limit must fail
  ! "${SC[@]}" "$ELF" /dev/null 4096 $P4_ROM stage_main trap_entry >/dev/null ||
    { echo "guard self-test failed: the stack gate passes without its annotations" >&2; exit 1; }
  ! "${SC[@]}" "$ELF" boot-esp32p4/stack-annotations.txt 64 $P4_ROM stage_main trap_entry >/dev/null ||
    { echo "guard self-test failed: the stack gate passes a 64 B limit" >&2; exit 1; }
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
}

step_c6_build() {
  step "the C6 stage (#735): release build"
  cargo build --locked -q --release -p boot-esp32c6 --target $TARGET --target-dir target/c6stage
}

step_c6_dio() {
  step "the C6 stage (#735): release build with dio"
  cargo build --locked -q --release -p boot-esp32c6 --features dio --target $TARGET --target-dir target/c6stage-dio
}

step_c6_verbose() {
  step "the C6 stage (#784): the diagnostic build (stack high-water report)"
  cargo build --locked -q --release -p boot-esp32c6 --features verbose --target $TARGET --target-dir target/c6stage-verbose
}

step_c6_checks() {
  step "the C6 stage (#735): pack, parse, header, size, and its RAM agrees with boot_core::c6"
  # #784: only the production image goes to the c6img bundle
  has "$C6VERBOSE" 'stack: used ' || { echo "guard self-test failed: the C6 verbose build has no stack report" >&2; exit 1; }
  ! has "$C6ELF" 'stack: used ' || { echo "the C6 production stage carries the verbose stack report (#784)" >&2; exit 1; }
  # pack-c6.sh refuses the verbose stage (no flash or release image of it) unless --bench says load-ram, and still packs production
  ! ./pack-c6.sh "$C6VERBOSE" target/c6stage/stage-c6-verbose.bin 2>/dev/null || { echo "pack-c6.sh packed a verbose C6 stage without --bench" >&2; exit 1; }
  [ ! -e target/c6stage/stage-c6-verbose.bin ] || { echo "a verbose C6 image exists without --bench" >&2; exit 1; }
  ./pack-c6.sh --bench "$C6VERBOSE" target/c6stage/stage-c6-verbose-bench.bin >/dev/null || { echo "pack-c6.sh --bench failed on the verbose stage" >&2; exit 1; }
  ./pack-c6.sh "$C6ELF" "$C6OUT"
  ./pack-c6.sh target/c6stage-dio/$TARGET/release/boot-esp32c6 target/c6stage/stage-c6-dio.bin
  cargo run --locked -q -p boot-core --example verify --target $HOST "${HX[@]}" -- "$C6OUT" c6
  # the stage is not a kernel: the C6 kernel check must refuse it (guards the check itself)
  if cargo run --locked -q -p boot-core --example verify --target $HOST "${HX[@]}" -- "$C6OUT" c6-kernel >/dev/null; then
    echo "guard self-test failed: the C6 stage passes as a kernel" >&2; exit 1
  fi
  local C6HDR C6SIZE
  C6HDR=$(od -An -tx1 -j2 -N2 "$C6OUT" | tr -d ' ')
  [ "$C6HDR" = 0230 ] || { echo "C6 stage header bytes 2-3 are $C6HDR, want 0230 (as the esp_hosted bootloader)" >&2; exit 1; }
  C6SIZE=$(stat -c %s "$C6OUT")
  echo "C6 stage image: $C6SIZE bytes (limit 32768, boot_core::c6::STAGE_SLOT); header bytes 2-3: $C6HDR"
  [ "$C6SIZE" -le 32768 ] || { echo "C6 stage image too large for 0x0..0x8000" >&2; exit 1; }
  # #784: the C6 stage's own budget (measured 15264 B at the time): fail above 24576 B (8 KiB free), warn above 20480 B
  local C6_FAIL=24576 C6_WARN=20480
  [ "$C6SIZE" -le "$C6_FAIL" ] || { echo "the C6 stage is $C6SIZE B, over the $C6_FAIL B acceptance limit (#784)" >&2; exit 1; }
  [ "$C6SIZE" -le "$C6_WARN" ] || echo "WARNING: the C6 stage is $C6SIZE B, over the $C6_WARN B (20 KiB) warning mark (#784)"
  local C6_BASE
  C6_BASE=$(baseline c6)
  [ -n "$C6_BASE" ] || { echo "no c6 baseline in boot/stage-size.txt" >&2; exit 1; }
  ratchet c6 "$C6SIZE" "$C6_BASE" || exit 1
  # and its stack, the same strict gate (2 KiB of its 8 KiB kept free)
  local SC=(python3 -I stack_check.py "$SYSROOT_BIN/llvm-objdump")
  local C6_ROM=0x40000000-0x40050000 # the chip ROM (esp32c6.rom.ld)
  "${SC[@]}" "$C6ELF" boot-esp32c6/stack-annotations.txt $((8192 - 2048)) $C6_ROM stage_main trap_entry ||
    { echo "the C6 stage's static stack bound leaves under 2048 B of its 8192 B stack, or has an unannotated edge (#784)" >&2; exit 1; }
  ! "${SC[@]}" "$C6ELF" /dev/null 6144 $C6_ROM stage_main trap_entry >/dev/null ||
    { echo "guard self-test failed: the C6 stack gate passes without its annotations" >&2; exit 1; }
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
}

step_partition() {
  step "the layout's partition table round-trips through IDF's gen_esp32part.py"
  local GEN=${IDF_PATH:-${BADGE_IDF_PATH:-$HOME/esp/esp-idf-v6.1-head}}/components/partition_table/gen_esp32part.py
  [ -f "$GEN" ] || { echo "gen_esp32part.py not found: set IDF_PATH or BADGE_IDF_PATH" >&2; exit 2; }
  cargo run --locked -q -p boot-core --example layout_table --target $HOST "${HX[@]}" -- target/stage/table.bin
  python3 -I "$GEN" -q target/stage/table.bin target/stage/table.csv
  python3 -I "$GEN" -q --flash-size 16MB target/stage/table.csv target/stage/table-idf.bin
  cmp target/stage/table.bin target/stage/table-idf.bin || { echo "layout table differs from gen_esp32part's" >&2; exit 1; }
  grep -v '^#' target/stage/table.csv
}

step_agree() {
  step "the stage and the kernel agree (one BootInfo definition, load window, staging base)"
  num() { sed -n "s/^$2 = \(0x[0-9A-Fa-f_]*\|[0-9]*\);.*/\1/p" "$1" | head -1; }
  same() {
    [ -n "$1" ] && [ "$1" = "$2" ] || { echo "drift: $3 ($1 vs $2)" >&2; exit 1; }
    echo "$3: $1"
  }
  local K=../kernel/src/bringup.rs MEM=../platform/esp32p4/src/mem.rs HW=boot-esp32p4/src/hw.rs
  # BootInfo, bootstate and the layout have one definition, boot-core, which the kernel depends on without its `loader`
  # feature (the stage's flash reader and SHA-256). The kernel carries sha2 since #782, only through kcore's system image
  # check (default features off). Rules: (a) the stage's tree shows boot-core's loader feature (self-test), (b) the
  # kernel's does not, (c) an allowlist in the kernel's normal tree: the only dependent of `digest` is `sha2` and the only
  # dependent of `sha2` is lichen-kcore (so keccak, hmac, ring or xxhash through digest fail), and no named hash crate
  # appears. Every cargo output is captured first: a cargo error fails the guard instead of passing an `if`.
  grep -q 'boot_core::bootinfo' $K || { echo "drift: the kernel no longer reads BootInfo through boot_core" >&2; exit 1; }
  local KP="--manifest-path ../Cargo.toml"
  local KF="-p lichen-kernel --no-default-features --features esp32p4"
  local ST_F KF_T KT KI_SHA KI_DIG
  # shellcheck disable=SC2086 # $KP and $KF are flag lists
  ST_F=$(cargo tree --locked -p boot-esp32p4 -e features)
  # shellcheck disable=SC2086
  KF_T=$(cargo tree --locked $KP $KF -e features)
  # shellcheck disable=SC2086
  KT=$(cargo tree --locked $KP $KF -e normal)
  # shellcheck disable=SC2086
  KI_SHA=$(cargo tree --locked $KP $KF -e normal -i sha2 --depth 1)
  # shellcheck disable=SC2086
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
  local good_s=$'sha2 v0.11.3\n└── lichen-kcore v0.1.0 (/x)'
  local good_d=$'digest v0.11.3\n└── sha2 v0.11.3'
  # self-tests, both ways
  [ -n "$(loader_rule "$ST_F")" ] || { echo "guard self-test failed: the stage's tree does not show the loader feature" >&2; exit 1; }
  [ -z "$(loader_rule $'lichen-kernel\n└── boot-core feature "writer"')" ] || { echo "guard self-test failed: a clean kernel feature tree is refused" >&2; exit 1; }
  [ -n "$(loader_rule $'lichen-kernel\n├── boot-core feature "loader"')" ] || { echo "guard self-test failed: the loader feature passes" >&2; exit 1; }
  [ -z "$(hash_rule "$KT" "$good_s" "$good_d")" ] || { echo "guard self-test failed: a clean tree is refused" >&2; exit 1; }
  [ -n "$(hash_rule "$KT" "$good_s"$'\n'"└── lichen-kernel v0.1.0" "$good_d")" ] || { echo "guard self-test failed: a second sha2 dependent passes" >&2; exit 1; }
  [ -n "$(hash_rule "$KT" "$good_s" "$good_d"$'\n'"└── sha3 v0.11.0")" ] || { echo "guard self-test failed: a second digest dependent passes" >&2; exit 1; }
  [ -n "$(hash_rule "$KT"$'\n'"├── md-5 v0.11.0" "$good_s" "$good_d")" ] || { echo "guard self-test failed: md-5 passes" >&2; exit 1; }
  [ -n "$(hash_rule "$KT" "sha2 v0.11.3" "$good_d")" ] || { echo "guard self-test failed: no sha2 dependent passes" >&2; exit 1; }
  local found
  found="$(loader_rule "$KF_T")$(hash_rule "$KT" "$KI_SHA" "$KI_DIG")"
  [ -z "$found" ] || { echo "$found" >&2; exit 1; }
  echo "kernel: boot-core without the loader feature"
  local WIN
  WIN=$(sed -n 's/^pub const WINDOW: Range = Range::new(\(0x[0-9A-F_]*\), \(0x[0-9A-F_]*\));/\1 \2/p' $HW)
  same "${WIN% *}" "$(num $MEM 'pub const LOAD_BASE: usize')" "window start = kernel LOAD_BASE"
  same "${WIN#* }" "$(num $MEM 'pub const LOAD_LIMIT: usize')" "window end = kernel LOAD_LIMIT"
  same "$(sed -n 's/^pub const STAGING: Range = Range::new(\(0x[0-9A-F_]*\),.*/\1/p' $HW)" "$(num $MEM 'pub const NOLOAD_BASE: usize')" "staging = kernel NOLOAD_BASE"
}

step_licences() {
  step "licences (MIT, Apache-2.0, Unicode-3.0 or ISC)"
  cargo metadata --locked --format-version 1 | python3 -I ../tools/check_licences.py --stdin
}

# One step, as par.py runs it: `check.sh --step NAME [FLAG]`.
if [ "${1:-}" = --step ]; then
  case ${2:-} in
    fmt|host|host_verbose|clippy|stage_tree|stage|low|slice|tramp|verify_p4|stage_guards|stack|c6_build|c6_dio|c6_verbose|c6_checks|partition|agree|licences)
      "step_$2" ;;
    variant) step_variant "${3:?variant flag}" ;;
    *) echo "check.sh: no step ${2:-}" >&2; exit 2 ;;
  esac
  exit 0
fi

# The parts: label, what it waits for (or -), command. Builds of one target dir are one step; a step that reads another's
# output waits for it (packs and checks after the stage build, the guards after the packs they read, the C6 checks after
# its three builds). The independent guards (fmt, tree, kernel agreement, licences, partition table) wait for nothing.
SELF="$PWD/check.sh"
parts() {
  local v
  p() { printf '%s\t%s\t%q --step %s\n' "$1" "$2" "$SELF" "$3"; }
  p fmt - fmt
  p host - host
  p host-verbose - host_verbose
  p clippy - clippy
  p stage - stage
  p low - low
  for v in --no-handover --park-on-fail --wdttest --dltest --verbose; do
    printf 'variant%s\t-\t%q --step variant %s\n' "$v" "$SELF" "$v"
  done
  p slice - slice
  p c6-build - c6_build
  p c6-dio - c6_dio
  p c6-verbose - c6_verbose
  p tramp stage,low tramp
  p verify-p4 stage verify_p4
  p stage-guards stage,slice,variant--no-handover,variant--park-on-fail,variant--verbose stage_guards
  p stack stage stack
  p c6-checks c6-build,c6-dio,c6-verbose c6_checks
  p stage-tree - stage_tree
  p partition - partition
  p agree - agree
  p licences - licences
}
mkdir -p target/stage target/c6stage # the steps write into them side by side
parts | python3 -I ../tools/par.py

printf '\nboot/check.sh: OK\n'
