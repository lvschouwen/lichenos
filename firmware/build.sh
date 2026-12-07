#!/usr/bin/env bash
# Builds Lichen: ./firmware/build.sh build (any idf.py arguments). A build first builds the C6 image (c6/) and runs
# the host tests (host_tests/), so the P4 image always carries a matching C6 image.
# ./firmware/build.sh release build: the release image (#373), sdkconfig.defaults plus sdkconfig.release.defaults
# (no debug or test commands) in firmware/build-release with its own sdkconfig; the dev build's tree is not touched.
# The full check (./firmware/build.sh build) ends with that release build and its checks (#401), so a release-only
# break fails the gate. BADGE_SKIP_RELEASE=1 (exactly 1) leaves it out on purpose and then exits 3 at the end, so agent-check never
# stamps a partial check as green (the dev image is still fully built and checked by then).
# BADGE_FRAME_POINTERS=1 (exactly 1, #474) builds the developer image with frame pointers (sdkconfig.frame-pointers.defaults)
# in firmware/build-fp with its own sdkconfig, for a watchdog backtrace on the bench: no layer, size or release gate, no
# baseline write, and it exits 3 so it never stamps green.
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH # a hook exports these and the tests below run git in temp repos (#671)

# --plan (first argument) prints which steps this invocation would run and exits: for tests/build_plan_test.sh only,
# it changes nothing about a real run.
plan=0
if [ "${1:-}" = --plan ]; then
    plan=1
    shift
fi

release=0
if [ "${1:-}" = release ]; then
    release=1
    shift
fi

# --nested-from-check: private to the release build the developer build ends with (#401): static checks, host tests and
# the C6 image have just run, so they are not repeated. An argument, not an environment variable, so nothing left in
# a shell can thin out a real check; only the release path accepts it.
nested=0
args=()
for arg in "$@"; do
    if [ "$arg" = --nested-from-check ]; then nested=1; else args+=("$arg"); fi
done
set -- ${args[@]+"${args[@]}"}
if [ "$nested" = 1 ] && [ "$release" = 0 ]; then
    echo "--nested-from-check is only for the release build the full check starts itself (build.sh release build)" >&2
    exit 2
fi

# The frame-pointer build (#474) is a bench variant of the developer build: off unless exactly 1, never with release
fp=0
case "${BADGE_FRAME_POINTERS:-}" in
    '') ;;
    1) fp=1 ;;
    *) echo "BADGE_FRAME_POINTERS must be 1 or unset, not '$BADGE_FRAME_POINTERS'" >&2; exit 2 ;;
esac
if [ "$fp" = 1 ] && [ "$release" = 1 ]; then
    echo "BADGE_FRAME_POINTERS is for the developer build, not the release build" >&2
    exit 2
fi

# The two decisions, each in one place: --plan prints them and the real run acts on them (#401)
is_building() { # commands that build need the C6 image, the host tests and fresh sdkconfigs; monitor, menuconfig etc. don't
    local a
    for a in "$@"; do
        case $a in build|all|app|flash|reconfigure|app-flash|storage|storage-flash) return 0 ;; esac
    done
    return 1
}
want_prechecks() { # static checks, host tests, C6 image, storage staging
    [ "$nested" = 0 ] && is_building "$@"
}
want_release_step() { # the developer build ends with the release build, for the commands that build the image
    local a
    [ "$release" = 0 ] || return 1
    for a in "$@"; do
        case $a in build|all|app) return 0 ;; esac
    done
    return 1
}
if want_release_step "$@"; then
    case "${BADGE_SKIP_RELEASE:-}" in
        ''|1) ;;
        *) echo "BADGE_SKIP_RELEASE must be 1 or unset, not '$BADGE_SKIP_RELEASE'" >&2; exit 2 ;;
    esac
fi
fp_plan=""
[ "$fp" = 0 ] || fp_plan=" frame_pointers=yes"
if [ "$plan" = 1 ]; then
    echo "prechecks=$(want_prechecks "$@" && echo yes || echo no) release_step=$(want_release_step "$@" && [ -z "${BADGE_SKIP_RELEASE:-}" ] && [ "$fp" = 0 ] && echo yes || echo no)${fp_plan}"
    exit 0
fi
if [ "$nested" = 1 ]; then
    echo "release build: prechecks skipped (nested call from the full check)" >&2
fi

