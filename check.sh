#!/usr/bin/env bash
# The rust gate (#611, lifted to the repository root by #776): fmt, clippy -D warnings, host tests (proptest), release builds for qemu-virt and esp32p4, the
# image check, the QEMU harness, a size report and the licence check. Run by `agent-check` (CHECK=./check.sh).
# Never `--workspace`: feature unification would switch on lichen-abi/rt for the kernel (see build.sh).
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH # a hook exports these and the gate tests below run git in temp repos (#671)
cd "$(dirname "$0")"
# #770: the gate builds kernel-wifi-bench from its own dummy file; a bench network's credentials must never reach a gate image
[ -z "${LICHEN_WIFI_FILE:-}" ] || { echo "check.sh: unset LICHEN_WIFI_FILE (the gate uses tools/tests/wifi-gate-dummy)" >&2; exit 1; }
WIFI_DUMMY=$PWD/tools/tests/wifi-gate-dummy
# #887: one heavy build at a time on the host, after a disk and memory preflight; --dry-run only prints a plan
. tools/heavy-lock.sh
# #887: the same clean tree is never gated twice; a stamped tree (this script, agent-check) ends the run before and after the lock wait
. tools/gate-stamp.sh
full_run=1; case " $* " in *" --affected "*|*" --dry-run "*) full_run=0 ;; esac
if [ "$full_run" = 1 ] && gs_valid; then echo "check.sh: OK (green stamp for tree $(gs_tree | cut -c1-12); LICHEN_CHECK_FORCE=1 reruns)"; exit 0; fi
case " $* " in *" --dry-run "*) ;; *) heavy_guard "check.sh $*" ;; esac
if [ "$full_run" = 1 ] && gs_valid; then echo "check.sh: OK (stamped while this run waited for the lock)"; exit 0; fi
tree_start=$(gs_tree); clean_start=0; gs_clean && clean_start=1
# #853, #887: target dirs are on disk; a RAM link (opt-in, LICHEN_RAM_TARGET=1) is repaired once per outermost run
if [ -z "${LICHEN_RAM_GUARDED:-}" ]; then tools/ram-target.sh --guard .; export LICHEN_RAM_GUARDED=1; fi
# Every test's temp files land in one private dir that goes on exit (#819): several suites leave theirs behind and /tmp
# is a RAM tmpfs. A nested check.sh reuses the outer dir.
if [ -z "${LICHEN_CHECK_TMP:-}" ]; then
  # The one shared sccache server (#808) keeps the TMPDIR of whoever starts it: started under the private dir below, it
  # outlives that dir and every later build in every slot fails "Failed to create temp dir" (#839). Start it first, on a
  # stable dir; when it is already running this does nothing.
  if command -v sccache >/dev/null 2>&1; then
    sccache_tmp=${XDG_CACHE_HOME:-$HOME/.cache}/sccache-tmp
    mkdir -p "$sccache_tmp" && TMPDIR=$sccache_tmp heavy_fd sccache --start-server >/dev/null 2>&1 || true
  fi
  LICHEN_CHECK_TMP=$(mktemp -d "${TMPDIR:-/tmp}/lichen-check.XXXXXX")
  export LICHEN_CHECK_TMP TMPDIR=$LICHEN_CHECK_TMP
  trap 'chmod -R u+rwx -- "$LICHEN_CHECK_TMP" 2>/dev/null; rm -rf -- "$LICHEN_CHECK_TMP"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM HUP
fi
# Development speed-up (#808): `./check.sh --affected [--base REF] [--dry-run]` runs only what the changed packages need
# (tools/check_affected.py) and never stamps; `./check.sh` or `--full` is the gate, the one that runs at integration and push.
case "${1:-}" in
  --affected) shift; python3 -I tools/check_affected.py "$@"; exit ;; # no exec: the temp-dir trap must run
  --full) shift ;;
esac
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
SYSROOT_BIN=$(rustc --print sysroot)/lib/rustlib/$HOST/bin
# Every suite cleans up after itself (#820): the private TMPDIR (#819) must be empty after the tests ran, so a leaking
# test fails here instead of filling a developer's /tmp when run directly.
no_tmp_leaks() {
  local left
  left=$(ls -A -- "$LICHEN_CHECK_TMP" || true)
  if [ -n "$left" ]; then
    printf 'test temp files leaked into the private TMPDIR (#820):\n%s\n' "$left" >&2
    exit 1
  fi
}

step() { printf '\n== %s\n' "$*"; }
export CARGO_TERM_COLOR=never

# --all covers every workspace member; boot/ is its own workspace and runs fmt in boot/check.sh.
step "rustfmt"
cargo fmt --all -- --check

step "host tests (kcore, abi, link; proptest; platform register maths)"
cargo test --locked -q -p lichen-kcore -p lichen-abi -p lichen-gfx -p lichen-ui -p lichen-link -p lichen-fs -p lichen-rng -p meshcore-proto -p lichen-platform-esp32p4 --target $HOST
# The probe-only platform code (psram::dma, the #622 probe clocks) has host tests too.
cargo test --locked -q -p lichen-platform-esp32p4 --features bench-experiments,probe-622 --target $HOST

# Optional (#619, review L-f): the SPSC mailbox under miri's data race detector and weak-memory emulation. Needs the
# nightly toolchain with the miri component; without it the step is skipped with a note, never a failure.
step "miri: kcore mailbox (optional)"
if cargo +nightly miri --version >/dev/null 2>&1; then
  cargo +nightly miri test --locked -q -p lichen-kcore --target $HOST --target-dir target/miri mailbox
else
  echo "skipped: no nightly miri (rustup component add --toolchain nightly miri rust-src)"
fi

# rev-634 M1: a committed binary (an ELF fixture, an image) must not carry a host path: this repository is public, and
# a build path names the user and the machine's layout. kcore/src/elf/regen.sh remaps them.
step "no host path in a committed binary (whole repository since #776)"
bad=$(git ls-files -z -- . | xargs -0 grep -IL -e '' -- | while IFS= read -r f; do
  grep -qa -e /home/ -e /Users/ "$f" && echo "$f"; done || true)
[ -z "$bad" ] || { printf 'a committed binary holds a host path:\n%s\n' "$bad" >&2; exit 1; }

step "python tests (bench report, image check, licence check, notices)"
python3 -I -m unittest discover -s tools -p 'test_*.py'

# The pre-push gate selector and its tests (#666); cheap, and a wrong selector would let a push through unchecked.
step "pre-push gate tests (#666)"
python3 -I tools/gate/test_select.py
for t in gate_prepush_test gate_legacy_stamp_test gate_hook_e2e_test gate_gitdir_test gate_override_test gate_dirty_test gate_review_test; do bash "tools/tests/$t.sh"; done
# the review records and the gate that reads them (#679, #686)
python3 -I orchestration/tools/test_records.py

# The badge and agent guards and the bench tooling (#726, #614, #776): until #776 the legacy ctest ran these (host_tests/
# CMakeLists.txt, as add_test in the v2 gate). Each kept tool's test runs here: nothing guards the guard otherwise.
step "guard and bench tool tests (agent guard, on-air guard, agent-bench, load-ram, badge console, serial log)"
for t in guard_agent_test guard_onair_test agent_bench_test ci_run_test ram_target_test heavy_lock_test gate_stamp_test elf_archive_test app_ld_flags_test badge_usage_test badge_log_test badge_sd_route_test badge_console_ctrl_test; do
  bash "tools/tests/$t.sh"
done
for t in v3_load_ram_test load_ram_run_test serial_log_test; do python3 -I "tools/tests/$t.py"; done

step "tests leave no temp files behind (#820)"
no_tmp_leaks

