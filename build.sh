#!/usr/bin/env bash
# Build the v3 kernel.
#   ./build.sh qemu-virt [run]   the #607 isolation harness: apps first (each linked for its slot), then the kernel
#   ./build.sh esp32p4 [prod|check]
#                                RAM-only images for load-ram, both profiles unless one is named (#659):
#                                prod  target/lichen/esp32p4/kernel.bin (+ .elf): the persistent kernel, 8 workers +
#                                      rogue(PING) from PSRAM (#659 W2 A: each linked for its own place, `papp`)
#                                      A slot-boot profile (#793): its cold kernel code is linked into KCOLD (PSRAM), not into
#                                      the image, and dumped into the slot blob; the flashable slot image is kernel.slot.bin (the
#                                      ESP image, 0xFF up to 0x40000, the blob). Booted by load-ram it has no blob: cold calls
#                                      answer ENOTREADY.
#                                check the bring-up rows in two images, each inside the load window (#659 phase 2),
#                                      both built with `perf` and after the same preamble rows:
#                                      kernel-check-a.bin (+ .elf): the platform rows
#                                      kernel-check-b.bin (+ .elf): the process stages and the isolation harness, apps
#                                      linked for the P4 slots (#613)
#                                      kernel-check-c.bin (+ .elf): check-b's twin with the heavy lifecycle rows (#777)
#   ./build.sh esp32p4 probe-622 check-a plus the #622 APM probe rows (bench only, never release):
#                                target/lichen/esp32p4/kernel-probe-622.bin (+ .elf)
#   ./build.sh esp32p4 crash-test prod that panics 5 s after every confirm (#681 checklist step 3, bench only):
#                                target/lichen/esp32p4/kernel-crash-test.bin (+ .elf)
#   ./build.sh esp32p4 crash-test-late crash-test, but from a stored count of 2 it panics after STABLE_MS (#681):
#                                target/lichen/esp32p4/kernel-crash-test-late.bin (+ .elf)
#   ./build.sh esp32p4 gfx-bench prod plus the #689 graphics bench (bench only, never release), two images:
#                                kernel-gfx-bench.bin (prod's L2, 128 B lines, #701) and kernel-gfx-bench-l2-64.bin
#                                (the ROM's 64 B lines, for comparison). Load-ram only, never flashed: its boot-time
#                                hammer can outlast the stage's 10 s handover RWDT (review-701 L5)
#   ./build.sh esp32p4 c6-dev    prod plus the #720 C6 dev commands (a dev kernel for a slot, never the prod image):
#                                target/lichen/esp32p4/kernel-c6-dev.bin (+ .elf)
#   ./build.sh esp32p4 compositor-bench prod plus the #632 compositor bench (two in-kernel clients, bench only, never
#                                release): target/lichen/esp32p4/kernel-compositor-bench.bin (+ .elf). Load-ram only
#   ./build.sh esp32p4 sys-bench prod plus the #782 stand-in system images (echo-svc, rogue-svc) in the slot bundle (bench
#                                only, never release; the prod table is empty): the kernel as kernel-sys-bench.bin (+ .elf)
#                                and the flashable slot image kernel-sys-bench.slot.bin (ESP image, padded to the bundle
#                                offset 0x40000, then the bundle; tools/sysbundle.py)
#   ./build.sh esp32p4 net-svc-elf the net system service's image alone, linked at system place 5 (#770): target/lichen/esp32p4/sys-net-svc.elf
#   ./build.sh esp32p4 c6-link-bench prod plus the #794 P4 link host end over SDIO (a dev kernel for a slot, never the prod
#                                image): target/lichen/esp32p4/kernel-c6-link-bench.bin (+ .elf)
#   ./build.sh esp32p4 ext-app   an app built outside the workspace (sdk/new-app.sh, #627) as core app 0 in a slot image (bench
#                                only, never release): target/lichen/esp32p4/kernel-ext-app.slot.bin; it prints one line and exits
#   ./build.sh esp32p4 sys-dev   prod plus the #757 settings dev commands (a dev kernel for a slot, never the prod
#                                image): target/lichen/esp32p4/kernel-sys-dev.bin (+ .elf)
#   ./build.sh esp32p4 health-clock
#                                (#764) sys-dev with the health bench's watchdog injection (dry bootstate, test apps), a
#                                slot image, bench only: target/lichen/esp32p4/kernel-health-clock.slot.bin
#   LICHEN_WIFI_FILE=<file> ./build.sh esp32p4 wifi-bench
#                                the prod bundle and kernel (C6 manager included) with the bench network's credentials
#                                (#770: `ssid=` and `psk=` lines), sent to the C6 as JOIN at every link-up. Bench only, never
#                                released. LICHEN_WIFI_OUT=<scratchpad dir> is required: the kernel's target dir and
#                                kernel-wifi-bench.{slot.bin,bin,elf,...} go there, never into target/ or the ELF archive
#                                (only the gate's tools/tests/wifi-gate-dummy builds in place). The kernel's build.rs
#                                refuses the file for any other image and this image without it
#   LICHEN_WIFI_FILE=<file> LICHEN_WIFI_OUT=<dir> ./build.sh esp32p4 sys-dev-net
#   (add LICHEN_NET_V6_ONLY=1 for an IPv6-only image: the net service takes no DHCPv4 and holds no v4 address; this image only)
#                                (#909) the same credentials built into the sys-dev-prod bundle with the dev console: fs, pkg,
#                                key, setting, power, c6up, wifi and screen words (no p4up and no `pkg app` words, no `wifi join` argument: the
#                                credentials are the image's own, never printed). The image that runs nettool (docs/sdk.md).
#                                Output and archive rules as wifi-bench: kernel-sys-dev-net.* in LICHEN_WIFI_OUT only
#   ./build.sh esp32p4 sys-dev-net-dummy     (or: sys-dev-net-v6only-dummy)
#                                the same image with the gate's dummy credentials: one plain word, so that yard can queue it
#                                (`tools/managed.sh image-esp32p4 sys-dev-net-dummy`, #865). `tools/wifi_image.py` makes the bench's
#                                image from it, with the real network, in a moment and without a build (#770). v6only: as with
#                                LICHEN_NET_V6_ONLY=1
#   LICHEN_WIFI_FILE=<file> LICHEN_WIFI_OUT=<dir> ./build.sh esp32p4 sys-dev-bt     (or: ./build.sh esp32p4 sys-dev-bt-dummy)
#                                (#873) sys-dev-net with the `bt` words (the C6's Bluetooth controller; needs its `ble` build)
#                                instead of fs, pkg and setting; key, power, c6up, wifi and screen stay. A test aid until the
#                                Bluetooth host runs as a process of its own; the image goes then
#   ./build.sh esp32p4 sys-dev-prod
#                                (#844, #909) the prod bundle with the dev console: fs, pkg, key, setting, power and the
#                                p4up update words (update-usb/-sd rows) and screen. The c6up and wifi words are in sys-dev-net, the `time` words in sys-dev (#944).
#                                No image has room for `pkg app info|remove|forget` (feature dev-pkgapp, 3.4 KB of KCOLD): the Apps page
#                                removes an app, `fs rm /apps/<id>/app.rec` clears the record it leaves
# The banner's build id is the git sha, "-dirty" when the repository has uncommitted changes (the whole repo since the #776 lift to the root; it was v3/ only): rebuild after every commit or rebase.
set -euo pipefail
cd "$(dirname "$0")"
# set by this script for one image at a time: whatever the caller's shell has under these names reaches no kernel
KERNEL_RUSTFLAGS='' KERNEL_CARGO_CFG='' KERNEL_TARGET_DIR=''
# #865: a word instead of a variable, because yard passes a task none. Whatever network the caller had set, only the dummy is used.
case ${2:-} in sys-dev-net-dummy | sys-dev-net-v6only-dummy | sys-dev-bt-dummy)
  unset LICHEN_NET_V6_ONLY
  case $2 in *-v6only-dummy) export LICHEN_NET_V6_ONLY=1; set -- "$1" "${2/-v6only/}" "${@:3}" ;; esac
  set -- "$1" "${2%-dummy}" "${@:3}"
  export LICHEN_WIFI_FILE=$PWD/tools/tests/wifi-gate-dummy
  # the gate's own manifest, unless the caller names one: without any this image is smaller than the one the gate judges
  export LICHEN_C6_MANIFEST=${LICHEN_C6_MANIFEST:-$PWD/tools/tests/c6-gate-manifest}
  unset LICHEN_WIFI_OUT ;;
