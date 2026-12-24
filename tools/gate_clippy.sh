#!/usr/bin/env bash
# The gate's clippy -D warnings invocations (#894), one place for check.sh and `check.sh --affected`.
#   tools/gate_clippy.sh            every line (the gate)
#   tools/gate_clippy.sh CRATE...   only the lines that lint one of these crates; other names are ignored
# Run from the repository root after the image builds: the app and service lines need the linker scripts and images that
# build.sh leaves in target/lichen (rogue-svc and echo-svc: the sys-bench profile).
set -euo pipefail
cd "$(dirname "$0")/.."
HOST=x86_64-unknown-linux-gnu
TARGET=riscv32imac-unknown-none-elf
WIFI_DUMMY=$PWD/tools/tests/wifi-gate-dummy
CL=(cargo clippy --locked -q --target-dir target/clippy)
only=" $* "
want() { [ "$only" = "  " ] || [[ $only == *" $1 "* ]]; }
cl() { # crate, further cargo and rustc arguments
  local c=$1; shift
  if want "$c"; then "${CL[@]}" -p "$c" "$@" -- -D warnings; fi
}

host=()
for c in lichen-kcore lichen-abi lichen-gfx lichen-audio lichen-ui lichen-link lichen-bt lichen-fs lichen-rng meshcore-proto lichen-net lichen-link-host; do
  if want "$c"; then host+=(-p "$c"); fi
done
[ ${#host[@]} -eq 0 ] || "${CL[@]}" "${host[@]}" --all-targets --target $HOST -- -D warnings
cl lichen-link-host --features bt-test --all-targets --target $HOST # #873
cl lichen-link --target $TARGET # no_std proof (#721)
cl lichen-bt --target $TARGET # no_std proof (#873)
cl lichen-fs --target $TARGET # no_std proof for the FAT service (#630)
cl lichen-gfx --target $TARGET
cl lichen-audio --target $TARGET # no_std proof (#874)
cl lichen-ui --target $TARGET # no_std proof (#652)
cl meshcore-proto --target $TARGET # no_std proof (#878)
cl lichen-platform-esp32p4 --target $TARGET
cl lichen-platform-esp32p4 --all-targets --target $HOST
cl lichen-platform-esp32p4 --features bench-experiments,probe-622 --target $TARGET
cl lichen-platform-esp32p4 --features bench-experiments,probe-622 --all-targets --target $HOST
cl lichen-probe-psram --target $TARGET
LICHEN_PROBE_LOW_MODE=load cl lichen-probe-low --target $TARGET
for app in heartbeat attacker; do
  LICHEN_APP_LD=$PWD/target/lichen/qemu-virt/$app.ld cl $app --target $TARGET
done
for app in worker rogue; do
  LICHEN_APP_LD=$PWD/target/lichen/esp32p4/$app.ld cl $app --target $TARGET
done
LICHEN_APP_LD=$PWD/target/lichen/esp32p4/sys-fs-svc.ld cl fs-svc --features benchfmt --target $TARGET # #840 bench provisioning
for app in echo-svc rogue-svc gfx-svc fs-svc rng-svc net-svc audio-svc; do # the #782 stand-ins, the #790 gfx service, the #630 fs service, the #773 rng service, the #770 net service and the #874 audio service, linked in the system window
  LICHEN_APP_LD=$PWD/target/lichen/esp32p4/sys-$app.ld cl $app --target $TARGET
done

want lichen-kernel || exit 0
LICHEN_APP_HEARTBEAT=$PWD/target/lichen/qemu-virt/heartbeat.bin LICHEN_APP_ATTACKER=$PWD/target/lichen/qemu-virt/attacker.bin \
  LICHEN_APP_ATTACKER2=$PWD/target/lichen/qemu-virt/attacker2.bin \
  cl lichen-kernel --target $TARGET --no-default-features --features qemu-virt
# Every esp32p4 profile (#659): prod, prod + perf, check (both halves; + perf), the two bench halves, the probe.
for f in esp32p4 esp32p4,perf esp32p4,check esp32p4,check,perf esp32p4,check-a,perf esp32p4,check-b,perf esp32p4,check-c,perf \
  esp32p4,check-a,perf,probe-622 esp32p4,health-bench esp32p4,c6-dev esp32p4,compositor-bench esp32p4,sys-dev esp32p4,kcold,blk,sys-dev esp32p4,kcold,blk,sys-dev,c6-mgr esp32p4,kcold,blk,sys-dev,c6-mgr,dev-p4up esp32p4,svc-kill esp32p4,c6-link-bench esp32p4,kcold esp32p4,kcold,blk esp32p4,kcold,blk,c6-mgr esp32p4,kcold,blk,sd-image \
  esp32p4,crash-test,kcold esp32p4,crash-test-late,kcold esp32p4,display-bench,kcold esp32p4,gfx-bench,kcold \
  esp32p4,gfx-bench-l2-64,kcold; do
  cl lichen-kernel --target $TARGET --no-default-features --features $f
done
LICHEN_WIFI_FILE=$WIFI_DUMMY cl lichen-kernel --target $TARGET --no-default-features --features esp32p4,kcold,blk,wifi-bench
LICHEN_WIFI_FILE=$WIFI_DUMMY cl lichen-kernel --target $TARGET --no-default-features --features esp32p4,kcold,blk,sys-dev,c6-mgr,wifi-bench,dev-c6up,dev-wifi,dev-pkgapp,dev-clock # #909, #944
LICHEN_WIFI_FILE=$WIFI_DUMMY cl lichen-kernel --target $TARGET --no-default-features --features esp32p4,kcold,blk,sys-dev,c6-mgr,wifi-bench,dev-c6up,dev-wifi,dev-bt,dev-screen # #873