step "release build: qemu-virt (apps first, then the kernel)"
./build.sh qemu-virt
step "release build: esp32p4, both profiles (#659: prod kernel.bin, check kernel-check-a.bin + kernel-check-b.bin + kernel-check-c.bin; RAM-only)"
./build.sh esp32p4
step "release build: esp32p4 probe-622 (the #622 APM probe bench image)"
./build.sh esp32p4 probe-622
step "release build: esp32p4 health-bench (the #659 health bench image, #676)"
./build.sh esp32p4 health-bench
step "release build: esp32p4 crash-test (the #681 checklist kernel, #685)"
./build.sh esp32p4 crash-test
step "release build: esp32p4 crash-test-late (the #681 stable-clears-the-count bench image)"
./build.sh esp32p4 crash-test-late
step "release build: esp32p4 display-bench (the #684 display stop bench image)"
./build.sh esp32p4 display-bench
step "release build: esp32p4 gfx-bench (the #689 graphics bench images: prod's 128 B L2 lines, and 64 B, #701)"
./build.sh esp32p4 gfx-bench
step "release build: esp32p4 c6-dev (the #720 C6 dev image: c6 info, write c6img, status, sdio)"
./build.sh esp32p4 c6-dev
step "release build: esp32p4 compositor-bench (the #632 compositor bench image)"
./build.sh esp32p4 compositor-bench
step "release build: esp32p4 c6-link-bench (the #794 P4 link host end over SDIO: c6link commands)"
./build.sh esp32p4 c6-link-bench

step "release build: esp32p4 sys-dev (the #757 settings dev image: setting get, set)"
./build.sh esp32p4 sys-dev

step "release build: esp32p4 sys-dev-prod (#844: the prod slot bundle with the sys-dev console words; bench only)"
./build.sh esp32p4 sys-dev-prod

step "release build: esp32p4 kcold-bench (#793: prod plus the KCOLD boot install, a slot-boot image; its slot image carries the blob)"
./build.sh esp32p4 kcold-bench
step "system image: esp32p4 sys-home (#805: Home linked for core app place 0; sysbundle.py accepts it as a core app in that place)"
./build.sh esp32p4 sys-home
step "release build: esp32p4 sys-bench (the #782 slot image: the kernel plus the echo-svc and rogue-svc stand-ins in the bundle)"
./build.sh esp32p4 sys-bench
./build.sh esp32p4 sys-bench-echo # echo-svc alone: the #791 GOOD row
step "system image: esp32p4 net-svc-elf (#770: the net service linked at system place 7, the 128 KiB text place; the kernel does not serve its frame link yet)"
./build.sh esp32p4 net-svc-elf
step "system image: esp32p4 ext-app (#627: an app built outside the workspace, from a temp dir, as core app 0 in a slot image)"
./build.sh esp32p4 ext-app
step "release build: esp32p4 sys-fs-bench (#630: fs-svc with its bench self-test alone in a prod-kernel slot image)"
./build.sh esp32p4 sys-fs-bench
step "release build: esp32p4 sd-absent, sd-init, sd-read (#831: the prod bundle and kernel with the card driver faking a missing or unresponsive card; bench only)"
for m in absent init read; do ./build.sh esp32p4 sd-$m; done
step "release build: esp32p4 sd-image (#840: the prod kernel with the card replaced by a RAM disk and fs-svc provisioning it; bench only)"
./build.sh esp32p4 sd-image
step "release build: esp32p4 rng-dump (#773: the prod bundle and kernel printing raw noise-source words for the bench; bench only)"
./build.sh esp32p4 rng-dump
step "release build: esp32p4 wifi-bench (#770: the prod bundle and kernel sending the gate's dummy network as JOIN; bench only)"
LICHEN_WIFI_FILE=$WIFI_DUMMY ./build.sh esp32p4 wifi-bench
step "release build: probe-p4 (unchanged PoC, must keep building)"
LICHEN_PROBE_ID=check cargo build --locked -q --release -p lichen-probe-p4 --target $TARGET --target-dir target/probe-p4

step "release build: probe-psram (#620, stage all)"
LICHEN_PSRAM_STAGE=all cargo build --locked -q --release -p lichen-probe-psram --target $TARGET --target-dir target/probe-psram

step "release build: probe-low (#740, all three modes)"
for m in load arm verify; do
  LICHEN_PROBE_LOW_MODE=$m cargo build --locked -q --release -p lichen-probe-low --target $TARGET --target-dir target/probe-low-$m
done

step "perf lab (#648): perflab + probe-perf, own gate"
./probe-perf/check.sh

step "clippy -D warnings"
CL=(cargo clippy --locked -q --target-dir target/clippy)
"${CL[@]}" -p lichen-kcore -p lichen-abi -p lichen-gfx -p lichen-ui -p lichen-link -p lichen-fs -p lichen-rng -p meshcore-proto --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-link --target $TARGET -- -D warnings # no_std proof (#721)
"${CL[@]}" -p lichen-fs --target $TARGET -- -D warnings # no_std proof for the FAT service (#630)
"${CL[@]}" -p lichen-gfx --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-ui --target $TARGET -- -D warnings # no_std proof (#652)
"${CL[@]}" -p meshcore-proto --target $TARGET -- -D warnings # no_std proof (#878)
"${CL[@]}" -p lichen-platform-esp32p4 --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-platform-esp32p4 --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-platform-esp32p4 --features bench-experiments,probe-622 --target $TARGET -- -D warnings
"${CL[@]}" -p lichen-platform-esp32p4 --features bench-experiments,probe-622 --all-targets --target $HOST -- -D warnings
"${CL[@]}" -p lichen-probe-psram --target $TARGET -- -D warnings
LICHEN_PROBE_LOW_MODE=load "${CL[@]}" -p lichen-probe-low --target $TARGET -- -D warnings
for app in heartbeat attacker; do
  LICHEN_APP_LD=$PWD/target/lichen/qemu-virt/$app.ld "${CL[@]}" -p $app --target $TARGET -- -D warnings
done
for app in worker rogue; do
  LICHEN_APP_LD=$PWD/target/lichen/esp32p4/$app.ld "${CL[@]}" -p $app --target $TARGET -- -D warnings
done
LICHEN_APP_LD=$PWD/target/lichen/esp32p4/sys-fs-svc.ld "${CL[@]}" -p fs-svc --features benchfmt --target $TARGET -- -D warnings # #840 bench provisioning
for app in echo-svc rogue-svc gfx-svc fs-svc rng-svc net-svc; do # the #782 stand-ins, the #790 gfx service, the #630 fs service, the #773 rng service and the #770 net service, linked in the system window
  LICHEN_APP_LD=$PWD/target/lichen/esp32p4/sys-$app.ld "${CL[@]}" -p $app --target $TARGET -- -D warnings
done
LICHEN_APP_HEARTBEAT=$PWD/target/lichen/qemu-virt/heartbeat.bin LICHEN_APP_ATTACKER=$PWD/target/lichen/qemu-virt/attacker.bin \
  LICHEN_APP_ATTACKER2=$PWD/target/lichen/qemu-virt/attacker2.bin \
  "${CL[@]}" -p lichen-kernel --target $TARGET --no-default-features --features qemu-virt -- -D warnings
# Every esp32p4 profile (#659): prod, prod + perf, check (both halves; + perf), the two bench halves, the probe.
for f in esp32p4 esp32p4,perf esp32p4,check esp32p4,check,perf esp32p4,check-a,perf esp32p4,check-b,perf esp32p4,check-c,perf \
  esp32p4,check-a,perf,probe-622 esp32p4,health-bench esp32p4,c6-dev esp32p4,compositor-bench esp32p4,sys-dev esp32p4,kcold,blk,sys-dev esp32p4,kcold,blk,sys-dev,c6-mgr esp32p4,svc-kill esp32p4,c6-link-bench esp32p4,kcold esp32p4,kcold,blk esp32p4,kcold,blk,c6-mgr esp32p4,kcold,blk,sd-image \
  esp32p4,crash-test,kcold esp32p4,crash-test-late,kcold esp32p4,display-bench,kcold esp32p4,gfx-bench,kcold \
  esp32p4,gfx-bench-l2-64,kcold; do
  "${CL[@]}" -p lichen-kernel --target $TARGET --no-default-features --features $f -- -D warnings