esac
# #770: the IPv6-only bench build is the dev network image's alone; a variable left in the shell never reaches prod
[ -z "${LICHEN_NET_V6_ONLY:-}" ] || [ "${2:-}" = sys-dev-net ] ||
  { echo "LICHEN_NET_V6_ONLY is only for the sys-dev-net image" >&2; exit 2; }
# #863: the Home bench variant is for the two bench images that carry Home, never prod or the gate's other images
case ${2:-} in sys-dev-prod | sys-dev-net) ;; *)
  [ -z "${LICHEN_HOME_REDRAW_LOG:-}" ] ||
    { echo "LICHEN_HOME_REDRAW_LOG is only for the sys-dev-prod and sys-dev-net images" >&2; exit 2; } ;;
esac
# #887: one heavy build at a time on the host, after a disk and memory preflight; a build under check.sh passes
. tools/heavy-lock.sh
heavy_guard "build.sh $*"
# #853, #887: target dirs are on disk; a RAM link (opt-in, LICHEN_RAM_TARGET=1) is repaired once per outermost run
if [ -z "${LICHEN_RAM_GUARDED:-}" ]; then tools/ram-target.sh --guard .; export LICHEN_RAM_GUARDED=1; fi
PLAT=${1:-qemu-virt}
TARGET=riscv32imac-unknown-none-elf
OUT=target/lichen/$PLAT
OBJCOPY=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-objcopy
mkdir -p "$OUT"
. tools/archive-elf.sh
LICHEN_BUILD_ID=$(lichen_build_id)
export LICHEN_BUILD_ID
case $PLAT in
  qemu-virt) TEXT0=$((0x80400000)); DATA0=$((0x80800000)); LEN=$((0x10000)) ;;
  # The app slots of kcore/src/slots.rs (SLOT_TEXT, SLOT_DATA, SLOT_LEN): NOLOAD L2MEM above the kernel (#613).
  esp32p4) TEXT0=$((0x4FF60000)); DATA0=$((0x4FF70000)); LEN=$((0x8000)) ;;
  *) echo "unknown platform $PLAT" >&2; exit 2 ;;