IDF_DIR=${BADGE_IDF_PATH:-~/esp/esp-idf}
REQUIRED_IDF=6.1

idf_ver_file="$IDF_DIR/tools/cmake/version.cmake"
[ -f "$idf_ver_file" ] || { echo "$IDF_DIR is not an esp-idf checkout (set BADGE_IDF_PATH)" >&2; exit 1; }
idf_major=$(sed -n 's/^set(IDF_VERSION_MAJOR \([0-9]*\))/\1/p' "$idf_ver_file")
idf_minor=$(sed -n 's/^set(IDF_VERSION_MINOR \([0-9]*\))/\1/p' "$idf_ver_file")
if [ "$idf_major.$idf_minor" != "$REQUIRED_IDF" ]; then
    echo "$IDF_DIR is esp-idf $idf_major.$idf_minor but the firmware needs $REQUIRED_IDF.x (set BADGE_IDF_PATH)" >&2
    exit 1
fi

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")

bdir=$here/build
sdkconfig=$here/sdkconfig
idf_args=()
if [ "$release" = 1 ]; then
    bdir=$here/build-release
    sdkconfig=$bdir/sdkconfig
    mkdir -p "$bdir"
    idf_args=(-B "$bdir" -D "SDKCONFIG=$sdkconfig" -D "SDKCONFIG_DEFAULTS=$here/sdkconfig.defaults;$here/sdkconfig.release.defaults")
fi

if [ "$fp" = 1 ]; then
    bdir=$here/build-fp
    sdkconfig=$bdir/sdkconfig
    mkdir -p "$bdir"
    idf_args=(-B "$bdir" -D "SDKCONFIG=$sdkconfig" -D "SDKCONFIG_DEFAULTS=$here/sdkconfig.defaults;$here/sdkconfig.frame-pointers.defaults")
fi

building=0
is_building "$@" && building=1

# PSRAM at 120 MHz (#94) is not an IDF option: it needs tools/idf-patches/ applied to the IDF checkout. Without it
# Kconfig would drop the unknown symbol and fall back to the 200 MHz default, which flips bits on this badge.
if grep -q '^CONFIG_SPIRAM_SPEED_120M=y' "$here/sdkconfig.defaults" &&
   ! grep -q 'SPIRAM_SPEED_120M' "$IDF_DIR/components/esp_psram/esp32p4/Kconfig.spiram"; then
    echo "sdkconfig.defaults asks for PSRAM at 120 MHz but $IDF_DIR is not patched for it:" >&2
    echo "  git -C $IDF_DIR apply $repo/tools/idf-patches/0001-esp32p4-psram-120mhz.patch" >&2
    exit 1
fi

# The 4x PSRAM refresh (#569) is also an IDF patch: without it Kconfig drops the symbol and the chip stays on slow refresh.
if grep -q '^CONFIG_SPIRAM_HEX_REFRESH_4X=y' "$here/sdkconfig.defaults" &&
   ! grep -q 'SPIRAM_HEX_REFRESH_4X' "$IDF_DIR/components/esp_psram/esp32p4/Kconfig.spiram"; then
    echo "sdkconfig.defaults asks for 4x PSRAM refresh but $IDF_DIR is not patched for it:" >&2
    echo "  git -C $IDF_DIR apply $repo/tools/idf-patches/0004-esp32p4-psram-hex-refresh-4x.patch" >&2
    exit 1
fi

# The boot-time 80/120 MHz PSRAM choice (#121) is the third IDF patch; without it the app silently stays at 80 MHz.
if grep -q '^CONFIG_SPIRAM_SPEED_RUNTIME_SELECT=y' "$here/sdkconfig.defaults" &&
   ! grep -q 'SPIRAM_SPEED_RUNTIME_SELECT' "$IDF_DIR/components/esp_psram/esp32p4/Kconfig.spiram"; then
    echo "sdkconfig.defaults asks for the runtime PSRAM speed but $IDF_DIR is not patched for it:" >&2
    echo "  git -C $IDF_DIR apply $repo/tools/idf-patches/0003-esp32p4-psram-runtime-80-120.patch" >&2
    exit 1
fi

# shellcheck disable=SC1091
. "$IDF_DIR/export.sh" >/dev/null

