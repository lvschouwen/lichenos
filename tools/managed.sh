#!/usr/bin/env bash
# One entry for managed development (#901): run a task of yard.toml through the `yard` build coordinator when this
# repository is registered with it, and through its own script otherwise.
#
#   tools/managed.sh <task> [args...]     tasks: gate affected boot c6 sdk coreapps bench-tool probe-perf image-qemu
#                                          image-esp32p4 load-ram (the names in yard.toml)
#
#   yard present and this repository registered   `yard run <task> [-- args]`; its exit code is the verdict (0 good, 1 a job
#                                                  failed, 2 refused, 3 not finished in time: not green)
#   no yard, or the repository is not registered   the task's script directly (it takes the heavy lock exclusively)
#   inside a yard job (the cgroup says so)         the script directly: the job already holds what it needs, no loop
#
# There is no fallback after yard refused, failed or timed out, and a yard that cannot answer is a failure too.
# A missing script fails closed. After an artifact hit of image-esp32p4 nothing ran, so the ELFs of the restored images
# are archived here (tools/archive-elf.sh).
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
top=$(cd "$here/.." && pwd)
# yard is the one on the caller's PATH (the same exposure as a faked cargo); an inherited YARD_BIN counts for nothing
YARD_BIN=$(command -v yard 2>/dev/null || true)
# shellcheck source=tools/yard-lib.sh
. "$here/yard-lib.sh"

[ $# -ge 1 ] || { sed -n '4,5p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
task=$1
shift
# The command each task of yard.toml runs (its `run`); tools/tests/managed_test.sh compares this table with yard.toml.
case $task in
  gate) cmd=(./check.sh) ;;
  affected) cmd=(./check.sh --affected) ;;
  boot) cmd=(./boot/check.sh) ;;
  c6) cmd=(./c6/check.sh) ;;
  sdk) cmd=(./sdk/check.sh) ;;
  coreapps) cmd=(./coreapps/check.sh) ;;
  bench-tool) cmd=(./bench/check.sh) ;;
  probe-perf) cmd=(./probe-perf/check.sh) ;;
  image-qemu) cmd=(./build.sh qemu-virt) ;;
  image-esp32p4) cmd=(./build.sh esp32p4) ;;
  load-ram) cmd=(tools/v3-load-ram.sh) ;;
  *) echo "managed: unknown task '$task'" >&2; exit 2 ;;
esac
cd "$top" || exit 2
[ -x "${cmd[0]}" ] || { echo "managed: ${cmd[0]} is missing in $top; failing closed" >&2; exit 1; }

if yard_in_job; then
  exec "${cmd[@]}" "$@"
fi
yard_managed "$top"
case $? in
  0) ;;
  1) exec "${cmd[@]}" "$@" ;;
  *) exit 2 ;;
esac

if [ $# -gt 0 ]; then "$YARD_BIN" run "$task" -- "$@"; else "$YARD_BIN" run "$task"; fi
rc=$?
if [ "$rc" = 0 ] && [ "$task" = image-esp32p4 ]; then
  # shellcheck source=tools/archive-elf.sh
  . "$here/archive-elf.sh"
  LICHEN_BUILD_ID=$(lichen_build_id)
  lichen_archive_restored_elfs target/lichen/esp32p4
fi
exit "$rc"