esac
# The L2MEM / qemu-virt app slots: text and data windows of SLOTS * LEN each. Two on the P4; qemu-virt has a third for
# the #625 two-party IPC case (a second attacker as the peer).
SLOTS=2
[ "$PLAT" = qemu-virt ] && SLOTS=3
# The PSRAM link places (#659 W2 A, moved by #748): place i's text at PTEXT0 + i * PSTRIDE and data at
# PDATA0 + i * PSTRIDE, PLEN each, inside the windows PTEXT0..PTEND and PDATA0..PDEND. The same numbers as kcore palloc
# EXEC_LINK / DATA_LINK / LINK_STRIDE / LINK_REGION / LINK_PLACES over CACHED_BASE (kcore life::link_slot; its test
# the_link_places_are_the_ones_build_sh_links pins them). DATA_LINK ends with its last place, so PDEND is not
# PDATA0 + PLACES * PSTRIDE.
PTEXT0=$((0x48300000)); PDATA0=$((0x48600000)); PSTRIDE=$((0x20000)); PLEN=$((0x10000)); PLACES=16
PTEND=$((0x48500000)); PDEND=$((0x487F0000))
# The ABI version every image header carries (#624 decision 1): taken from lichen-abi, never written by hand.
ABI=$(sed -n 's/^pub const ABI_VERSION: u32 = \([0-9][0-9]*\);$/\1/p' abi/src/lib.rs)
[ -n "$ABI" ] || { echo "ABI_VERSION not found in abi/src/lib.rs" >&2; exit 2; }
# A generated file that cargo watches (rerun-if-changed / LICHEN_* env paths) keeps its mtime when its content is the same,
# so an unchanged rebuild recompiles nothing (#808). keep_same <dst> <tmp>: move tmp over dst only when it differs.
. tools/app_ld_flags.sh
keep_same() { if cmp -s "$2" "$1"; then rm -f "$2"; else mv -f "$2" "$1"; fi; }
# stable <dst> <cmd...>: run cmd with a temporary output path as its last argument, then keep_same.
# The temporary name is this process's own: the gate builds several profiles side by side (#865).
stable() { local dst=$1; shift; pool_end; "$@" "$dst.new.$$" && keep_same "$dst" "$dst.new.$$"; }
# `./build.sh esp32p4 links` builds every image that more than one profile embeds; `./build.sh esp32p4 <profile> --linked`
# then takes those as they are (#865). The gate links them once and builds its profiles side by side, instead of checking
# some 25 links again for every profile. An argument, not a variable: nobody's environment can leave a stale link in.
LINKED=; [ "${3:-}" = --linked ] && LINKED=1
[ $# -le 2 ] || [ -n "$LINKED" ] || { echo "unknown argument $3" >&2; exit 2; }
linked() { # output file: 0 when this run takes it as it is
  [ -n "$LINKED" ] || return 1
  [ -s "$1" ] || { echo "--linked: $1 is missing, run ./build.sh $PLAT links first" >&2; exit 1; }
}
# Every link has a target directory of its own, so they run side by side.
. tools/pool.sh
link() { linked "$OUT/$2.bin" || pool link_one "$@"; }
link_one() { # crate output text data len text-window-start text-window-end data-window-start data-window-end
  local ld=$PWD/$OUT/$2.ld
  # app.ld.in asserts the regions lie inside their windows; the build fails at link time otherwise.
  sed -e "s/@TEXT@/$(printf 0x%x "$3")/" -e "s/@DATA@/$(printf 0x%x "$4")/" -e "s/@LEN@/$(printf 0x%x "$5")/" \
      -e "s/@TWIN0@/$(printf 0x%x "$6")/" -e "s/@TWIN1@/$(printf 0x%x "$7")/" \
      -e "s/@DWIN0@/$(printf 0x%x "$8")/" -e "s/@DWIN1@/$(printf 0x%x "$9")/" -e "s/@ABI@/$ABI/" apps/app.ld.in > "$ld.new"; keep_same "$ld" "$ld.new"
  RUSTFLAGS=$WORDS LICHEN_APP_LD=$ld cargo build --locked -q --release -p "$1" --target $TARGET --target-dir "target/app-$2-$PLAT"
  "$OBJCOPY" -O binary "target/app-$2-$PLAT/$TARGET/release/$1" "$OUT/$2.bin"
  # The loader refuses an image whose header end differs from its length (an app with no rodata or data once ended on
  # a 2-byte boundary, #618): fail here, not at load.
  local end want=$(($3 + $(stat -c %s "$OUT/$2.bin")))
  end=$(od -An -t u4 -j16 -N4 "$OUT/$2.bin" | tr -d ' ')
  [ "$end" = "$want" ] || { echo "app $2: header image end $end != slot text + length $want" >&2; exit 1; }
  echo "app $2: $(stat -c %s "$OUT/$2.bin") bytes"
}
app() { # name slot [output name: a second link of one crate for another slot, #618]
  [ "$2" -lt $SLOTS ] || { echo "app $1: no slot $2" >&2; exit 1; }
  link "$1" "${3:-$1}" $((TEXT0 + $2 * LEN)) $((DATA0 + $2 * LEN)) $LEN \
    $TEXT0 $((TEXT0 + SLOTS * LEN)) $DATA0 $((DATA0 + SLOTS * LEN))
}
# The PSRAM groups (#749, #741 O3 O4, kcore life::link_group): 2^k places from a place divisible by 2^k, k <= GMAX,
# PLEN << k each for text and data; groups of more than one place start at GFIRST or above.
GFIRST=8; GMAX=3
declare -A PLACED=()
# The images that exist only for check rows: a test overlay (papp_overlay) may share their places, no other image's.
TEST_PAPPS=" rogue attacker "
pgroup() { # name place k: the group rules of kcore life::link_group
  [ "$2" -lt $PLACES ] || { echo "papp $1: no place $2 (there are $PLACES)" >&2; exit 1; }
  [ "$3" -le $GMAX ] || { echo "papp $1: group of 2^$3 places is over the largest, 2^$GMAX" >&2; exit 1; }
  [ $(($2 % (1 << $3))) -eq 0 ] || { echo "papp $1: a group of 2^$3 places cannot start at place $2" >&2; exit 1; }
  [ "$3" -eq 0 ] || [ "$2" -ge $GFIRST ] || { echo "papp $1: groups start at place $GFIRST or above" >&2; exit 1; }
}
plink() { # name output place k
  link "$1" "$2" $((PTEXT0 + $3 * PSTRIDE)) $((PDATA0 + $3 * PSTRIDE)) $((PLEN << $4)) $PTEXT0 $PTEND $PDATA0 $PDEND
}
papp() { # name place [k]: the crate linked for the group of 2^k PSRAM places at place n, output placeN
  local k=${3:-0} j
  pgroup "$1" "$2" "$k"
  # One link per place: two images at one place would overlap (no relocation, one live instance per image).
  for ((j = $2; j < $2 + (1 << k); j++)); do
    [ -z "${PLACED[$j]:-}" ] || { echo "papp $1: place $j is ${PLACED[$j]}'s already" >&2; exit 1; }
    PLACED[$j]=$1
  done
  plink "$1" "place$2" "$2" "$k"
}
papp_overlay() { # name place k output: a check-row image over places only test images (TEST_PAPPS) hold
  local j
  pgroup "$1" "$2" "$3"
  # The kernel's book never runs it with an image of a place it shares (life::Book::begin_group); a real app is never
  # overlaid, so the build refuses a place held by anything but a test image (rev-749 L4).
  for ((j = $2; j < $2 + (1 << $3); j++)); do
    [ -z "${PLACED[$j]:-}" ] || [[ "$TEST_PAPPS" == *" ${PLACED[$j]} "* ]] ||
      { echo "papp_overlay $1: place $j is ${PLACED[$j]}'s, not a test image's" >&2; exit 1; }
  done
  # The overlay claims its places too (rev-749 L5), as a test image: a later real papp over any of them fails the
  # build, another overlay may still share them.
  TEST_PAPPS+="$4 "
  for ((j = $2; j < $2 + (1 << $3); j++)); do PLACED[$j]=$4; done
  plink "$1" "$4" "$2" "$3"
}
# The system places (#782, #789, ADR-001 Q2 amended, #960): six places of a text and a data size class each, over CACHED_BASE;
# tools/sysbundle.py holds the numbers (pinned to kcore palloc.rs SYS_TABLE by tools/test_sysbundle.py) and `place N`
# prints text, data, text length and data length. The linker script is generated per place: the window asserts are the
# place's own regions, the header's place-len word is its text length. The output is the ELF, symbols and debug info stripped (the staged file is capped at 384 KiB, the symbol table alone was 550 KB);
# .lichen.manifest (non-alloc) stays in it. Every region is GUARD clear of every other, and each process's PMP view holds
# its own place only.
# The loader's stack reserve at the top of a data region (kcore image.rs STACK_RESERVE), taken from the source.
STACK=$(sed -n 's/^pub const STACK_RESERVE: usize = \([0-9][0-9]*\);$/\1/p' kcore/src/image.rs)
[ -n "$STACK" ] || { echo "STACK_RESERVE not found in kcore/src/image.rs" >&2; exit 2; }
SIMAGES=$(python3 -I tools/sysbundle.py places)
CORE_PLACES=$(python3 -I tools/sysbundle.py coreplaces)
# The system images more than one profile embeds: one definition each, for the profiles and for `links` alike, so what
# `--linked` takes is always what the profile would have linked itself.
# The prod bundle's images are what its spec names (#962): every image that packs apps/sys-prod.json links these.
PROD_SYS=$(python3 -I tools/sysbundle.py names apps/sys-prod.json)
SHARED_SYS="$PROD_SYS echo-svc rogue-svc"
shared() { # names out of SHARED_SYS: what is in $OUT/sys-<name>.elf
  local n
  for n in "$@"; do
    linked "$OUT/sys-$n.elf" && continue
    case $n in
      gfx-svc) slink gfx-svc 1 ;; # #790: the display service (64 KiB text, 32 KiB data)
      fs-svc) slink fs-svc 0 ;; # #630: the filesystem service, the one that needs a 256 KiB text place (S0)
      rng-svc) slink rng-svc 2 ;; # #773: random bytes for apps; the kernel's entropy source is read only by this process (32 KiB text, 8 KiB data)
      net-svc) slink net-svc 5 ;; # #770: sockets and DNS for apps over the C6's Ethernet channel (128 KiB text, 8 KiB data, a 128 KiB heap block)
      audio-svc) slink audio-svc 3 ;; # #874: sound for the app in front (16 KiB text, 8 KiB data, a 64 KiB heap block)
      echo-svc) slink echo-svc 3 ;; # 16 KiB text, 8 KiB data (#789: the small classes get linked in the gate)
      rogue-svc) slink rogue-svc 4 ;;
      lichen-home-app) PLACECMD=coreplace slink lichen-home-app 0 home ;; # #787: Home, the core app that GOOD also waits for (core app place 0, #814)
      lichen-settings-app) PLACECMD=coreplace slink lichen-settings-app 1 settings ;; # #822: Settings (core app place 1, procman::CORE_APPS order)
      lichen-status-app) PLACECMD=coreplace slink lichen-status-app 2 status ;; # #822: Status (core app place 2)
      # core app place 2 is shared from Status on (#864, #874); the launcher runs one of them at a time
      lichen-updater-app) PLACECMD=coreplace slink lichen-updater-app 2 updater ;; # #640
      lichen-notices-app) PLACECMD=coreplace slink lichen-notices-app 2 notices ;; # #953
      lichen-logs-app) PLACECMD=coreplace slink lichen-logs-app 2 logs ;; # #863
      lichen-files-app) PLACECMD=coreplace slink lichen-files-app 2 files ;; # #863
      lichen-wifi-app) PLACECMD=coreplace slink lichen-wifi-app 2 wifi ;; # #863: Wi-Fi, moved out of Settings
      lichen-apps-app) PLACECMD=coreplace slink lichen-apps-app 2 apps ;; # #864
      *) echo "no shared system image $n" >&2; exit 1 ;;
    esac
  done
}
shared_prod() {
  # shellcheck disable=SC2086 # a word list
  shared $PROD_SYS
}
slink() { pool slink_one "$@"; } # as slink_one, next to the other links
slink_one() { # crate index [bin [name]]: the system image of crate at system place index, output sys-<name>.elf, the name defaulting to the
  # crate's (bin: a coreapps crate; SLINK_FEATURES: cargo features of an SDK-style crate, e.g. fs-svc's bench self-test, #630)
  # PLACECMD=coreplace links for the app window's core app place index instead (#814: core apps there, services in the system window)
  local n=${4:-$1}
  local bound=$SIMAGES; [ "${PLACECMD:-place}" = coreplace ] && bound=$CORE_PLACES
  [ "$2" -lt $bound ] || { echo "system image $1: no ${PLACECMD:-place} $2 (there are $bound)" >&2; exit 1; }
  local ld=$PWD/$OUT/sys-$n.ld text data tlen dlen
  read -r text data tlen dlen < <(python3 -I tools/sysbundle.py "${PLACECMD:-place}" "$2")
  sed -e "s/@TEXT@/$text/" -e "s/@DATA@/$data/" -e "s/@LEN@/$tlen/" -e "s/@DLEN@/$dlen/" -e "s/@STACK@/$STACK/" \
      -e "s/@TWIN0@/$text/" -e "s/@TWIN1@/$(printf 0x%x $((text + tlen)))/" \
      -e "s/@DWIN0@/$data/" -e "s/@DWIN1@/$(printf 0x%x $((data + dlen)))/" -e "s/@ABI@/$ABI/" apps/sys.ld.in > "$ld.new"; keep_same "$ld" "$ld.new"
  if [ -n "${SLINK_EXTDIR:-}" ]; then
    # an app built outside the workspace (#627, sdk/new-app.sh): its own directory, toolchain pin and .cargo/config.toml; only
    # the linker script is swapped for the system place's (RUSTFLAGS, as the coreapps do). The binary is $3 (the crate's name).
    (cd "$SLINK_EXTDIR" && RUSTFLAGS="$(app_ld_flags "$ld")" CARGO_TARGET_DIR="$OLDPWD/target/app-sys-$n-$PLAT" cargo build --offline -q --release)
  elif [ -n "${3:-}" ]; then
    # a crate of the coreapps workspace (#805; its binary is $3): the system place's script replaces the SDK app one
    # Apps (#864) shares the Updater's 64 KiB place with the install pages in it: its own target dir builds the drawing
    # libraries for size, so Status keeps its speed-tuned ui and gfx. Home does too since #863 (its place was
    # full), and Files since #960 (the card check's page) and Settings since #836 (the Storage page).
    # LICHEN_HOME_REDRAW_LOG=1 makes Home log "home: redraw N us (WxH)", never in a prod image. That variant reuses
    # sys-lichen-home-app.elf's name: remove it from the build's output directory before the next build without it.
    local small=() feat=()
    case $1 in lichen-apps-app | lichen-home-app | lichen-files-app | lichen-settings-app)
      small=(--config 'profile.release.package.lichen-ui.opt-level="z"' --config 'profile.release.package.lichen-gfx.opt-level="z"') ;;
    esac
    [ "$1" = lichen-home-app ] && [ -n "${LICHEN_HOME_REDRAW_LOG:-}" ] && feat=(--features redraw-log)
    RUSTFLAGS="$(app_ld_flags "$ld")" cargo build --locked -q --release --manifest-path coreapps/Cargo.toml -p "$1" --target $TARGET \
      "${small[@]}" "${feat[@]}" --target-dir "target/app-sys-$n-$PLAT"
  else
    RUSTFLAGS=$WORDS LICHEN_APP_LD=$ld cargo build --locked -q --release -p "$1" ${SLINK_FEATURES:+--features $SLINK_FEATURES} \
      --target $TARGET \
      --target-dir "target/app-sys-$n-$PLAT"
  fi
  "$OBJCOPY" --strip-all --keep-section=.lichen.manifest "target/app-sys-$n-$PLAT/$TARGET/release/${3:-$1}" "$OUT/sys-$n.elf"
  echo "system image $n (${PLACECMD:-place} $2: text $tlen, data $dlen): $(stat -c %s "$OUT/sys-$n.elf") bytes"
  python3 -I tools/sysbundle.py room "$OUT/sys-$n.elf"
}
if [ "$PLAT" = qemu-virt ]; then
  app heartbeat 0
  app attacker 1
  app attacker 2 attacker2
  pool_end
  LICHEN_APP_HEARTBEAT=$PWD/$OUT/heartbeat.bin LICHEN_APP_ATTACKER=$PWD/$OUT/attacker.bin \
  LICHEN_APP_ATTACKER2=$PWD/$OUT/attacker2.bin RUSTFLAGS=$WORDS \
    cargo build --locked -q --release -p lichen-kernel --target $TARGET --no-default-features --features qemu-virt \
      --target-dir target/kernel-qemu-virt
  KELF=target/kernel-qemu-virt/$TARGET/release/lichen-kernel
  echo "kernel: $KELF"
  if [ "${2:-}" = run ]; then
    timeout 60 qemu-system-riscv32 -machine virt -bios none -nographic -m 128M -kernel "$KELF"
  fi