# esptool writes the image headers, so its version is part of the build (#498). IDF's constraint is only a range
# (>=5.3,<6): the exact pin lives here, in the IDF python env that export.sh just activated.
REQUIRED_ESPTOOL=5.7.0
esptool_ver=$(python -c 'import importlib.metadata as m; print(m.version("esptool"))' 2>/dev/null || echo none)
if [ "$esptool_ver" != "$REQUIRED_ESPTOOL" ]; then
    echo "the IDF python env has esptool $esptool_ver but the build needs exactly $REQUIRED_ESPTOOL (#498):" >&2
    echo "  . $IDF_DIR/export.sh && python -m pip install esptool==$REQUIRED_ESPTOOL" >&2
    exit 1
fi

# ccache (#196): shared by every worktree slot, so paths are hashed relative to the checkout it builds
if command -v ccache >/dev/null; then
    export IDF_CCACHE_ENABLE=${IDF_CCACHE_ENABLE:-1}
    export CCACHE_BASEDIR=${CCACHE_BASEDIR:-$repo} CCACHE_NOHASHDIR=${CCACHE_NOHASHDIR:-1}
    host_launcher=(-DCMAKE_C_COMPILER_LAUNCHER=ccache -DCMAKE_CXX_COMPILER_LAUNCHER=ccache)
else
    echo "note: ccache not installed, builds run uncached (#196)" >&2
    host_launcher=()
fi

if [ "$building" = 1 ]; then
    # sdkconfig is generated from sdkconfig.defaults once and then kept, so later edits to the defaults would
    # silently have no effect: set a stale one aside (as sdkconfig.old) so it is regenerated
    for dir in "$here" "$repo/c6"; do
        if [ -f "$dir/sdkconfig" ] && [ "$dir/sdkconfig.defaults" -nt "$dir/sdkconfig" ]; then
            echo "$dir/sdkconfig.defaults is newer than $dir/sdkconfig, regenerating it (old one: sdkconfig.old)"
            mv -f "$dir/sdkconfig" "$dir/sdkconfig.old"
        fi
    done
    # mtimes alone miss a sdkconfig that never got the option, so also look for the symbol itself
    if [ "$fp" = 1 ] && [ -f "$sdkconfig" ] &&
       { [ "$here/sdkconfig.defaults" -nt "$sdkconfig" ] || [ "$here/sdkconfig.frame-pointers.defaults" -nt "$sdkconfig" ] ||
         ! grep -q '^CONFIG_ESP_SYSTEM_USE_FRAME_POINTER=y' "$sdkconfig"; }; then
        echo "$sdkconfig is older than the frame-pointer defaults or lacks the option, regenerating it (old one: sdkconfig.old)"
        mv -f "$sdkconfig" "$bdir/sdkconfig.old"
    fi
    if [ "$release" = 1 ] && [ -f "$sdkconfig" ] &&
       { [ "$here/sdkconfig.defaults" -nt "$sdkconfig" ] || [ "$here/sdkconfig.release.defaults" -nt "$sdkconfig" ]; }; then
        echo "the release defaults are newer than $sdkconfig, regenerating it (old one: sdkconfig.old)"
        mv -f "$sdkconfig" "$bdir/sdkconfig.old"
    fi

    # Static checks, host tests and the C6 image come first (#196); the release build the full check ends with
    # (--nested-from-check) has just had all of them
    if want_prechecks "$@"; then
        "$repo/tools/static_checks.sh"

        cmake -S "$repo/host_tests" -B "$here/build/host_tests" -G Ninja "${host_launcher[@]}" >/dev/null
        cmake --build "$here/build/host_tests"
        ctest --test-dir "$here/build/host_tests" --output-on-failure
        python3 -I "$repo/tools/ui_overflow_sweep.py" --selftest # the sweep's guard logic, no badge needed (#133)

        IDF_TARGET=esp32c6 idf.py -C "$repo/c6" build
        "$repo/c6/ref_slave/check.sh" # temporary C reference slave for the C6 link (#723), deleted after C3
        "$here/tools/stage_storage.sh"
    fi
fi

# The release image's own checks (#373). The dev build's gates (layers, the size ratchet, .clangd) read and write
# firmware/build and its baselines, so they are left to the dev build.
release_checks() {
    python3 -I "$repo/tools/check_console_slots.py" --sdkconfig "$sdkconfig"
    "$repo/tools/pack_storage.sh" check-config "$bdir/config/sdkconfig.json" "$here/managed_components/joltwallet__littlefs"
    # No debug command may reach the image: the config symbols are off and only debug code holds the marker
    # (tools/check_release_image.sh, #401)
    "$repo/tools/check_release_image.sh" config "$sdkconfig"
    "$repo/tools/check_release_image.sh" release "$bdir/badge_fw.bin"
}

