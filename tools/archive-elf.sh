# shellcheck shell=bash
# The kernel ELF archive for `lichen-bench decode-crash` (#808), sourced by build.sh and tools/managed.sh (#901).

# The build id of this tree, as build.sh stamps it into the images.
lichen_build_id() {
  printf '%s' "${LICHEN_PIN_BUILD_ID:-$(git rev-parse --short=8 HEAD)$(git diff --quiet HEAD -- . || echo -dirty)}"
}

# Keep every kernel ELF under its build id so a crash log from a flashed image decodes with the exact ELF (#808,
# tools/decode_crash.py, `lichen-bench decode-crash`). Newest LICHEN_ELF_KEEP (default 5) build ids stay; `off` disables.
# Needs LICHEN_BUILD_ID. Idempotent: the same ELF again changes nothing but makes its id the newest.
lichen_archive_elf() { # elf name
  local root=${LICHEN_ELF_ARCHIVE:-$HOME/.local/state/lichen-elfs}
  [ "$root" = off ] && return 0
  # the #770 wifi-bench kernel carries the bench network's credentials: it stays in target/, never in the archive
  case $2 in *wifi-bench* | *sys-dev-net* | *sys-dev-bt*) return 0 ;; esac
  mkdir -p "$root/$LICHEN_BUILD_ID" && cp -f "$1" "$root/$LICHEN_BUILD_ID/$2.elf" || return 0
  touch "$root/$LICHEN_BUILD_ID" # cp -f onto an existing file leaves the directory's age alone, and the prune goes by age
  ls -1t "$root" | tail -n +$((${LICHEN_ELF_KEEP:-5} + 1)) | while IFS= read -r old; do rm -rf -- "${root:?}/$old"; done
}

# After an artifact hit of the esp32p4 images (tools/managed.sh): target/lichen/esp32p4 was restored and no build ran, so
# nothing archived the kernel ELFs. Archives the ELFs of <dir> that belong to LICHEN_BUILD_ID: the directory may hold
# ELFs of older builds, and those must not land under this id. The id is in the ELF's boot banner; a clean id is also a
# prefix of its own "-dirty" twin, which is another build.
lichen_archive_restored_elfs() { # dir
  local f name
  for f in "$1"/*.elf; do
    [ -f "$f" ] || continue
    case $f in *.flash.elf) continue ;; esac # the image's copy without the cold section, never archived by build.sh
    grep -qaF -- "$LICHEN_BUILD_ID" "$f" || continue
    case $LICHEN_BUILD_ID in *-dirty) ;; *) ! grep -qaF -- "$LICHEN_BUILD_ID-dirty" "$f" || continue ;; esac
    name=${f##*/}
    lichen_archive_elf "$f" "${name%.elf}"
  done
}