done
LICHEN_WIFI_FILE=$WIFI_DUMMY "${CL[@]}" -p lichen-kernel --target $TARGET --no-default-features --features esp32p4,kcold,blk,wifi-bench -- -D warnings

step "bench-experiments stays out of the kernel"
tree=$(for f in esp32p4 esp32p4,check,perf; do cargo tree --locked -p lichen-kernel --no-default-features --features $f -e features; done)
probe_tree=$(cargo tree --locked -p lichen-probe-psram -e features)
if ! grep -q 'feature "bench-experiments"' <<<"$probe_tree"; then
  echo "guard self-test failed: the probe's tree does not show bench-experiments" >&2
  exit 1
fi
if grep -q 'feature "bench-experiments"' <<<"$tree"; then
  echo "bench-experiments is enabled in the kernel's dependency tree" >&2
  exit 1
fi

step "prod contains no check code (#659)"
# The check-only markers: the harness canary, the bring-up's U entry and fault target, the U stub page, the bring-up
# trap vector with its U return and context (review-659 M3: prod has one vector, task_trap_entry), task_leave (prod's
# processes never hand the hart back), and the bench protocol's BEGIN rows. The two check halves together must have
# every one (the guard's self-test); prod none.
NM="$SYSROOT_BIN/llvm-nm"
check_only() { # elf bin: prints the markers found
  "$NM" "$1" | awk '$3 ~ /^(KCANARY|run_user|planted_fault|u_echo|trap_entry|to_kernel|k_ctx|task_leave)$/ { print $3 }'
  if grep -aq 'BEGIN ' "$2"; then echo 'BEGIN string'; fi
}
found=$(for h in a b; do
  check_only target/lichen/esp32p4/kernel-check-$h.elf target/lichen/esp32p4/kernel-check-$h.bin
done | sort -u | wc -l)
if [ "$found" -ne 9 ]; then
  echo "guard self-test failed: the check images show $found of 9 check-only markers" >&2
  exit 1
fi
leak=$(check_only target/lichen/esp32p4/kernel.elf target/lichen/esp32p4/kernel.bin)
if [ -n "$leak" ]; then
  echo "prod image contains check-only code: $leak" >&2
  exit 1
fi
echo "prod: no check-only marker (the check images have all 9)"
# #792: the static SHM pool is the QEMU/host backing and hart 0's direct way (check images); no prod-family image may link it
# (a prod SHM block is palloc's). Self-test: the check image has the pool module's symbols.
pool_syms() { "$NM" "$1" | awk '$3 ~ /3shm6pooled/ { n++ } END { print n + 0 }'; }
if [ "$(pool_syms target/lichen/esp32p4/kernel-check-b.elf)" -eq 0 ]; then
  echo "guard self-test failed: the check image shows no static SHM pool symbol" >&2
  exit 1
fi
for k in kernel kernel-sys-bench kernel-sys-dev kernel-sys-dev-prod kernel-c6-dev kernel-health-bench kernel-gfx-bench kernel-compositor-bench kernel-display-bench kernel-crash-test kernel-crash-test-late kernel-kcold-bench; do
  if [ "$(pool_syms target/lichen/esp32p4/$k.elf)" -ne 0 ]; then
    echo "the prod-family image $k links the static SHM pool (#792)" >&2
    exit 1
  fi
done
echo "prod family: no static SHM pool (check images have it)"

step "probe-622 stays out of prod and the check images (review-622 A1)"
# Symbol lists in variables, not pipes: grep -q closing a pipe early fails it under pipefail.
probe_syms='allow_user_all_but|probe_view|with_bus_clock|bringup_apm_probe|apm_mload|PROBE_OPEN|reseal'
probe_nm=$("$NM" -C target/lichen/esp32p4/kernel-probe-622.elf)
if ! grep -Eq "$probe_syms" <<<"$probe_nm"; then
  echo "guard self-test failed: the probe-622 image has none of the probe symbols" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-c6-link-bench kernel-kcold-bench; do
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -E "$probe_syms" <<<"$k_nm"; then
    echo "probe-622 symbols in $k.elf" >&2
    exit 1
  fi
done

step "health-bench stays out of prod and the check images (#676, review-659-2d L2)"
# The fault injection and the dry bootstate: symbols, plus the injection's log text in the loaded image.
hb_syms='bootstate::dry|health::BENCH_(START|ON)'
hb_nm=$("$NM" -C target/lichen/esp32p4/kernel-health-bench.elf)
if ! grep -Eq "$hb_syms" <<<"$hb_nm" || ! grep -aq 'health bench' target/lichen/esp32p4/kernel-health-bench.bin; then
  echo "guard self-test failed: the health-bench image shows no bench symbol or text" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-c6-link-bench kernel-kcold-bench; do
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -E "$hb_syms" <<<"$k_nm" || grep -aq 'health bench' target/lichen/esp32p4/$k.bin; then
    echo "health-bench code in $k" >&2
    exit 1
  fi
done
echo "health-bench: only in kernel-health-bench"

step "crash-test stays out of prod and the check images (#685)"
ct_syms='health::crash_test::'
ct_nm=$("$NM" -C target/lichen/esp32p4/kernel-crash-test.elf)
if ! grep -q "$ct_syms" <<<"$ct_nm" || ! grep -aq 'crash test' target/lichen/esp32p4/kernel-crash-test.bin; then
  echo "guard self-test failed: the crash-test image shows no crash-test symbol or text" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-health-bench kernel-display-bench kernel-gfx-bench kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -q "$ct_syms" <<<"$k_nm" || grep -aq 'crash test' target/lichen/esp32p4/$k.bin; then
    echo "crash-test code in $k" >&2
    exit 1
  fi
done
echo "crash-test: only in kernel-crash-test"

step "crash-test-late stays out of every other image (#681)"
ctl_text='crash test late:'
if ! grep -aq "$ctl_text" target/lichen/esp32p4/kernel-crash-test-late.bin || grep -aq 'crash test: panic in' target/lichen/esp32p4/kernel-crash-test-late.bin; then
  echo "guard self-test failed: the crash-test-late image lacks its own row text or carries the early one" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-display-bench kernel-c6-link-bench kernel-kcold-bench; do
  if grep -aq "$ctl_text" target/lichen/esp32p4/$k.bin; then
    echo "crash-test-late code in $k" >&2
    exit 1
  fi
done
echo "crash-test-late: only in kernel-crash-test-late"

step "display-bench stays out of every other image (#684, review-684-trunk L1)"
# The stop bench's symbol (#[inline(never)]) and its row text in the loaded image, as the crash-test guard does.
db_syms='stop_bench'
db_text='display stop bench'
db_nm=$("$NM" -C target/lichen/esp32p4/kernel-display-bench.elf)
if ! grep -q "$db_syms" <<<"$db_nm" || ! grep -aq "$db_text" target/lichen/esp32p4/kernel-display-bench.bin; then
  echo "guard self-test failed: the display-bench image shows no stop_bench symbol or text" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late kernel-gfx-bench \
  kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -q "$db_syms" <<<"$k_nm" || grep -aq "$db_text" target/lichen/esp32p4/$k.bin; then
    echo "display-bench code in $k" >&2
    exit 1
  fi
done
echo "display-bench: only in kernel-display-bench"

step "gfx-bench stays out of every other image (#689)"
# The bench's bandwidth loop and core 1's hammer (#701 A; both #[inline(never)]) and its done row in the loaded image;
# both variants must have all three.
gb_syms='gfxbench::bw|gfxhammer::core1'
gb_text='graphics bench done'
for g in kernel-gfx-bench kernel-gfx-bench-l2-64; do
  gb_nm=$("$NM" -C target/lichen/esp32p4/$g.elf)
  if ! grep -q 'gfxbench::bw' <<<"$gb_nm" || ! grep -q 'gfxhammer::core1' <<<"$gb_nm" ||
    ! grep -aq "$gb_text" target/lichen/esp32p4/$g.bin; then
    echo "guard self-test failed: $g shows no gfxbench::bw or gfxhammer::core1 symbol, or no text" >&2
    exit 1
  fi