else
  ESPTOOL=${ESPTOOL:-$(ls ~/.espressif/python_env/idf6.1_py3.*_env/bin/esptool 2>/dev/null | head -1)}
  [ -x "$ESPTOOL" ] || { echo "esptool not found: set ESPTOOL" >&2; exit 2; }
  app heartbeat 0
  app attacker 1
  # The #618 process-stage apps: separate crates, linked on their own, loaded into slots 0 and 1 by core 0.
  app worker 0
  app rogue 1
  app rogue 0 rogue0 # the same crate for slot 0: the ICache case loads it over what ran there
  # The PSRAM apps (#659 W2 A): prod's residents and the check-b lifecycle stage's, one link per place.
  for n in 0 1 2 3 4 5 6 7; do papp worker $n; done
  papp rogue 8
  # The #623 hostile app: the attacker linked like the residents, for PSRAM place 9 (check-b embeds it, prod never).
  papp attacker 9
  # The #749 group row's app (check-b): the rogue linked for the group of 8 places at place 8, a named second link over
  # the rogue's and the attacker's places.
  papp_overlay rogue 8 3 group8
  papps=("LICHEN_PAPP_G8=$PWD/$OUT/group8.bin")
  for n in 0 1 2 3 4 5 6 7 8 9; do papps+=("LICHEN_PAPP_$n=$PWD/$OUT/place$n.bin"); done
  # The kernel embeds the system image table (#782, kcore sysimg). Prod's slot kernel has the gfx service alone (#803, apps/sys-prod.json,
  # `prod_image` below); every other profile's is EMPTY (no images, no bundle) except the sys-bench ones, which name the
  # stand-ins. Images are built before the kernel.
  SYSTABLE=$PWD/$OUT/sysimg-empty.bin
  stable "$SYSTABLE" python3 -I tools/sysbundle.py empty
  # The kernel hashes system images (#782): the compact soft SHA-256, about a quarter of the default's code size (the
  # stage uses the same cfg, boot/.cargo/config.toml). That cfg reaches only the kernel build, never the apps.
  # The two c6 bench kernels are RAM images and sit at the load-ram bound (#827): their cold or non-timing code (the
  # boot-time display text and shapes, platform init, the SHA-256 of the image table) is built for size. c6-link-bench
  # measures the SDIO link's throughput (#794), so there the link crates and the platform crate (sdmmc) stay at s. The dev images with the prod bundle size some crates too (sys_dev_prod,
  # sys_dev_net below). The kernel crate is built for size in every image (the root Cargo.toml, #976).
  zsize() { local p; for p in "$@"; do printf -- '--config profile.release.package.%s.opt-level="z" ' "$p"; done; }
  # LICHEN_C6_MANIFEST (#734): the 64-byte file of `lichen-bench c6img manifest` for the C6 images this kernel's slot goes
  # with; kernel/build.rs embeds it. Unset: the kernel carries none. It reaches cargo through the environment.
  kernel() { # profile features output-name [kcold: a slot-boot profile whose .text.kcold is dumped into the slot blob, #793]
    pool_end
    LICHEN_SYSIMG_TABLE=$SYSTABLE LICHEN_APP_HEARTBEAT=$PWD/$OUT/heartbeat.bin LICHEN_APP_ATTACKER=$PWD/$OUT/attacker.bin \
    LICHEN_APP_WORKER=$PWD/$OUT/worker.bin \
    LICHEN_APP_ROGUE=$PWD/$OUT/rogue.bin LICHEN_APP_ROGUE0=$PWD/$OUT/rogue0.bin env "${papps[@]}" \
    RUSTFLAGS="$WORDS --cfg=sha2_backend_soft=\"compact\"${KERNEL_RUSTFLAGS:+ $KERNEL_RUSTFLAGS}" \
    cargo build --locked -q --release ${KERNEL_CARGO_CFG:-} -p lichen-kernel --target $TARGET --no-default-features --features "$2" \
      --target-dir "${KERNEL_TARGET_DIR:-target/kernel-esp32p4-$1}"
    cp "${KERNEL_TARGET_DIR:-target/kernel-esp32p4-$1}/$TARGET/release/lichen-kernel" "$OUT/$3.elf"
    local img=$OUT/$3.elf
    if [ "${4:-}" = kcold ]; then
      # The cold code is not part of the ESP image: it goes into the blob at the slot's KCOLD offset (kcore kcold), bound to
      # the image by the descriptor patched into the ELF (the hash is of code linked against this very ELF). The .elf keeps
      # the cold section for symbols and checks; the image is made from a copy without it.
      rm -f "$OUT/$3.kcold.blob" "$OUT/$3.kcold.desc" # a stale blob must not pass the -s test below
      python3 -I tools/kcold_pack.py blob "$OUT/$3.elf" "$OUT/$3.kcold.blob" "$OUT/$3.kcold.desc"
      [ -s "$OUT/$3.kcold.blob" ] || { echo "kernel $1: the kcold profile has no cold code" >&2; exit 1; }
      python3 -I tools/kcold_pack.py patch "$OUT/$3.elf" "$OUT/$3.kcold.desc" "$OUT/$3.elf.patched"
      mv "$OUT/$3.elf.patched" "$OUT/$3.elf"
      "$OBJCOPY" --remove-section .text.kcold "$OUT/$3.elf" "$OUT/$3.flash.elf"
      img=$OUT/$3.flash.elf
    fi
    "$ESPTOOL" --chip esp32p4 elf2image --min-rev-full 0 --max-rev-full 199 -o "$OUT/$3.bin" "$img" >/dev/null
    if [ "${4:-}" = kcold ]; then
      python3 -I tools/kcold_pack.py slot "$OUT/$3.bin" "$OUT/$3.kcold.blob" "$OUT/$3.slot.bin"
      echo "slot image: $OUT/$3.slot.bin ($(stat -c %s "$OUT/$3.slot.bin") bytes, blob at 0x40000)"
    fi
    echo "kernel $1 $LICHEN_BUILD_ID: $OUT/$3.bin ($(stat -c %s "$OUT/$3.bin") bytes)"
    lichen_archive_elf "$OUT/$3.elf" "$3" # shared with tools/managed.sh
  }
  checks() {
    kernel check-a esp32p4,check-a,perf kernel-check-a
    kernel check-b esp32p4,check-b,perf kernel-check-b
    kernel check-c esp32p4,check-c,perf kernel-check-c
  }
  # The prod kernel and its slot image (#803, #787): the table is the gfx service and Home (apps/sys-prod.json) and the bundle follows the ESP
  # image at 0x40000 in kernel.slot.bin, which is what the stage boots. A non-empty table keeps the whole service start path
  # (+2.9 KB, the optimizer drops it for an empty table), so prod ends past the load-ram bound (0x4FF38FC0, #800): it is
  # slot-booted only and the load-ram front door refuses it; services only run from a slot anyway. The other profiles keep
  # the empty table. The health gate guards it (check.sh, #791). KCOLD (#793) may bring it back under the bound.
  prod_image() {
    local empty=$SYSTABLE
    shared_prod
    SYSTABLE=$PWD/$OUT/sysimg-prod.bin
    stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-prod.json "$OUT"
    kernel prod esp32p4,kcold,blk,c6-mgr kernel kcold # #734: the C6 manager (also in sys-dev-prod and wifi-bench)
    python3 -I tools/sysbundle.py pack apps/sys-prod.json "$OUT" "$OUT/kernel.bin" "$OUT/kernel.slot.bin" "$OUT/kernel.kcold.blob"
    echo "slot image: $OUT/kernel.slot.bin ($(stat -c %s "$OUT/kernel.slot.bin") bytes)"
    SYSTABLE=$empty
  }
  # Bench variants of the prod bundle and prod kernel: `prod_variant <name> <extra kernel feature>` builds kernel-<name> from the
  # same slot bundle as prod. Bench only, never released: the #831 SD fault images (the card driver faking one fault) and the
  # #773 raw entropy dump (the kernel prints raw noise-source words for SP 800-90B estimation).
  prod_variant() {
    local empty=$SYSTABLE
    shared_prod
    SYSTABLE=$PWD/$OUT/sysimg-prod.bin
    stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-prod.json "$OUT"
    kernel "$1" "esp32p4,kcold,blk,$2" "kernel-$1" kcold
    python3 -I tools/sysbundle.py pack apps/sys-prod.json "$OUT" "$OUT/kernel-$1.bin" "$OUT/kernel-$1.slot.bin" "$OUT/kernel-$1.kcold.blob"
    echo "slot image: $OUT/kernel-$1.slot.bin ($(stat -c %s "$OUT/kernel-$1.slot.bin") bytes)"
    SYSTABLE=$empty
  }
  # The #841 launch row's image (#844): the prod slot bundle (gfx, fs, rng, Home, Settings, Status) with the sys-dev console words
  # (key injection, setting, power, fs, pkg publishers, the #640 p4up update words) in the kernel. Bench only, never released: check.sh keeps the words out of prod.
  # #909: the C6 words (c6up, wifi) moved to sys-dev-net, so this image keeps KCOLD headroom (the 256 KiB blob is never grown for dev code, #898).
  sys_dev_prod() {
    local empty=$SYSTABLE
    shared_prod
    SYSTABLE=$PWD/$OUT/sysimg-prod.bin
    stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-prod.json "$OUT"
    # a bench image, never released: on top of the kernel crate (every image, #976), the display, hash, signature and kcore
    # code is built for size, so the dev words still fit LOAD (#836) and KCOLD (#864). Timings from it are not release figures.
    KERNEL_CARGO_CFG=$(zsize lichen-gfx embedded-graphics embedded-graphics-core sha2 ed25519-compact lichen-abi lichen-link-host lichen-kcore) \
      kernel sys-dev-prod esp32p4,kcold,blk,sys-dev,c6-mgr,dev-p4up,dev-screen kernel-sys-dev-prod kcold
    python3 -I tools/sysbundle.py pack apps/sys-prod.json "$OUT" "$OUT/kernel-sys-dev-prod.bin" "$OUT/kernel-sys-dev-prod.slot.bin" "$OUT/kernel-sys-dev-prod.kcold.blob"
    echo "slot image: $OUT/kernel-sys-dev-prod.slot.bin ($(stat -c %s "$OUT/kernel-sys-dev-prod.slot.bin") bytes)"
    SYSTABLE=$empty
  }
  # The #909 bench network image: sys-dev-prod's bundle with the wifi-bench credentials (build.rs: LICHEN_WIFI_FILE, refused for every
  # other image) and the console words fs, pkg, key, setting, power, c6up, wifi and screen. No `wifi join` argument exists: the
  # credentials are the image's own. Built through the `wifi-bench | sys-dev-net | sys-dev-bt` case below (LICHEN_WIFI_OUT).
  # `sys_dev_net <name> <words>`: what an image has on top of c6up and wifi; sys-dev-bt (#873) has the `bt` words.
  # The same crates built for size as in sys-dev-prod: timings from it are not release figures.
  sys_dev_net() {
    local empty=$SYSTABLE KERNEL_RUSTFLAGS=
    # The compiler moves equal pieces of functions out into resident code. Three equal ends of the cold Bluetooth library became
    # one that jumps back into cold code, which check_image.py refuses. It saved a few bytes; only pieces that save 32 are moved here.
    [ "$1" != sys-dev-bt ] || KERNEL_RUSTFLAGS="-Cllvm-args=-outliner-benefit-threshold=32"
    shared_prod
    SYSTABLE=$PWD/$OUT/sysimg-prod.bin
    stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-prod.json "$OUT"
    local small="lichen-gfx embedded-graphics embedded-graphics-core sha2 ed25519-compact lichen-abi lichen-link-host lichen-kcore"
    [ "$1" != sys-dev-bt ] || small="$small lichen-platform-esp32p4 boot-core lichen-bt bt-hci"
    # shellcheck disable=SC2086 # a word list
    KERNEL_CARGO_CFG=$(zsize $small) \
      kernel "$1" "esp32p4,kcold,blk,sys-dev,c6-mgr,wifi-bench,dev-c6up,dev-wifi,$2" "kernel-$1" kcold
    python3 -I tools/sysbundle.py pack apps/sys-prod.json "$OUT" "$OUT/kernel-$1.bin" "$OUT/kernel-$1.slot.bin" "$OUT/kernel-$1.kcold.blob"
    echo "slot image: $OUT/kernel-$1.slot.bin ($(stat -c %s "$OUT/kernel-$1.slot.bin") bytes)"
    SYSTABLE=$empty
  }
  case ${2:-both} in
    links) # everything in SHARED_SYS, as the profiles below link it, and the two tables most of them share
      # shellcheck disable=SC2086 # a word list
      shared $SHARED_SYS
      stable "$PWD/$OUT/sysimg-prod.bin" python3 -I tools/sysbundle.py table apps/sys-prod.json "$OUT" ;;
    check-a | check-b | check-c) kernel "$2" "esp32p4,$2,perf" "kernel-$2" ;;
    prod) prod_image ;;
    sys-dev-prod) sys_dev_prod ;;
    sd-absent) prod_variant sd-absent sd-fault-absent ;;
    sd-init) prod_variant sd-init sd-fault-init ;;
    sd-read) prod_variant sd-read sd-fault-read ;;
    rng-dump) prod_variant rng-dump rng-dump ;;
    wifi-bench | sys-dev-net | sys-dev-bt)
      # #770: a real network's credentials never stay in the slot's target/: with any file but the gate's dummy, the
      # kernel's target dir (its build script writes the credentials there) and the images go to LICHEN_WIFI_OUT, a
      # scratchpad the bench names. Only the gate's dummy builds in place (check.sh's guard reads it there).
      build="prod_variant wifi-bench wifi-bench"
      [ "$2" = sys-dev-net ] && build="sys_dev_net sys-dev-net dev-screen"
      [ "$2" = sys-dev-bt ] && build="sys_dev_net sys-dev-bt dev-bt,dev-screen"
      if [ "$(realpath -m -- "${LICHEN_WIFI_FILE:-/}")" != "$(realpath tools/tests/wifi-gate-dummy)" ]; then
        [ -n "${LICHEN_WIFI_OUT:-}" ] || { echo "$2: set LICHEN_WIFI_OUT to a scratchpad dir (credentials stay out of target/)" >&2; exit 2; }
        mkdir -p "$LICHEN_WIFI_OUT"
        # the images pass through $OUT: whatever step fails (cargo, kcold_pack, esptool, sysbundle) or an interrupt, the
        # subshell's trap removes every kernel-$2 file left there (review-770 L1)
        (
          trap 'rm -f -- "$OUT"/kernel-$2.*' EXIT
          trap 'exit 130' INT TERM HUP
          rm -f -- "$OUT"/kernel-$2.*
          KERNEL_TARGET_DIR=$LICHEN_WIFI_OUT/target $build
          mv -f "$OUT"/kernel-$2.* "$LICHEN_WIFI_OUT"/
        )
        echo "$2: images moved to $LICHEN_WIFI_OUT"
      else
        $build
      fi ;;
    check) checks ;;
    probe-622) kernel probe-622 esp32p4,check-a,perf,probe-622 kernel-probe-622 ;;
    health-bench) kernel health-bench esp32p4,health-bench kernel-health-bench ;;
    # #852: the flash-only bench images are slot images with their cold code in the slot blob, as prod (flash the .slot.bin)
    crash-test) kernel crash-test esp32p4,crash-test,kcold kernel-crash-test kcold ;;
    crash-test-late) kernel crash-test-late esp32p4,crash-test-late,kcold kernel-crash-test-late kcold ;;
    display-bench) kernel display-bench esp32p4,display-bench,kcold kernel-display-bench kcold ;;
    gfx-bench) kernel gfx-bench esp32p4,gfx-bench,kcold kernel-gfx-bench kcold
      kernel gfx-bench-l2-64 esp32p4,gfx-bench-l2-64,kcold kernel-gfx-bench-l2-64 kcold ;;
    c6-dev)
      KERNEL_CARGO_CFG=$(zsize lichen-gfx embedded-graphics embedded-graphics-core lichen-platform-esp32p4 sha2) \
        kernel c6-dev esp32p4,c6-dev,kcold kernel-c6-dev kcold ;;
    compositor-bench) kernel compositor-bench esp32p4,compositor-bench kernel-compositor-bench ;;
    sys-bench)
      # The svc-kill dev console is in this image (prod-profile otherwise): release prep must refuse sys-bench images (#797).
      shared echo-svc rogue-svc gfx-svc lichen-home-app
      SYSTABLE=$PWD/$OUT/sysimg-bench.bin
      stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-bench.json "$OUT"
      kernel sys-bench esp32p4,svc-kill,kcold kernel-sys-bench kcold
      python3 -I tools/sysbundle.py pack apps/sys-bench.json "$OUT" "$OUT/kernel-sys-bench.bin" "$OUT/kernel-sys-bench.slot.bin" "$OUT/kernel-sys-bench.kcold.blob"
      echo "slot image: $OUT/kernel-sys-bench.slot.bin ($(stat -c %s "$OUT/kernel-sys-bench.slot.bin") bytes)" ;;
    sys-bench-echo)
      # echo-svc alone (#791): the health window can confirm GOOD (sys-bench has the rogue, which never lets it)
      shared echo-svc
      SYSTABLE=$PWD/$OUT/sysimg-bench-echo.bin
      stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-bench-echo.json "$OUT"
      kernel sys-bench-echo esp32p4,svc-kill,kcold kernel-sys-bench-echo kcold
      python3 -I tools/sysbundle.py pack apps/sys-bench-echo.json "$OUT" "$OUT/kernel-sys-bench-echo.bin" "$OUT/kernel-sys-bench-echo.slot.bin" "$OUT/kernel-sys-bench-echo.kcold.blob"
      echo "slot image: $OUT/kernel-sys-bench-echo.slot.bin ($(stat -c %s "$OUT/kernel-sys-bench-echo.slot.bin") bytes)" ;;
    net-svc-elf)
      # The net service's system image alone (#770): S5 (128 KiB text, 8 KiB data), no kernel and no slot. It needs the kernel's frame
      # service (`svc::netlink`, not in any kernel image yet) to do anything; this profile proves it links in its place and measures it.
      shared net-svc
      pool_end ;;
    sys-fs-bench)
      # The fs service with its bench self-test alone in the slot bundle (#630): a prod kernel (the card driver and the block
      # service) whose table holds only it, so the card gets first light with no display service in the way. It writes, reads
      # and compares a file through the server, and an app connection without the system attestation is refused. Never release.
      SLINK_FEATURES=selftest slink fs-svc 0 "" fs-svc-selftest
      SYSTABLE=$PWD/$OUT/sysimg-fs-bench.bin
      stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-fs-bench.json "$OUT"
      kernel sys-fs-bench esp32p4,kcold,blk kernel-sys-fs-bench kcold
      python3 -I tools/sysbundle.py pack apps/sys-fs-bench.json "$OUT" "$OUT/kernel-sys-fs-bench.bin" "$OUT/kernel-sys-fs-bench.slot.bin" "$OUT/kernel-sys-fs-bench.kcold.blob"
      echo "slot image: $OUT/kernel-sys-fs-bench.slot.bin ($(stat -c %s "$OUT/kernel-sys-fs-bench.slot.bin") bytes)" ;;
    sd-image)
      # The #840 bench image: the card is a zeroed RAM disk in PSRAM (no card driver runs, nothing touches the owner's card) and
      # fs-svc, built with its benchfmt feature, provisions it with the hybrid layout, then times a 256-sector read through the
      # block service and the first idle step. A prod kernel otherwise, the fs service alone in the table. Never release.
      SLINK_FEATURES=benchfmt slink fs-svc 0 "" fs-svc-benchfmt
      SYSTABLE=$PWD/$OUT/sysimg-sd-image.bin
      stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/sys-fs-image.json "$OUT"
      kernel sd-image esp32p4,kcold,blk,sd-image kernel-sd-image kcold
      python3 -I tools/sysbundle.py pack apps/sys-fs-image.json "$OUT" "$OUT/kernel-sd-image.bin" "$OUT/kernel-sd-image.slot.bin" "$OUT/kernel-sd-image.kcold.blob"
      echo "slot image: $OUT/kernel-sd-image.slot.bin ($(stat -c %s "$OUT/kernel-sd-image.slot.bin") bytes)" ;;
    ext-app)
      # An app built OUTSIDE the workspace (#627): sdk/new-app.sh writes it into a temp directory, it is linked for core app
      # place 0 (the table's first core app: sysbundle ties the n-th entry to place n, #814) and carried in a slot bundle on the kcold-bench
      # kernel (no kernel source differs, only the embedded table). It prints one line and exits. Bench only, never release.
      ext=$(mktemp -d)
      sdk/new-app.sh "$ext/extapp" extapp >/dev/null
      SLINK_EXTDIR="$ext/extapp" PLACECMD=coreplace slink extapp 0 extapp
      pool_end
      rm -rf -- "$ext"
      SYSTABLE=$PWD/$OUT/sysimg-ext-app.bin
      stable "$SYSTABLE" python3 -I tools/sysbundle.py table apps/ext-app.json "$OUT"
      kernel ext-app esp32p4,kcold kernel-ext-app kcold
      python3 -I tools/sysbundle.py pack apps/ext-app.json "$OUT" "$OUT/kernel-ext-app.bin" "$OUT/kernel-ext-app.slot.bin" "$OUT/kernel-ext-app.kcold.blob"
      echo "slot image: $OUT/kernel-ext-app.slot.bin ($(stat -c %s "$OUT/kernel-ext-app.slot.bin") bytes)" ;;
    sys-home)
      # Home as the core-app image for core app place 0 (#805, #814): the image and its table only, no kernel; the gate packs it
      shared lichen-home-app
      pool_end
      python3 -I tools/sysbundle.py table apps/sys-home.json "$OUT" "$OUT/sysimg-home.bin" ;;
    c6-link-bench)
      KERNEL_CARGO_CFG=$(zsize lichen-gfx embedded-graphics embedded-graphics-core sha2) \
        kernel c6-link-bench esp32p4,c6-link-bench,kcold kernel-c6-link-bench kcold ;;
    sys-dev) kernel sys-dev esp32p4,sys-dev,kcold,dev-clock kernel-sys-dev kcold ;;
    # #764: sys-dev plus the health bench's watchdog injection (core 0 stops feeding the RWDT 20 s after ready, every
    # boot), so one slot image can arm `time lp` and read it after a watchdog reset. A USB load would clear the LP words.
    health-clock) LICHEN_HEALTH_BENCH=wdt kernel health-clock esp32p4,health-bench,sys-dev,kcold,dev-clock kernel-health-clock kcold ;;
    kcold-bench) kernel kcold-bench esp32p4,kcold kernel-kcold-bench kcold ;;
    both) prod_image; checks ;;
    *) echo "unknown profile $2 (kcold-bench, prod, sys-dev-prod, check, probe-622, health-bench, crash-test, crash-test-late, display-bench, gfx-bench, c6-dev, compositor-bench, c6-link-bench, sys-dev, health-clock, sys-bench, sys-bench-echo, sys-fs-bench, sys-home, ext-app, sd-absent, sd-init, sd-read, rng-dump, wifi-bench or sys-dev-net)" >&2; exit 2 ;;
  esac
fi
