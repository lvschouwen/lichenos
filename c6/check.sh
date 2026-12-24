#!/usr/bin/env bash
# The v3 ESP32-C6 firmware gate (#735): fmt, the scheduler's host tests, clippy -D warnings, the kernel's release
# builds for riscv32imac (and the `starve` bench build), the packed image parsed by boot-core and checked loadable by
# the C6 stage, the trap vector table, the stack-guard fast path, its RAM window against boot_core::c6, a size line and the licence check. v3/check.sh runs it. The pure contract (BootInfo, the ID line, the QE allowlist, the clock
# maths) is host-tested in v3/boot (boot-core), which boot/check.sh runs.
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
SYSROOT_BIN=$(rustc --print sysroot)/lib/rustlib/$HOST/bin
step() { printf '\n== %s\n' "$*"; }
export CARGO_TERM_COLOR=never
# The C6 fw_id (link build_id, the ID line's fw=): the commit the kernel is built from (8 hex digits)
export LICHEN_C6_BUILD=${LICHEN_C6_BUILD:-$(git rev-parse --short=8 HEAD 2>/dev/null || echo 0)}

step "rustfmt"
cargo fmt --all -- --check

step "host tests (lichen-c6-sched: priorities, round robin, preemption, sleep, wait queues, the MWDT0 feed policy; lichen-c6-diag: the diag line; lichen-c6-sdio: the SDIO slave's pools, queues and link device end)"
cargo test --locked -q -p lichen-c6-sched -p lichen-c6-diag -p lichen-c6-sdio --target $HOST

# the `sweep-trace` bench build (#954): only its own tests, the sweep tests expect the shipped sweep
cargo test --locked -q -p lichen-c6-sdio --features sweep-trace --target $HOST sweep_trace

# the `ble` test build (#873): all of them again, with a hostile host that also plays Bluetooth
cargo test --locked -q -p lichen-c6-sdio --features ble --target $HOST

step "clippy -D warnings (kernel and sched for riscv32imac, sched on the host)"
CL=(cargo clippy --locked -q --target-dir target/clippy)
"${CL[@]}" -p lichen-c6-sched --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-c6-sched --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-diag --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-c6-diag --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-sdio --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-c6-sdio --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --features starve --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-sdio --features sweep-trace --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --features sweep-trace --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-sdio --features ble --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --features ble --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --features overflow --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --features spi1 --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --features radio-scan --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-c6-kernel --no-default-features --target $TARGET -- -D warnings

step "kernel build (release) and image"
# with a link map: the licence step checks which binary libraries the link took (#735, the radio libraries' exception)
MAP=$PWD/target/kernel-c6.map
cargo rustc --locked -q --release -p lichen-c6-kernel --bin lichen-c6-kernel --target $TARGET -- -C link-arg=-Map="$MAP"
ELF=target/$TARGET/release/lichen-c6-kernel
OUT=target/kernel-c6.bin
../boot/pack-c6.sh "$ELF" "$OUT"
# Every variant below builds in this one directory, so their dependencies exist once and not once per variant (670 MB each).
# Each build replaces the ELF of the one before: pack it to its own target/kernel-c6-<name>.bin before the next build.
VARIANTS=target/variants
# the MWDT0 bench build (#735: the idle thread starves, MWDT0 must reset the chip)
cargo build --locked -q --release -p lichen-c6-kernel --features starve --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-starve.bin
# the stack-guard bench build (#754: a thread recurses into its guard, the PMP must fault and name it)
cargo build --locked -q --release -p lichen-c6-kernel --features overflow --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-overflow.bin
# the SPI1-lock bench build (rev-735x M1: a thread reads an SPI1 register, the locked PMP entry must fault it)
cargo build --locked -q --release -p lichen-c6-kernel --features spi1 --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-spi1.bin
# the radio-scan bench build (#735: Wi-Fi up and a passive scan every 30 s; off in the production image)
cargo build --locked -q --release -p lichen-c6-kernel --features radio-scan --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-radio-scan.bin
# review-735 M1: the scan's start is a run-time decision (black_box), so only this marker tells the images apart: the
# production image must never be the bench build
grep -aq 'LICHEN-C6-RADIO-SCAN-BUILD' target/kernel-c6-radio-scan.bin ||
  { echo "the radio-scan bench image lacks its marker" >&2; exit 1; }