done
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-display-bench \
  kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -Eq "$gb_syms" <<<"$k_nm" || grep -aq "$gb_text" target/lichen/esp32p4/$k.bin; then
    echo "gfx-bench code in $k" >&2
    exit 1
  fi
done
echo "gfx-bench: only in kernel-gfx-bench and kernel-gfx-bench-l2-64"

step "c6-dev stays out of every other image (#720)"
# The C6 dev commands: their module's symbols (the console jobs, the SDIO bring-up) and their write record text in the
# loaded image: c6-dev only. The ROM session (#719: the pump and kcore's Session) is the dev commands' and, since #734,
# the C6 manager's (`c6-mgr`, prod only), which no console reaches; every other image has neither.
c6_syms='c6::(bench|jobs|sdio)::'
c6_rom='c6::link::|c6rom::Session'
c6_text='c6write parts='
c6_nm=$("$NM" -C target/lichen/esp32p4/kernel-c6-dev.elf)
if ! grep -Eq "$c6_syms" <<<"$c6_nm" || ! grep -Eq "$c6_rom" <<<"$c6_nm" || ! grep -aq "$c6_text" target/lichen/esp32p4/kernel-c6-dev.bin; then
  echo "guard self-test failed: the c6-dev image shows no c6 dev symbol or text" >&2
  exit 1
fi
k_nm=$("$NM" -C target/lichen/esp32p4/kernel.elf)
if ! grep -q 'c6::mgr::' <<<"$k_nm" || ! grep -Eq "$c6_rom" <<<"$k_nm"; then
  echo "guard self-test failed: prod shows no C6 manager (#734)" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late \
  kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-sys-dev kernel-sys-dev-prod kernel-kcold-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -Eq "$c6_syms" <<<"$k_nm" || grep -aq "$c6_text" target/lichen/esp32p4/$k.bin; then
    echo "c6-dev code in $k" >&2
    exit 1
  fi
  # prod and sys-dev-prod carry the C6 manager (#734, #852: the c6up words), so the ROM session belongs to both
  [ $k = kernel ] || [ $k = kernel-sys-dev-prod ] && continue
  if grep -Eq "$c6_rom" <<<"$k_nm"; then
    echo "the C6 ROM session in $k, which has no C6 manager" >&2
    exit 1
  fi
done
# kernel-c6-link-bench (#794) shares c6::sdio (the claim and the card init) on purpose; it has no ROM pump, jobs or
# write record, which its own guard below and the c6write text check here keep out.
if grep -aq "$c6_text" target/lichen/esp32p4/kernel-c6-link-bench.bin || grep -Eq 'c6::(bench|jobs|link)::|c6rom::Session' <<<"$("$NM" -C target/lichen/esp32p4/kernel-c6-link-bench.elf)"; then
  echo "c6-dev code in kernel-c6-link-bench" >&2
  exit 1
fi
echo "c6-dev: only in kernel-c6-dev"

step "compositor-bench stays out of every other image (#632)"
# The compositor's round (#[inline(never)]) and its row text in the loaded image.
cb_syms='compositor::poll'
cb_text='two surfaces composited:'
cb_nm=$("$NM" -C target/lichen/esp32p4/kernel-compositor-bench.elf)
if ! grep -q 'compositor::poll' <<<"$cb_nm" ||
  ! grep -aq "$cb_text" target/lichen/esp32p4/kernel-compositor-bench.bin; then
  echo "guard self-test failed: kernel-compositor-bench shows no compositor::poll symbol, or no text" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late \
  kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -Eq "$cb_syms" <<<"$k_nm" || grep -aq "$cb_text" target/lichen/esp32p4/$k.bin; then
    echo "compositor-bench code in $k" >&2
    exit 1
  fi
done
echo "compositor-bench: only in kernel-compositor-bench"

step "sys-dev stays out of every other image (#757)"
# The settings dev commands with their synthetic caps: their module's symbols (command is #[inline(never)], the parser
# is kcore's setcmd) and the parser's refusal text in the loaded image (the reply lines are format pieces, too short
# to grep). Prod proves the caps gate with a real manifest (#634).
sd_syms='sysdev::|setcmd::|keycmd::|fscmd::|prod::jobcmd::|c6upcmd::|c6::mgr::cold::word'
sd_text='bad_caps|bad_power|bad_key_cmd|bad_fs_cmd|bad_c6up_cmd'
sd_nm=$("$NM" -C target/lichen/esp32p4/kernel-sys-dev.elf)
if ! grep -Eq "$sd_syms" <<<"$sd_nm" || ! grep -aqE "$sd_text" target/lichen/esp32p4/kernel-sys-dev.bin; then
  echo "guard self-test failed: the sys-dev image shows no settings dev symbol or text" >&2
  exit 1
fi
sdp_nm=$("$NM" -C target/lichen/esp32p4/kernel-sys-dev-prod.elf)
if ! grep -Eq "$sd_syms" <<<"$sdp_nm" || ! grep -aq 'gfx-svc' target/lichen/esp32p4/kernel-sys-dev-prod.bin; then
  echo "guard self-test failed: kernel-sys-dev-prod lacks the sys-dev words or the prod table" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late \
  kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-compositor-bench kernel-c6-link-bench kernel-kcold-bench \
  kernel-sys-fs-bench kernel-sd-absent kernel-sd-init kernel-sd-read kernel-sd-image kernel-rng-dump kernel-wifi-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -Eq "$sd_syms" <<<"$k_nm" || grep -aqE "$sd_text" target/lichen/esp32p4/$k.bin; then
    echo "sys-dev code in $k" >&2
    exit 1
  fi
done
# the storage words (#836: they format the card without the key hold) are in the one dev image that has a card
if ! grep -Eq 'fscmd::' <<<"$sdp_nm" || ! grep -Eq 'prod::jobcmd::' <<<"$sdp_nm" || ! grep -aq 'bad_fs_cmd' target/lichen/esp32p4/kernel-sys-dev-prod.bin; then
  echo "guard self-test failed: kernel-sys-dev-prod lacks the storage dev words" >&2
  exit 1
fi
# the C6 install words (#734) are in the one dev image that has the C6 manager
if ! grep -Eq 'c6::mgr::cold::word' <<<"$sdp_nm" || ! grep -aq 'bad_c6up_cmd' target/lichen/esp32p4/kernel-sys-dev-prod.bin; then
  echo "guard self-test failed: kernel-sys-dev-prod lacks the c6up words" >&2
  exit 1
fi
echo "sys-dev: only in kernel-sys-dev and kernel-sys-dev-prod"
step "svc-kill stays out of prod and every other image (#797)"
# The service-kill dev command (rule: debug commands behind dev mode): its module's symbols (the parser is kcore's, which
# the linker drops from prod) and its reply text in the loaded image. Only the system bench images carry it; the list of
# the others is every kernel image built, not a hand-kept one.
sk_syms='svckill::'
sk_text='svckill service='
for k in kernel-sys-bench kernel-sys-bench-echo; do
  sk_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if ! grep -q "$sk_syms" <<<"$sk_nm" || ! grep -aq "$sk_text" target/lichen/esp32p4/$k.bin; then
    echo "guard self-test failed: $k shows no svckill symbol or text" >&2
    exit 1
  fi
