#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Lucas van Schouwen
# SPDX-License-Identifier: Apache-2.0
# The gate of the temporary C reference slave (#723): the host tests under ASan and UBSan (the golden vectors of
# shared/link/vectors and the service layer), the IDF build, the map check that no radio code is linked, and the size of
# the c6img bundle. Run by firmware/build.sh; deleted with c6/ref_slave after C3.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)

echo "== ref_slave: host tests (vectors + service layer, ASan + UBSan)"
cmake -S "$here/host_test" -B "$here/build/host_tests" -G Ninja >/dev/null
cmake --build "$here/build/host_tests"
ctest --test-dir "$here/build/host_tests" --output-on-failure

echo "== ref_slave: IDF build"
if ! command -v idf.py >/dev/null; then
    . "${BADGE_IDF_PATH:-$HOME/esp/esp-idf}/export.sh" >/dev/null
fi
IDF_TARGET=esp32c6 idf.py -C "$here" build

echo "== ref_slave: map check (no Wi-Fi, Bluetooth, esp_hosted, PHY or 802.15.4 linked)"
map="$here/build/ref_slave.map"
[ -s "$map" ] || { echo "ref_slave: $map is missing, the check would pass on nothing" >&2; exit 1; }
# archives the linker pulled members from, one name per line
archives=$(awk '/^Archive member included/,/^Discarded input sections/' "$map" | grep -o 'lib[A-Za-z0-9_]*\.a' | sort -u)
# positive controls: the map really lists archives, and the transport we exist for is among them
for want in libesp_driver_sdio.a libesp_driver_ledc.a libmain.a; do
    grep -qx "$want" <<<"$archives" || { echo "ref_slave: $want is not linked; the map check is not reading the map" >&2; exit 1; }
done
bad=$(grep -E '^lib(esp_wifi|net80211|pp|phy|esp_phy|coexist|wpa_supplicant|bt|nimble|esp_coex|esp_hosted|esp_ieee802154|ieee802154|openthread|mesh|espnow|esp_netif|lwip|ble|btdm|btbb|ble_app|btdm_app)\.a$|hosted|wifi|bluetooth|802154' <<<"$archives" || true)
if [ -n "$bad" ]; then
    echo "ref_slave: radio code is linked:" >&2
    echo "$bad" >&2
    exit 1
fi
elf="$here/build/ref_slave.elf"
# mandatory (the archive list alone misses renamed blobs): the toolchain comes with the IDF environment
command -v riscv32-esp-elf-nm >/dev/null || { echo "ref_slave: riscv32-esp-elf-nm not found, cannot check symbols" >&2; exit 1; }
syms=$(riscv32-esp-elf-nm "$elf" | grep -E ' [TtDdBb] (esp_wifi_|esp_bt_|esp_phy_|esp_hosted_|esp_ieee802154_|ble_|r_ble|btdm|bt_bb|coex_)' || true)
[ -z "$syms" ] || { echo "ref_slave: radio symbols are linked:" >&2; echo "$syms" >&2; exit 1; }
echo "ref_slave: ok, $(wc -l <<<"$archives") archives linked, none a radio"

echo "== ref_slave: c6img bundle size (limit 2 MB)"
# cargo is part of the v3 toolchain every gate host has; the v2 gate now needs it for this step too
command -v cargo >/dev/null || { echo "ref_slave: cargo not found, c6img pack cannot report the bundle size" >&2; exit 1; }
bundle=$(mktemp "${TMPDIR:-/tmp}/ref_slave.XXXXXX.c6img")
trap 'rm -f "$bundle"' EXIT
(cd "$repo/v3/bench" && cargo run -q --locked -- c6img pack "$here/build" -o "$bundle")
