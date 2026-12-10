#!/usr/bin/env bash
# LittleFS format oracle (#840): builds the host-only C tool against upstream littlefs v2.11.3 and runs the Rust interop
# test (`lfs_c_oracle`, ignored by default) in both directions on a sparse image. Needs a C compiler and the upstream C
# sources: LFS_C_DIR=<checkout of github.com/littlefs-project/littlefs at the pinned commit>, or the script clones it
# into ~/.cache/lichen-lfs-oracle. Not in check.sh (network, compiler); run it when the engine or the backend changes.
# Without the sources it SKIPS loudly and exits 0, so a missing checkout is never mistaken for a pass: read the output.
set -euo pipefail
PIN=6cb4e86540eca0d9ba62500a298385c9d863c8be   # v2.11.3
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
src="${LFS_C_DIR:-$HOME/.cache/lichen-lfs-oracle/littlefs}"
if [ ! -f "$src/lfs.c" ]; then
  if [ -n "${LFS_C_DIR:-}" ]; then echo "lfs-oracle: SKIPPED: LFS_C_DIR=$src has no lfs.c"; exit 0; fi
  mkdir -p "$(dirname "$src")"
  git clone -q https://github.com/littlefs-project/littlefs "$src" || { echo "lfs-oracle: SKIPPED: cannot fetch upstream littlefs"; exit 0; }
fi
git -C "$src" checkout -q "$PIN" 2>/dev/null || true
if [ "$(git -C "$src" rev-parse HEAD 2>/dev/null)" != "$PIN" ]; then
  echo "lfs-oracle: SKIPPED: $src is not at $PIN (v2.11.3)"; exit 0
fi
out="$(mktemp -d)"
trap 'rm -r "$out" 2>/dev/null || true' EXIT
cc -O1 -std=gnu99 -Wall -Wno-unused-function -DLFS_NO_DEBUG -DLFS_NO_WARN -DLFS_NO_ERROR -I"$src" \
  "$here/oracle.c" "$src/lfs.c" "$src/lfs_util.c" -o "$out/oracle"
cd "$root"
LICHEN_LFS_ORACLE="$out/oracle" cargo test -p lichen-fs --release -- --ignored --nocapture lfs_c_oracle
echo "lfs-oracle: PASSED (upstream C v2.11.3 at $PIN)"