done
mapfile -t sk_others < <(ls target/lichen/esp32p4/kernel*.bin | grep -v '\.slot\.bin$' | grep -v 'kernel-sys-bench')
[ ${#sk_others[@]} -ge 10 ] || { echo "guard self-test failed: only ${#sk_others[@]} other kernel images found" >&2; exit 1; }
for b in "${sk_others[@]}"; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C "${b%.bin}.elf")
  if grep -q "$sk_syms" <<<"$k_nm" || grep -aq "$sk_text" "$b"; then
    echo "svc-kill code in $b" >&2
    exit 1
  fi
done
echo "svc-kill: only in the system bench images (kernel-sys-bench, kernel-sys-bench-echo)"

step "the SD fault injection stays out of prod and every other image (#831)"
# The injector's marker texts (kernel's `inject` module, cold code: so in the ELF and the slot image's blob, not in the loaded
# .bin) and its symbols. Only the three sd-* bench images carry them; the others are every kernel image built.
sf_syms='sdfault::|blkdrv::inject'
sf_text='sdfault-inject'
for k in kernel-sd-absent kernel-sd-init kernel-sd-read; do
  sf_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if ! grep -Eq "$sf_syms" <<<"$sf_nm" || ! grep -aq "$sf_text" target/lichen/esp32p4/$k.slot.bin; then
    echo "guard self-test failed: $k shows no injector symbol or text" >&2
    exit 1
  fi
done
mapfile -t sf_others < <(ls target/lichen/esp32p4/kernel*.elf | grep -v '\.flash\.elf$' | grep -Ev 'kernel-sd-(absent|init|read)')
[ ${#sf_others[@]} -ge 10 ] || { echo "guard self-test failed: only ${#sf_others[@]} other kernel images found" >&2; exit 1; }
for e in "${sf_others[@]}"; do
  sf_nm=$("$NM" -C "$e")
  if grep -Eq "$sf_syms" <<<"$sf_nm" || grep -aq "$sf_text" "$e" "${e%.elf}.bin" "${e%.elf}.slot.bin" "${e%.elf}.kcold.blob" 2>/dev/null; then
    echo "SD fault injection in $e" >&2
    exit 1
  fi
done
echo "sd fault injection: only in kernel-sd-absent, kernel-sd-init, kernel-sd-read"

step "the SD RAM disk image and fs-svc's benchfmt stay out of prod and every other image (#840)"
# The RAM disk's symbols and marker text (kernel's `blkdrv::ramdisk`, cold code) and fs-svc's bench line text: only
# kernel-sd-image and its fs-svc image carry them.
sr_syms='blkdrv::ramdisk'
sr_text='sdimage-ram'
sr_nm=$("$NM" -C target/lichen/esp32p4/kernel-sd-image.elf)
if ! grep -Eq "$sr_syms" <<<"$sr_nm" || ! grep -aq "$sr_text" target/lichen/esp32p4/kernel-sd-image.slot.bin \
  || ! grep -aq 'fs-svc: benchfmt' target/lichen/esp32p4/sys-fs-svc-benchfmt.elf target/lichen/esp32p4/kernel-sd-image.slot.bin; then
  echo "guard self-test failed: kernel-sd-image shows no RAM disk symbol or text" >&2
  exit 1
fi
mapfile -t sr_others < <(ls target/lichen/esp32p4/kernel*.elf | grep -v '\.flash\.elf$' | grep -v 'kernel-sd-image')
[ ${#sr_others[@]} -ge 10 ] || { echo "guard self-test failed: only ${#sr_others[@]} other kernel images found" >&2; exit 1; }
for e in "${sr_others[@]}"; do
  if grep -Eq "$sr_syms" <<<"$("$NM" -C "$e")" || grep -aq "$sr_text" "$e" "${e%.elf}.bin" "${e%.elf}.slot.bin" "${e%.elf}.kcold.blob" 2>/dev/null \
    || grep -aq 'fs-svc: benchfmt' "${e%.elf}.slot.bin" 2>/dev/null; then
    echo "SD RAM disk or benchfmt in $e" >&2
    exit 1
  fi
done
for f in target/lichen/esp32p4/sys-fs-svc.elf target/lichen/esp32p4/sys-fs-svc-selftest.elf; do
  if grep -aq 'fs-svc: benchfmt' "$f"; then
    echo "benchfmt in $f" >&2
    exit 1
  fi
done
echo "sd ram disk: only in kernel-sd-image (and benchfmt only in its fs-svc image)"

step "the raw entropy dump stays out of prod and every other image (#773)"
# The dump's console lines (cold code, so in the ELF and the slot image's blob) and its module's symbols. Only kernel-rng-dump
# carries them: the raw noise source must never be printed by a release image.
rd_syms='rng_dump'
rd_text='rngdump'
rd_nm=$("$NM" -C target/lichen/esp32p4/kernel-rng-dump.elf)
if ! grep -q "$rd_syms" <<<"$rd_nm" || ! grep -aq "$rd_text" target/lichen/esp32p4/kernel-rng-dump.slot.bin; then
  echo "guard self-test failed: kernel-rng-dump shows no dump symbol or text" >&2
  exit 1
fi
mapfile -t rd_others < <(ls target/lichen/esp32p4/kernel*.elf | grep -v '\.flash\.elf$' | grep -v 'kernel-rng-dump')
[ ${#rd_others[@]} -ge 10 ] || { echo "guard self-test failed: only ${#rd_others[@]} other kernel images found" >&2; exit 1; }
for e in "${rd_others[@]}"; do
  rd_nm=$("$NM" -C "$e")
  if grep -q "$rd_syms" <<<"$rd_nm" || grep -aq "$rd_text" "$e" "${e%.elf}.bin" "${e%.elf}.slot.bin" "${e%.elf}.kcold.blob" 2>/dev/null; then
    echo "raw entropy dump in $e" >&2
    exit 1
  fi
done
echo "raw entropy dump: only in kernel-rng-dump"

step "the wifi-bench credentials and marker stay out of every other image (#770)"
# The bench network's credentials are built into kernel-wifi-bench only (kernel/build.rs refuses LICHEN_WIFI_FILE for any
# other image). Proof with the gate's dummy values: both, and the marker, are in that image (the self-test) and in no
# other kernel image, slot image or KCOLD blob.
wb_text='LICHEN-WIFI-BENCH-BUILD|lichen-gate-dummy-ssid|lichen-gate-dummy-psk'
for v in LICHEN-WIFI-BENCH-BUILD lichen-gate-dummy-ssid lichen-gate-dummy-psk; do
  grep -aq "$v" target/lichen/esp32p4/kernel-wifi-bench.slot.bin || { echo "guard self-test failed: kernel-wifi-bench lacks $v" >&2; exit 1; }
done
mapfile -t wb_others < <(ls target/lichen/esp32p4/kernel*.elf | grep -v '\.flash\.elf$' | grep -v 'kernel-wifi-bench')
[ ${#wb_others[@]} -ge 10 ] || { echo "guard self-test failed: only ${#wb_others[@]} other kernel images found" >&2; exit 1; }
for e in "${wb_others[@]}"; do
  if grep -aqE "$wb_text" "$e" "${e%.elf}.bin" "${e%.elf}.slot.bin" "${e%.elf}.kcold.blob" 2>/dev/null; then
    echo "wifi-bench credentials or marker in $e" >&2
    exit 1
  fi
done
echo "wifi-bench: credentials and marker only in kernel-wifi-bench"

step "c6-link-bench stays out of every other image (#794)"
# The bench's glue (`c6::linkbench`, its #[inline(never)] command) and the console's reply text in the loaded image. The
# session itself is in the images with prod's link (`c6::prodlink`, which comes with `blk`: kernel, kernel-sys-dev-prod)
# and in no other.
lb_syms='linkbench::'
lh_syms='lichen_link_host::|c6::prodlink'
lb_text='c6link ev='
lb_nm=$("$NM" -C target/lichen/esp32p4/kernel-c6-link-bench.elf)
if ! grep -Eq "$lb_syms" <<<"$lb_nm" || ! grep -aq "$lb_text" target/lichen/esp32p4/kernel-c6-link-bench.bin; then
  echo "guard self-test failed: the c6-link-bench image shows no link host symbol or text" >&2
  exit 1
fi
for k in kernel kernel-sys-dev-prod; do
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -Eq "$lb_syms" <<<"$k_nm" || grep -aq "$lb_text" target/lichen/esp32p4/$k.bin; then
    echo "c6-link-bench code in $k" >&2
    exit 1
  fi
  grep -Eq "$lh_syms" <<<"$k_nm" || { echo "$k lost the C6 link (#794)" >&2; exit 1; }
done
for k in kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late \
  kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-compositor-bench kernel-sys-dev kernel-sys-bench kernel-kcold-bench; do
  # nm outside the `if`: under set -e a failure inside a condition would be swallowed and the guard would pass
  k_nm=$("$NM" -C target/lichen/esp32p4/$k.elf)
  if grep -Eq "$lb_syms|$lh_syms" <<<"$k_nm" || grep -aq "$lb_text" target/lichen/esp32p4/$k.bin; then
    echo "c6 link code in $k" >&2
    exit 1
  fi
done
echo "c6-link-bench: only in kernel-c6-link-bench; the link session also in the prod images"

step "the system stand-ins stay out of prod and every other image (#782, #803)"
# The test stand-ins (echo-svc, rogue-svc) exist only as entries of the sys-bench tables and as images in their slot
# bundles, never in any other kernel, prod included. The one real service in a table besides the benches is prod's gfx-svc
# (#803, apps/sys-prod.json): kernel.bin has it, no other kernel but the sys-bench ones does. The names are the markers.
si_text='echo-svc|rogue-svc'
if ! grep -aEq "$si_text" target/lichen/esp32p4/kernel-sys-bench.bin || ! grep -aq 'gfx-svc' target/lichen/esp32p4/kernel-sys-bench.bin; then
  echo "guard self-test failed: kernel-sys-bench.bin does not carry its stand-in table" >&2
  exit 1
fi
if ! grep -aq 'gfx-svc' target/lichen/esp32p4/kernel.bin; then
  echo "guard self-test failed: the prod kernel does not carry its gfx-svc table" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late \
  kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-compositor-bench kernel-sys-dev kernel-c6-link-bench kernel-kcold-bench; do
  if grep -aEq "$si_text" target/lichen/esp32p4/$k.bin; then
    echo "system stand-in in $k" >&2
    exit 1
  fi
  if [ $k != kernel ] && grep -aq 'gfx-svc' target/lichen/esp32p4/$k.bin; then
    echo "the gfx-svc table is prod's alone, not $k's" >&2
    exit 1
  fi
done
# The tables as built: every profile but prod and the sys-bench ones embeds the empty table (a header, 12 bytes, count 0);
# prod's is exactly seven entries (84 bytes each after the 12-byte header: 600 bytes, count 7): the gfx service, the fs
# service (#630), the rng service (#773), then the core apps Home (#787), Settings and Status (#822), Updater (#640); roles service (1) or core app (0), no stand-in.
if [ "$(stat -c %s target/lichen/esp32p4/sysimg-empty.bin)" -ne 12 ] || ! cmp -s <(head -c 8 target/lichen/esp32p4/sysimg-empty.bin) <(printf 'LSIT\1\0\0\0'); then
  echo "the empty system image table is not empty" >&2
  exit 1
fi
prod_table=target/lichen/esp32p4/sysimg-prod.bin
prod_ok=1
if [ "$(stat -c %s $prod_table)" -ne 684 ] || ! cmp -s <(head -c 8 $prod_table) <(printf 'LSIT\1\0\10\0'); then prod_ok=0; fi
k=0
for want in gfx-svc:1 fs-svc:1 rng-svc:1 net-svc:1 Home:0 Settings:0 Status:0 Updater:0; do
  off=$((12 + 84 * k)); name=${want%:*}; role=${want#*:}
  if ! cmp -s <(tail -c +$((off + 1)) $prod_table | head -c $((${#name} + 1))) <(printf '%s\0' "$name") ||
    [ "$(od -An -tu1 -j$((off + 56)) -N1 $prod_table | tr -d ' ')" != "$role" ]; then prod_ok=0; fi
  k=$((k + 1))
done
if [ $prod_ok -ne 1 ]; then
  echo "the prod system image table is not gfx-svc, fs-svc, rng-svc, net-svc, then the core apps Home, Settings, Status and Updater" >&2
  exit 1
fi
# The health gate (#783, #791) replaces the release lock: a kernel image whose EMBEDDED table (exactly one per image)
# holds a Service entry must carry the gate (the supervisor's "svc.gate" line, which only the real `svc` has), and the
# prod kernel must carry it whatever its table says. Self-tests: the images with the stand-in
# `svc` (c6-dev, health-bench) must be refused by `gate-image` (exit 1), and the unit tests build a Service table
# without the gate.
# The list is every kernel image built, not a hand-kept one (a new profile with services is covered at once); the slot
# images are the same kernels plus a bundle. check-prod-image reads each image's embedded table and requires the gate
# where it holds a Service entry; the prod kernel must carry the gate whatever its table says.
mapfile -t kernels < <(ls target/lichen/esp32p4/kernel*.bin | grep -v '\.slot\.bin$')
[ ${#kernels[@]} -ge 14 ] || { echo "guard self-test failed: only ${#kernels[@]} kernel images found" >&2; exit 1; }
python3 -I tools/sysbundle.py check-prod-image "${kernels[@]}"
python3 -I tools/sysbundle.py gate-image target/lichen/esp32p4/kernel.bin
for k in kernel-c6-dev kernel-health-bench; do
  rc=0; python3 -I tools/sysbundle.py gate-image target/lichen/esp32p4/$k.bin 2>/dev/null || rc=$?
  [ $rc -eq 1 ] || { echo "guard self-test failed: gate-image must refuse $k (stand-in svc, exit 1, got $rc)" >&2; exit 1; }
done
# the flashable slot image: its kernel part is checked like the RAM image (the bundle follows at 0x40000), and the
# bench's own check of a slot image (bundle header, bounds) accepts it
python3 -I tools/check_image.py --prod --flash-only --kcold target/lichen/esp32p4/kernel-sys-bench.elf target/lichen/esp32p4/kernel-sys-bench.slot.bin
cargo run --locked -q --release --manifest-path bench/Cargo.toml --target-dir bench/target -- check-image --slot target/lichen/esp32p4/kernel-sys-bench.slot.bin
# #802: the kcold slot image the packer really wrote passes the bench's slot rule (the blob mirror is tested on a packer fixture too)
cargo run --locked -q --release --manifest-path bench/Cargo.toml --target-dir bench/target -- check-image --slot target/lichen/esp32p4/kernel-kcold-bench.slot.bin
# prod's flashable slot image (#803): its kernel part is checked as a prod image (the bundle follows at 0x40000), and the
# bench's own check of a slot image (bundle header, bounds) accepts it
python3 -I tools/check_image.py --prod --flash-only --kcold target/lichen/esp32p4/kernel.elf target/lichen/esp32p4/kernel.slot.bin
cargo run --locked -q --release --manifest-path bench/Cargo.toml --target-dir bench/target -- check-image --slot target/lichen/esp32p4/kernel.slot.bin
echo "system stand-ins: only in kernel-sys-bench (prod table is gfx-svc, fs-svc, rng-svc and the core apps), health gate in prod and sys-bench"

# The fs service's bench self-test (#630) is the sys-fs-bench image's alone: its marker is in that bundle's fs image and in no
# other image, the prod fs-svc included (the kernel images carry the hash of their bundle, never the bundle, so the check is on
# the bundle images and the slot images).
step "the fs-svc self-test stays out of prod (#630)"
if ! grep -aq 'fs-svc: selftest' target/lichen/esp32p4/sys-fs-svc-selftest.elf; then
  echo "guard self-test failed: the bench fs-svc image does not carry its self-test" >&2
  exit 1
fi
for f in target/lichen/esp32p4/sys-fs-svc.elf target/lichen/esp32p4/kernel.slot.bin; do
  if grep -aq 'fs-svc: selftest' "$f"; then
    echo "the fs-svc self-test is in $f" >&2
    exit 1
  fi
done

step "the hostile suite is check-b's only (#623)"
# Its row text in the loaded image (the functions inline away under LTO): check-b must have it, no other image may.
hs_text='hostile.summary'
if ! grep -aq "$hs_text" target/lichen/esp32p4/kernel-check-b.bin; then
  echo "guard self-test failed: kernel-check-b.bin has no hostile row text" >&2
  exit 1
fi
for k in kernel kernel-check-a kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late kernel-display-bench \
  kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench; do
  if grep -aq "$hs_text" target/lichen/esp32p4/$k.bin; then
    echo "hostile suite in $k" >&2
    exit 1
  fi
done
echo "hostile suite: only in kernel-check-b"

step "each image wants its own L2 line (#701, 689-review-trunk L1, review-701 L7)"
# psram::L2_WANT puts exactly one of the two literals in an image: prod, the check halves and kernel-gfx-bench want
# 128 B; only kernel-gfx-bench-l2-64 wants 64 B. Differing bytes alone could be feature-hash noise.
want128='want 256 KB / 128 B lines'
want64='want 256 KB / 64 B lines'
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench kernel-sys-bench; do
  b=target/lichen/esp32p4/$k.bin
  if [ $k = kernel-gfx-bench-l2-64 ]; then have=$want64; lack=$want128; else have=$want128; lack=$want64; fi
  if ! grep -aqF "$have" "$b" || grep -aqF "$lack" "$b"; then
    echo "$k.bin: L2 line literal wrong (want '$have', never '$lack')" >&2
    exit 1
  fi
done
echo "L2 line: 128 B in prod, check-a/b, kernel-gfx-bench, kernel-c6-dev and kernel-sys-dev; 64 B only in kernel-gfx-bench-l2-64"

step "the KCOLD slot image carries the blob its own descriptor names (#793)"
for k in kernel kernel-sys-dev kernel-sys-dev-prod kernel-sys-bench kernel-sys-bench-echo kernel-kcold-bench kernel-sys-fs-bench kernel-sd-absent kernel-sd-init kernel-sd-read kernel-sd-image kernel-rng-dump kernel-wifi-bench kernel-ext-app; do
  python3 -I tools/kcold_pack.py verify-slot target/lichen/esp32p4/$k.slot.bin target/lichen/esp32p4/$k.elf
done

step "every kernel image is either load-ram or flash-only (#797, #803)"
# One list per way an image is MEANT to reach the badge, whatever its size is today (so a class never flips with a size
# change). ram_run: loaded by RAM, must end inside the bound the ROM's RAM download leaves intact (0x4FF38FC0, #792, #800):
# it carries --ram-run below and the load-ram front door (tools/v3_load_ram_check.py) must accept it. flash_only: it starts
# services, needs its slot, bundle or KCOLD blob, or is the prod/deploy image; it is flashed or slot-booted (the stage
# copies it, so the whole LOAD window holds), carries --prod and no --ram-run. Every kernel image built is in exactly one
# list: a new or moved profile cannot silently lose its classification, and a list entry that is no longer built is an
# error too. That the front door REFUSES a flash-only image is not asserted here: it refuses by size, and a marker in the
# image for it is the follow-up #806 (prod is refused by test, v3_load_ram_test.py).
ram_run=(kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-compositor-bench)
flash_only=(kernel kernel-c6-dev kernel-c6-link-bench kernel-sys-fs-bench kernel-crash-test kernel-crash-test-late kernel-sys-bench kernel-sys-bench-echo kernel-sys-dev kernel-sys-dev-prod kernel-kcold-bench kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-sd-absent kernel-sd-init kernel-sd-read kernel-sd-image kernel-rng-dump kernel-wifi-bench kernel-ext-app)
in_list() { local k=$1; shift; local x; for x in "$@"; do [ "$x" = "$k" ] && return 0; done; return 1; }
# kernel-kcold-bench.flash.elf is an intermediate (the ELF without its cold section, #793), not an image
mapfile -t built < <(ls target/lichen/esp32p4/kernel*.elf | grep -v '\.flash\.elf$' | sed 's|.*/||; s|\.elf$||')
[ ${#built[@]} -ge 17 ] || { echo "guard self-test failed: only ${#built[@]} kernel images found" >&2; exit 1; }
class_bad=0
for k in "${built[@]}"; do
  n=0
  in_list "$k" "${ram_run[@]}" && n=$((n + 1))
  in_list "$k" "${flash_only[@]}" && n=$((n + 1))
  [ $n -eq 1 ] || { echo "$k is in $n of the ram_run and flash_only lists (want exactly one)" >&2; class_bad=1; }
done
for k in "${ram_run[@]}" "${flash_only[@]}"; do
  in_list "$k" "${built[@]}" || { echo "$k is classified but not built" >&2; class_bad=1; }
done
for k in "${ram_run[@]}"; do
  python3 -I tools/v3_load_ram_check.py target/lichen/esp32p4/$k.bin >/dev/null 2>&1 || { echo "ram_run image $k is refused by the load-ram front door" >&2; class_bad=1; }
done
# every mismatch is reported before the gate stops, so one run shows the whole picture
[ $class_bad -eq 0 ] || exit 1
# #827: the c6 bench images are loaded over the ROM download in practice; growth past the intact bound broke ram_run twice
# (#787, #818), so they keep 1 KiB below it.
for k in kernel-c6-dev kernel-c6-link-bench; do
  python3 -I tools/v3_load_ram_check.py target/lichen/esp32p4/$k.bin --min-headroom 1024 || { echo "$k lost its 1 KiB load-ram headroom (#827)" >&2; exit 1; }
done
echo "image classes: ${#ram_run[@]} load-ram, ${#flash_only[@]} flash-only, each built image in exactly one; the front door accepts every load-ram image"

step "image check (RAM-only, inside the limits), both profiles"
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test kernel-crash-test-late kernel-display-bench \
  kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-compositor-bench kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench kernel-sys-bench kernel-sys-bench-echo kernel-sys-fs-bench kernel-sd-absent kernel-sd-init kernel-sd-read kernel-sd-image kernel-rng-dump kernel-wifi-bench kernel-ext-app; do
  limit=()
  # The health-bench, crash-test, display-bench and gfx-bench images are prod plus a bench hook: the same prod check.
  # Prod images link nothing into the L2MEM app slots (#662b): --prod fails one that does.
  if [ $k = kernel ] || [ $k = kernel-health-bench ] || [ $k = kernel-crash-test ] || [ $k = kernel-crash-test-late ] || [ $k = kernel-display-bench ] ||
    [ $k = kernel-gfx-bench ] || [ $k = kernel-gfx-bench-l2-64 ] || [ $k = kernel-c6-dev ] || [ $k = kernel-compositor-bench ] ||
    [ $k = kernel-sys-dev ] || [ $k = kernel-sys-dev-prod ] || [ $k = kernel-c6-link-bench ] || [ $k = kernel-sys-bench ] || [ $k = kernel-sys-bench-echo ] || [ $k = kernel-kcold-bench ] || [ $k = kernel-sys-fs-bench ] || [[ $k == kernel-sd-* ]] || [ $k = kernel-rng-dump ] || [ $k = kernel-wifi-bench ] || [ $k = kernel-ext-app ]; then limit=(--prod); fi
  # a slot-boot profile carries its cold code in the slot blob, not in the image (#793); it is slot-booted, so no --ram-run
  # #852: every flash-only image is one (check_image fails a flash-only image past the RAM bound without it)
  case $k in kernel | kernel-c6-dev | kernel-c6-link-bench | kernel-sys-dev | kernel-sys-dev-prod | kernel-sys-bench | kernel-sys-bench-echo | kernel-kcold-bench | kernel-sys-fs-bench | kernel-sd-absent | kernel-sd-init | kernel-sd-read | kernel-sd-image | kernel-rng-dump | kernel-wifi-bench | kernel-ext-app | kernel-crash-test | kernel-crash-test-late | kernel-display-bench | kernel-gfx-bench | kernel-gfx-bench-l2-64) limit+=(--kcold) ;; esac
  # Every image the bench loads by RAM must end inside the bound the ROM's RAM download leaves intact (#792, #800). The rest
  # (display/gfx-bench, sys-dev/-bench) are flashed or slot-booted; v3_load_ram_check.py refuses them
  # at the front door (tools/tests/v3_load_ram_test.py), so they carry no --ram-run. c6-dev and c6-link-bench (#794) ended under the bound until #631; with the cold system service (#842) they are slot-booted like sys-dev (kcold, flash-only). crash-test(-late) are prod plus a crash hook and grow with prod; crash-test-late crossed the bound by 0x40 with #787 step 5, so both are flash-only since then (slot-booted for the #681 drills). kernel (prod) is slot-booted since #803: its table names the gfx service, which keeps the service start path (+2.9 KB) and ends it 0x808 past the bound, 0x4FF397C8; services only run from a slot, the stage copies it, so it carries --prod only and the front door refuses it as a RAM image (v3_load_ram_test.py). KCOLD (#793) may bring it back under the bound; --ram-run is then a convenience. #852: crash-test(-late), display-bench and gfx-bench are kcold slot images too; every flash-only image is (check_image fails one past the RAM bound without --kcold). c6-dev and c6-link-bench keep the 1 KiB load-ram margin below (#827) though they are slot-booted.
  in_list "$k" "${ram_run[@]}" && limit+=(--ram-run)
  # a slot-booted or flashed image is held to the #740 window, not to the load-ram bound (#777, #630)
  in_list "$k" "${flash_only[@]}" && limit+=(--flash-only)
  python3 -I tools/check_image.py "${limit[@]}" target/lichen/esp32p4/$k.elf target/lichen/esp32p4/$k.bin
  # The kernel uses psram::map since #621: its cache sync must stay in internal RAM too.
  python3 -I tools/check_image.py --ram-text target/lichen/esp32p4/$k.elf
done
python3 -I tools/check_image.py --core-apps-only target/lichen/esp32p4/{kernel,kernel-crash-test,kernel-crash-test-late,kernel-display-bench,kernel-c6-dev,kernel-sys-dev,kernel-sys-bench,kernel-sys-fs-bench,kernel-kcold-bench}.elf # #711: no test app in the flash images
step "update trust: no dev update key outside sys-dev images, one version record equal to IMAGE_VERSION (#866, #886)"
python3 -I tools/check_update_images.py
rc=0; python3 -I tools/check_image.py --core-apps-only target/lichen/esp32p4/kernel-health-bench.elf >/dev/null || rc=$?
[ $rc -eq 1 ] || { echo "core-apps rule self-test failed: kernel-health-bench.elf carries test apps and must exit 1 (got $rc)" >&2; exit 1; }
python3 -I tools/check_image.py --ram-text target/probe-psram/$TARGET/release/lichen-probe-psram

# rev-624d H1: every image's kernel paths within their stacks (ELF frames; link-esp32p4.ld: 16 KB core 0, 8 KB core 1;
# link-qemu-virt.ld: 16 KB). A trap handler runs below the frames that entered U mode, so it is added to its hart's
# entry. A whole Kernel built on core 0's stack once overran it. A check build's other vector (trap_entry, m_trap) runs
# on a 4 KB trap stack of its own per hart (link-esp32p4.ld _trap_stack_top / _trap_stack1_top): its own spec, required
# in the check images (a renamed vector must fail, rev-628d L1); the prod-like images have no trap_entry (#731).
step "stack depth per image"
for img in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test \
  kernel-crash-test-late kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-compositor-bench kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench kernel-sys-bench kernel-sys-bench-echo kernel-sys-fs-bench kernel-sd-absent kernel-sd-init kernel-sd-read kernel-sd-image kernel-rng-dump kernel-wifi-bench kernel-ext-app; do
  case $img in kernel-check-a | kernel-check-b | kernel-check-c | kernel-probe-622) te=trap_entry=4096 ;; *) te= ;; esac
  python3 -I tools/stack_depth.py "$SYSROOT_BIN/llvm-objdump" target/lichen/esp32p4/$img.elf \
    kmain+trap_handler=16384 kmain1+trap_handler=8192 $te
done
python3 -I tools/stack_depth.py "$SYSROOT_BIN/llvm-objdump" target/kernel-qemu-virt/$TARGET/release/lichen-kernel \
  kmain+trap_handler=16384

step "QEMU harness (28 cases: #623 added the scheduler-disable CSRs, #625 the object calls and two two-party IPC cases, #626 shared memory)"
QLOG=target/qemu-run.log
set +e
timeout 60 qemu-system-riscv32 -machine virt -bios none -nographic -m 128M \
  -kernel target/kernel-qemu-virt/$TARGET/release/lichen-kernel > $QLOG 2>&1
QRC=$?
set -e
# every record opens with `[<s>.<us>] p4.0 ` (#779); the harness's own words follow it
STAMP='^(\[ *[0-9]+\.[0-9]{6}\] p4\.[01] )?'
grep -E "${STAMP}(TEST|SUMMARY)" $QLOG # the whole table, one line per case (#623)
if [ $QRC -ne 0 ] || ! grep -Eq "${STAMP}SUMMARY: 28 pass, 0 fail" $QLOG; then
  echo "QEMU harness failed (exit $QRC); full log in $QLOG" >&2
  exit 1
fi

step "size report"
for img in target/lichen/esp32p4/kernel.elf target/lichen/esp32p4/kernel-check-a.elf \
  target/lichen/esp32p4/kernel-check-b.elf target/lichen/esp32p4/kernel-check-c.elf target/lichen/esp32p4/kernel-probe-622.elf \
  target/kernel-qemu-virt/$TARGET/release/lichen-kernel; do
  echo "$img"
  "$SYSROOT_BIN/llvm-size" "$img"
done
# The load window is every image's limit (#720, #740: 0x4FF01000..0x4FF3ABD0; the ld ASSERTs and check_image enforce it)
for k in kernel kernel-check-a kernel-check-b kernel-check-c kernel-probe-622 kernel-health-bench kernel-crash-test \
  kernel-crash-test-late kernel-display-bench kernel-gfx-bench kernel-gfx-bench-l2-64 kernel-c6-dev kernel-sys-dev kernel-sys-dev-prod kernel-c6-link-bench kernel-kcold-bench; do
  echo "esp32p4 loaded image $k.bin: $(stat -c %s target/lichen/esp32p4/$k.bin) bytes (limit 0x39BD0 = 236496, #740)"
done

step "licences (MIT, Apache-2.0, Unicode-3.0, ISC or 0BSD)"
python3 -I tools/check_licences.py

step "third-party notices are current (#687)"
python3 -I tools/gen_notices.py --check

step "boot stage (#615): its own workspace and gate"
./boot/check.sh

step "C6 firmware (#735): the kernel skeleton, its own workspace and gate (after boot/: it packs with boot/pack-c6.sh)"
./c6/check.sh

step "app SDK (#627): lichen-sdk, lichen-pack and the example apps, own workspace and gate"
./sdk/check.sh

step "core apps (#635): Home on the SDK and lichen-ui, own workspace and gate"
./coreapps/check.sh

step "bench tool (#661): lichen-bench, its own workspace and gate"
./bench/check.sh

step "bench tests leave no temp files behind (#820)"
no_tmp_leaks

printf '\ncheck.sh: OK\n'
[ "$full_run" = 1 ] && [ "$#" = 0 ] && gs_write "$tree_start" "$clean_start"
true