! grep -aq 'LICHEN-C6-RADIO-SCAN-BUILD' "$OUT" || { echo "the production C6 image is a radio-scan build" >&2; exit 1; }
# the lora-dry bench build (#637: the radio is Ready with no driver and reports frames sent without transmitting)
cargo build --locked -q --release -p lichen-c6-kernel --features lora-dry --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-lora-dry.bin
grep -aq 'LICHEN-C6-LORA-DRY-BUILD' target/kernel-c6-lora-dry.bin || { echo "the lora-dry bench image lacks its marker" >&2; exit 1; }
! grep -aq 'LICHEN-C6-LORA-DRY-BUILD' "$OUT" || { echo "the production C6 image is a lora-dry build" >&2; exit 1; }
# the fixed-20 dBm bench build (#770: the TX power never changes; the first join row)
cargo build --locked -q --release -p lichen-c6-kernel --features tx-fixed-20 --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-tx-fixed-20.bin
grep -aq 'LICHEN-C6-TX-FIXED-20-BUILD' target/kernel-c6-tx-fixed-20.bin || { echo "the tx-fixed-20 bench image lacks its marker" >&2; exit 1; }
! grep -aq 'LICHEN-C6-TX-FIXED-20-BUILD' "$OUT" || { echo "the production C6 image is a tx-fixed-20 build" >&2; exit 1; }
# the sweep-trace bench build (#954: a sweep traces the LoRa level over time, receive only)
cargo build --locked -q --release -p lichen-c6-kernel --features sweep-trace --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-sweep-trace.bin
grep -aq 'LICHEN-C6-SWEEP-TRACE-BUILD' target/kernel-c6-sweep-trace.bin || { echo "the sweep-trace bench image lacks its marker" >&2; exit 1; }
! grep -aq 'LICHEN-C6-SWEEP-TRACE-BUILD' "$OUT" || { echo "the production C6 image is a sweep-trace build" >&2; exit 1; }
# the ble test build (#873: the Bluetooth controller, off until the P4 asks; nothing advertises or scans)
MAP_BLE=$PWD/target/kernel-c6-ble.map
cargo rustc --locked -q --release -p lichen-c6-kernel --bin lichen-c6-kernel --features ble --target $TARGET --target-dir "$VARIANTS" -- -C link-arg=-Map="$MAP_BLE"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-ble.bin
grep -aq 'LICHEN-C6-BLE-BUILD' target/kernel-c6-ble.bin || { echo "the ble test image lacks its marker" >&2; exit 1; }
! grep -aq 'LICHEN-C6-BLE-BUILD' "$OUT" || { echo "the production C6 image is a ble build" >&2; exit 1; }
# neither the controller nor the interrupt entry that raises the threshold for it (a longer way to the Wi-Fi handler) is in the
# production image; both names must exist in the test build, or this looks for nothing
ble_nm=$("$SYSROOT_BIN/llvm-nm" "$VARIANTS/$TARGET/release/lichen-c6-kernel")
prod_nm=$("$SYSROOT_BIN/llvm-nm" "$ELF")
for sym in lichen_ble_isr r_ble_controller_enable; do
  grep -q " $sym\$" <<<"$ble_nm" || { echo "the ble test image has no $sym: this check is blind" >&2; exit 1; }
  ! grep -q " $sym\$" <<<"$prod_nm" || { echo "the production C6 image has $sym" >&2; exit 1; }
done
# #770: esp-radio's callback for sent frames goes through the one that counts the frames that nobody acknowledged (acks.rs). Should
# esp-radio no longer set one, the linker drops the wrapper, and the transmit power would never hear of those frames
grep -q ' T __wrap_esp_wifi_set_tx_done_cb$' <<<"$prod_nm" ||
  { echo "nothing in the production C6 image sets the callback for sent frames: the unacknowledged ones are not counted (#770)" >&2; exit 1; }