# The SD-card apps (#516, #517, #522): each sdapps/<id> is a standalone ELF project (sdapps/sdapp.cmake holds the shared
# flags). Output firmware/build/sdapps/<id>/app.elf next to its manifest, the two files tools/badge.sh sdapp-push puts on
# the card. After the P4 build, which fetches the loader component whose CMake helper they use and writes the config the
# apps' LVGL headers take. Only the `elf` target: the project's own firmware link cannot succeed, an app has unresolved
# OS symbols by design. A failing app fails the build; a manifest whose id is not its directory name does too.
build_sdapps() {
    local app id out
    for app in "$repo"/sdapps/*/; do
        app=${app%/}
        id=${app##*/}
        out="$here/build/sdapps/$id"
        [ -f "$app/manifest" ] && grep -qx "id=$id" "$app/manifest" || { echo "sdapps/$id: manifest missing or its id is not '$id'" >&2; return 1; }
        # The file shims and lichen_fs_sd_* are refused at run time without the SD cap (#229); catch it here (#539)
        if grep -rqE '\b(fopen|opendir|lichen_fs_sd_[a-z_]+)\(' "$app/main" &&
            ! grep -qE '^caps=([A-Z_]+,)*SD(,|$)' "$app/manifest"; then
            echo "sdapps/$id: the app opens files on the card but its manifest does not declare caps=SD" >&2
            return 1
        fi
        # The firmware's stack-check mode (#586: an app carries the canary the OS exports) and FreeRTOS config, set and
        # unset lines (#540): an app's pdMS_TO_TICKS and the other FreeRTOS macros must count the firmware's ticks
        # (1000 Hz, the IDF maximum). A change regenerates the app's sdkconfig, whose own values would otherwise win
        # over the defaults.
        local rtos="$out/sdkconfig.fw-freertos" defaults
        mkdir -p "$out"
        grep -E '^(# )?CONFIG_(FREERTOS_|COMPILER_STACK_CHECK)' "$sdkconfig" > "$rtos.new"
        if cmp -s "$rtos.new" "$rtos"; then
            rm -f "$rtos.new"
        else
            mv -f "$rtos.new" "$rtos"
            rm -f "$out/sdkconfig"
        fi
        defaults=$rtos
        [ -f "$app/sdkconfig.defaults" ] && defaults="$app/sdkconfig.defaults;$rtos"
        IDF_TARGET=esp32p4 idf.py -C "$app" -B "$out" -DSDKCONFIG="$out/sdkconfig" -DSDKCONFIG_DEFAULTS="$defaults" reconfigure
        # Skipped, kernel-only (no header an app compiles uses them) and held back by an app's own config:
        # TASK_CREATE_ALLOW_EXT_MEM needs CONFIG_SPIRAM, TASK_FUNCTION_WRAPPER debug optimisation or the coredump
        local skip='^(# )?CONFIG_FREERTOS_(TASK_CREATE_ALLOW_EXT_MEM|TASK_FUNCTION_WRAPPER)[= ]'
        local cmp='^(# )?CONFIG_(FREERTOS_|COMPILER_STACK_CHECK_)'
        if ! diff <(grep -E "$cmp" "$sdkconfig" | grep -Ev "$skip") \
            <(grep -E "$cmp" "$out/sdkconfig" | grep -Ev "$skip") >&2; then
            echo "sdapps/$id: its FreeRTOS or stack-check config differs from the firmware's (above: < firmware, > app; #540)" >&2
            return 1
        fi
        cmake --build "$out" --target elf
        # The app's LVGL structs must be the firmware's (sdapps/sdapp.cmake forces the firmware's CONFIG_LV_* values)
        python3 -I "$repo/tools/check_lv_layout.py" --fw "$bdir/compile_commands.json" --app "$out/compile_commands.json"
        cp "$out/$id.app.elf" "$out/app.elf"
        cp "$app/manifest" "$out/manifest"
    done
    # Every symbol an app's ELF imports must be in the export table, or the loader refuses it on the badge (#550)
    python3 -I "$repo/tools/check_sdapp_imports.py" "$here"/build/sdapps/*/app.elf
}

if [ "$building" = 1 ] && [ "$release" = 1 ]; then
    idf.py -C "$here" "${idf_args[@]}" "$@"
    for arg in "$@"; do
        case $arg in build|all|app) release_checks; break ;; esac
    done
    BADGE_IDF_PATH="$IDF_DIR" python3 "$repo/tools/third_party_licenses.py" --check
elif [ "$building" = 1 ] && [ "$fp" = 1 ]; then
    idf.py -C "$here" "${idf_args[@]}" "$@"
    if ! grep -q '^CONFIG_ESP_SYSTEM_USE_FRAME_POINTER=y' "$sdkconfig"; then
        echo "BADGE_FRAME_POINTERS=1: CONFIG_ESP_SYSTEM_USE_FRAME_POINTER=y is missing from $sdkconfig, the image has no frame pointers" >&2
        exit 1
    fi
    for arg in "$@"; do
        case $arg in build|all|app) "$repo/tools/check_release_image.sh" dev "$bdir/badge_fw.bin"; break ;; esac
    done
    echo "BADGE_FRAME_POINTERS=1: bench image in $bdir, no layer, size or release gate ran, this is not a full check (exit 3)" >&2
    exit 3
elif [ "$building" = 1 ]; then
    idf.py -C "$here" "$@"
    for arg in "$@"; do
        case $arg in build|all|app) build_sdapps; break ;; esac
    done
    # Layers: requires, includes and undefined symbols of every component against tools/layers.conf, ratcheted by
    # tools/layers-baseline.txt (#218; the app boundary of #178 is its L6 profile)
    # The symbol rule needs freshly compiled objects: only commands that compile the app get it
    syms=--no-symbols
    for arg in "$@"; do
        case $arg in build|all|app|flash|app-flash) syms= ;; esac
    done
    "$repo/tools/check_layers.sh" $syms
    # /storage is LittleFS (#300): the image tool round-trips a test tree, its config matches the one this build gave
    # the badge, and storage.bin holds exactly the staged files (list + SHA-256)
    "$repo/tools/pack_storage.sh" selftest
    "$repo/tools/pack_storage.sh" check-config "$here/build/config/sdkconfig.json" "$here/managed_components/joltwallet__littlefs"
    for arg in "$@"; do
        case $arg in
            build|all|storage) "$repo/tools/pack_storage.sh" verify "$here/build/storage.bin" "$here/storage_staging"; break ;;
        esac
    done
    # The console table must keep headroom (#243); reads the sdkconfig this build just wrote
    python3 -I "$repo/tools/check_console_slots.py" --selftest
    python3 -I "$repo/tools/check_console_slots.py"
    # A console row that transmits or restarts and anyone may run is a decision on an allow list, not a default (#464)
    python3 -I "$repo/tools/check_console_rules.py" --selftest
    python3 -I "$repo/tools/tests/check_console_rules_test.py" # the fail-closed fixtures (also a host test)
    python3 -I "$repo/tools/check_console_rules.py"
    # The release check is only worth something while the developer image holds the marker it looks for (#401)
    for arg in "$@"; do
        case $arg in build|all|app) "$repo/tools/check_release_image.sh" dev "$bdir/badge_fw.bin"; break ;; esac
    done
    # Size, complexity and stack standard with its ratchet baseline (#202); needs the image just built, so only the
    # commands that build it (reconfigure and storage do not)
    for arg in "$@"; do
        case $arg in build|all|app) "$repo/tools/check_standard.sh"; break ;; esac
    done
    "$repo/tools/gen_clangd.sh" # .clangd for clangd/LSP over this build's compile_commands.json (#196)
    # Released images ship this file; it must match the dependencies just built (#18)
    BADGE_IDF_PATH="$IDF_DIR" python3 "$repo/tools/third_party_licenses.py" --check
    # The release image (#373) in firmware/build-release, last so its own failure message is the one left on screen
    # (#401: a release-only break slipped through twice, #396 and #437). Only commands that build the image run it.
    if want_release_step "$@"; then
        if [ -n "${BADGE_SKIP_RELEASE:-}" ]; then
            echo "BADGE_SKIP_RELEASE set: the release build was skipped, this is not a full check (exit 3)" >&2
            exit 3
        fi
        echo "== release build (#401) =="
        "$here/build.sh" release "$@" --nested-from-check
    fi
else
    exec idf.py -C "$here" "${idf_args[@]}" "$@"
fi
