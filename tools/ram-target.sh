#!/usr/bin/env bash
# Put a tree's cargo target dirs in RAM, linked in place (#853): build output is rebuildable and was wearing the disk.
#
#   tools/ram-target.sh [tree]            link; refuses a real target dir on disk
#   tools/ram-target.sh --replace [tree]  also delete real target dirs on disk first (they are only build caches)
#   tools/ram-target.sh --drop [tree]     delete the tree's RAM dirs and links (before a slot is retired)
#   tools/ram-target.sh --guard [tree]    for build.sh and check.sh. RAM targets are opt-in (#887): without
#                                         LICHEN_RAM_TARGET=1 a linked tree is moved back to disk (its own output only).
#                                         With it: relink after a reboot and keep the limits. Nothing for an unlinked tree.
#
# Limits (the host runs other services and its swap is on disk): all trees together stay under LICHEN_RAM_MAX_MB
# (20 GiB) and nothing goes to RAM with less than LICHEN_RAM_MIN_AVAIL_MB (12 GiB) available. The guard checks at the
# start of a build: over the limit it empties this tree's own output, and if that is not enough the tree builds on disk
# until it is linked again. During a build the cap is the user's /dev/shm quota: a build that hits it fails with EDQUOT.
set -euo pipefail

mode=link
case "${1:-}" in
  --replace) mode=replace; shift ;;
  --drop) mode=drop; shift ;;
  --guard) mode=guard; shift ;;
  -*) echo "usage: ram-target.sh [--replace|--drop|--guard] [tree]" >&2; exit 2 ;;
esac
tree=$(cd "${1:-.}" && pwd -P)
[ -f "$tree/check.sh" ] && [ -f "$tree/Cargo.toml" ] || { echo "refusing: $tree is not a Lichen tree" >&2; exit 2; }
root=${LICHEN_RAM_ROOT:-/dev/shm/lichen-build-$(id -u)}
ram=$root/$(basename "$tree")
max_mb=${LICHEN_RAM_MAX_MB:-20480}
min_avail_mb=${LICHEN_RAM_MIN_AVAIL_MB:-12288}
workspaces=(. bench boot c6 coreapps sdk)

# the workspaces of this tree whose target is a link into our RAM dir
linked() {
  local ws
  for ws in "${workspaces[@]}"; do
    [ -L "$tree/$ws/target" ] && [[ $(readlink "$tree/$ws/target") == "$ram/"* ]] && echo "$ws"
  done
  return 0
}

used_mb() { [ -d "$root" ] && du -sm "$root" 2>/dev/null | cut -f1 || echo 0; }
# an unreadable value counts as no memory
avail_mb() { awk '$1 == "MemAvailable:" { kb = $2 } END { print int(kb / 1024) }' "${LICHEN_RAM_MEMINFO:-/proc/meminfo}"; }

own_root() {
  mkdir -p -m 700 "$root"
  [ -O "$root" ] && [ ! -L "$root" ] || { echo "refusing: $root is not our own directory" >&2; exit 1; }
}

to_disk() {
  local ws
  for ws in $(linked); do
    rm -- "$tree/$ws/target"
    mkdir "$tree/$ws/target"
  done
  rm -rf -- "$ram"
  echo "ram-target: $1: $tree builds on disk now (tools/ram-target.sh --replace to move it back)" >&2
}

relink_dirs() {
  local ws
  for ws in $(linked); do mkdir -p "$(readlink "$tree/$ws/target")"; done
}

case $mode in
  drop)
    for ws in $(linked); do rm -- "$tree/$ws/target"; done
    rm -rf -- "$ram"
    echo "dropped $ram"
    ;;
  guard)
    [ -n "$(linked)" ] || exit 0
    if [ "${LICHEN_RAM_TARGET:-}" != 1 ]; then
      to_disk "RAM targets are opt-in (LICHEN_RAM_TARGET=1)"
      exit 0
    fi
    if [ "$(avail_mb)" -lt "$min_avail_mb" ]; then
      to_disk "less than $min_avail_mb MB memory available"
      exit 0
    fi
    own_root
    relink_dirs
    if [ "$(used_mb)" -gt "$max_mb" ]; then
      echo "ram-target: over $max_mb MB in $root, emptying $ram (build caches)" >&2
      rm -rf -- "$ram"
      relink_dirs
      [ "$(used_mb)" -le "$max_mb" ] || to_disk "other trees hold more than $max_mb MB"
    fi
    ;;
  link | replace)
    [ "$(avail_mb)" -ge "$min_avail_mb" ] || { echo "refusing: less than $min_avail_mb MB memory available" >&2; exit 1; }
    [ "$(used_mb)" -le "$max_mb" ] || { echo "refusing: over $max_mb MB already in $root" >&2; exit 1; }
    # a branch may predate the .gitignore pattern that also matches a link
    exclude=$(git -C "$tree" rev-parse --path-format=absolute --git-common-dir)/info/exclude
    mkdir -p "$(dirname "$exclude")"
    grep -qx target "$exclude" 2>/dev/null || echo target >>"$exclude"
    own_root
    for ws in "${workspaces[@]}"; do
      [ -d "$tree/$ws" ] || continue
      link=$tree/$ws/target
      dest=$ram/${ws/#./root}
      if [ -e "$link" ] && [ ! -L "$link" ]; then
        [ "$mode" = replace ] || { echo "refusing: $link is a real directory; rerun with --replace" >&2; exit 1; }
        rm -rf -- "$link"
      fi
      mkdir -p "$dest"
      ln -sfn "$dest" "$link"
    done
    echo "target dirs of $tree are in $ram"
    ;;
esac