"$SYSROOT_BIN/llvm-size" "$VARIANTS/$TARGET/release/lichen-c6-kernel"
# the radio-less recovery kernel (#734: `c6rec`, the P4 keeps stage + this kernel for recovery without SD, 512 KiB)
cargo build --locked -q --release -p lichen-c6-kernel --no-default-features --target $TARGET --target-dir "$VARIANTS"
../boot/pack-c6.sh "$VARIANTS/$TARGET/release/lichen-c6-kernel" target/kernel-c6-rec.bin
REC=$(stat -c %s target/kernel-c6-rec.bin)
echo "C6 recovery kernel (no radio): $REC bytes; fw_id $(printf %08x $((~0x$LICHEN_C6_BUILD & 0xFFFFFFFF))) (the build's complement: the c6rec bundle's --label)"
[ "$REC" -le $((512 * 1024 - 64 * 1024)) ] || { echo "the recovery kernel no longer leaves the c6rec bundle room for the stage" >&2; exit 1; }
# #754: access faults never push a frame (the faulting sp may sit in a guard): trap_common's first instructions
# test mcause for 5 and 7 and branch to access_fault before the frame push
grep -q '    beqz t0, access_fault' kernel/src/start.S && grep -q 'call k_access_fault' kernel/src/start.S ||
  { echo "trap_common lost its access-fault fast path (#754)" >&2; exit 1; }
# mtvec is vectored: CPU interrupt n enters at trap_vectors + 4n, so the table is 32 four-byte jumps (norvc)
dis=$("$SYSROOT_BIN/llvm-objdump" -d "$ELF") # whole, in a variable: an early-exiting reader would SIGPIPE it (pipefail)
nm=$("$SYSROOT_BIN/llvm-nm" "$ELF") # the same for the symbol table (with the radio it outgrows the pipe buffer)
vec=$(awk '/<trap_vectors>:/{on=1;next} on&&/^$/{exit} on' <<<"$dis")
[ "$(grep -c 'j[[:space:]].*<trap_common>' <<<"$vec")" -eq 32 ] && [ "$(awk '{print $2}' <<<"$vec" | awk 'length($0)!=8' | wc -l)" -eq 0 ] ||
  { echo "trap_vectors is not 32 four-byte jumps to trap_common" >&2; exit 1; }
grep -q ' T trap_vectors$' <<<"$nm" || { echo "no trap_vectors" >&2; exit 1; }
[ $((0x$(awk '$3=="trap_vectors"{print $1}' <<<"$nm") % 256)) -eq 0 ] || { echo "trap_vectors is not 256-aligned" >&2; exit 1; }
echo "trap vectors: 32 x 4 B, 256-aligned"
# k_trap returns into k_resume by falling through: the instruction after `call k_trap` must be k_resume's first
# (bench 2026-12-08: a block placed between them turned every trap's return into a fault report)
# the call is `call` (auipc+jalr) or, relaxed by the linker, a 2- or 4-byte `jal`: take the address of the next line (a label or an instruction)
kt_next=$(awk '/<trap_common>:/{on=1} on&&/(jalr|jal).*<k_trap>/{f=1; next} f&&NF{sub(":", "", $1); print $1; exit}' <<<"$dis")
kr=$(awk '$3=="k_resume"{print $1}' <<<"$nm")
kt_next=$(printf '%08x' $((0x${kt_next:-0})))
[ "$kt_next" != 00000000 ] && [ -n "$kr" ] && [ "$kt_next" = "$kr" ] ||
  { echo "the instruction after call k_trap ($kt_next) is not k_resume ($kr)" >&2; exit 1; }
echo "trap return: call k_trap falls through into k_resume at 0x$kr"
# every packed kernel judged as the stage judges it (boot_core::c6xip::check_kernel): RAM, XIP on its page offsets,
# elf2image's padding; the bench bundles carry the overflow, starve and spi1 builds too
for img in "$OUT" target/kernel-c6-starve.bin target/kernel-c6-overflow.bin target/kernel-c6-spi1.bin target/kernel-c6-radio-scan.bin target/kernel-c6-sweep-trace.bin target/kernel-c6-ble.bin target/kernel-c6-rec.bin; do
  v=$(cd ../boot && cargo run --locked -q -p boot-core --example verify --target $HOST -- "../c6/$img" c6-kernel)
  echo "$v"
  grep -q '^OK ' <<<"$v" || { echo "$img: the stage would refuse it" >&2; exit 1; }
  # XIP (#735, owner 2A): code and rodata run from the flash window, so at least one IROM and one DROM page
  grep -q '^xip pages .* slot a$' <<<"$v" && grep -q '^xip pages .* slot b$' <<<"$v" ||
    { echo "$img: not judged loadable from both slots (#734)" >&2; exit 1; }
  grep -q '^xip 0x420' <<<"$v" && grep -q '^xip 0x428' <<<"$v" ||
    { echo "$img: no IROM or no DROM segment in the flash window (XIP)" >&2; exit 1; }
done
# what must run before the cache is mapped or on every trap stays in SRAM: the entry, the vectors and the trap path
# (a latency choice for k_trap and k_access_fault, see link.ld; their non-inlined callees are in flash)
for sym in lichen_start trap_vectors trap_common k_resume k_trap k_access_fault; do
  a=$(awk -v s="$sym" '$3==s{print $1}' <<<"$nm")
  [ -n "$a" ] && [ $((0x$a)) -ge $((0x40800000)) ] && [ $((0x$a)) -lt $((0x4086E610)) ] ||
    { echo "$sym is not in the SRAM window (0x${a:-none})" >&2; exit 1; }
done
echo "sram: lichen_start, trap_vectors, trap_common, k_resume, k_trap, k_access_fault"
HDR=$(od -An -tx1 -j2 -N2 "$OUT" | tr -d ' ')
[ "$HDR" = 0230 ] || { echo "C6 kernel header bytes 2-3 are $HDR, want 0230" >&2; exit 1; }
grep -q 'RAM (rwx) : ORIGIN = 0x40800000, LENGTH = 0x6E610' kernel/link.ld &&
  grep -q 'pub const KERNEL_WINDOW: Range = Range::new(0x4080_0000, 0x4086_E610);' ../boot/boot-core/src/c6.rs ||
  { echo "drift: the kernel's link region and boot_core::c6::KERNEL_WINDOW differ" >&2; exit 1; }
# the ID line is the kernel's (the P4's boot check matches its prefix)
grep -aq 'lichen-c6 ' "$OUT" || { echo "the kernel image has no ID line prefix" >&2; exit 1; }
SIZE=$(stat -c %s "$OUT")
echo "C6 kernel image: $SIZE bytes (each slot 0x3F0000 = 4128768, boot_core::c6sel::SLOT_LEN); fw_id $LICHEN_C6_BUILD"
[ "$SIZE" -le 4128768 ] || { echo "C6 kernel image larger than its slot" >&2; exit 1; }
grep -q 'pub const SLOT_LEN: u32 = 0x3F_0000;' ../boot/boot-core/src/c6sel.rs || { echo "drift: SLOT_LEN and this check differ" >&2; exit 1; }
"$SYSROOT_BIN/llvm-size" "$ELF"

step "licences (MIT, Apache-2.0, Unicode-3.0, ISC or 0BSD) and the recorded radio libraries (radio-blobs.toml)"
cargo metadata --locked --format-version 1 | python3 -I ../tools/check_licences.py --stdin --blobs radio-blobs.toml --map "$MAP"
cargo metadata --locked --format-version 1 | python3 -I ../tools/check_licences.py --stdin --blobs radio-blobs.toml --map "$MAP_BLE" --build ble

printf '\nc6/check.sh: OK\n'
