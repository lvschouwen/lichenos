#!/usr/bin/env bash
# Host test (#901): tools/managed.sh (yard when this repository is registered, the script otherwise), tools/yard-lib.sh and
# the shared ELF archive tools/archive-elf.sh. A stub `yard` (fixtures/yard-stub.sh) stands first on PATH in a private temp
# repository; the real coordinator is never reached: PATH is the stub dir plus /usr/bin:/bin, and the cases without yard
# check first that those dirs hold none.
set -uo pipefail
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
unset YARD_JOB YARD_AGENT LICHEN_PIN_BUILD_ID LICHEN_ELF_ARCHIVE LICHEN_ELF_KEEP
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tools=$(cd "$here/.." && pwd)
root=$(cd "$tools/.." && pwd)
tmp=$(mktemp -d) && trap 'rm -rf -- "$tmp"' EXIT
export HOME=$tmp
fail=0
bad() { echo "FAIL: $1" >&2; fail=1; }

SYS=/usr/bin:/bin
if PATH=$SYS command -v yard >/dev/null; then echo "managed_test: yard is installed in $SYS; cannot prove the cases without yard" >&2; exit 1; fi

# a private repository with this tree's managed.sh and fake task scripts that only say what they were called with
r=$tmp/repo
mkdir -p "$r/tools" "$r/boot" "$r/c6" "$r/sdk" "$r/coreapps" "$r/bench" "$r/probe-perf"
cp "$tools/managed.sh" "$tools/yard-lib.sh" "$tools/archive-elf.sh" "$r/tools/"
[ -x "$tools/managed.sh" ] || bad "tools/managed.sh is not executable (agent-check and the gate run it as a command)"
# This suite runs inside a yard job when the gate does, and then the real cgroup says "job": the copy in the temp repo reads
# a cgroup file of the test's own instead. The shipped yard-lib.sh must keep the real one as its default.
grep -qF '${1:-/proc/self/cgroup}' "$tools/yard-lib.sh" || bad "yard_in_job no longer defaults to /proc/self/cgroup"
printf '0::/user.slice/session-1.scope\n' >"$tmp/cg.here.user"
printf '0::/user.slice/user-1000.slice/user@1000.service/yard.slice/yard-lichen.slice/yard-lichen-12-1.service\n' >"$tmp/cg.here.job"
use_cgroup() { sed -i "s|\${1:-/proc/self/cgroup}|\${1:-$1}|" "$r/tools/yard-lib.sh"; }
reset_lib() { cp "$tools/yard-lib.sh" "$r/tools/yard-lib.sh"; }
tasks=$(python3 -I -c '
import sys, tomllib
for name, t in tomllib.load(open(sys.argv[1], "rb"))["tasks"].items():
    print(name, *t["run"])
' "$root/yard.toml")
while read -r _ script _; do
  printf '#!/bin/sh\ncase $0 in /*) p=${0#%s/} ;; *) p=${0#./} ;; esac\necho "RAN $p${*:+ $*}"\n' "$r" >"$r/$script"
  chmod +x "$r/$script"
done <<<"$tasks"
(cd "$r" && git init -q . && git config user.email t@t && git config user.name t && git add -A && git commit -qm init)

use_cgroup "$tmp/cg.here.user"
d=$tmp/stubstate; mkdir -p "$d" "$tmp/stubbin"
cp "$here/fixtures/yard-stub.sh" "$tmp/stubbin/yard"; chmod +x "$tmp/stubbin/yard"
export YARD_STUB_DIR=$d YARD_STUB_REPO=$r
reset_stub() { rm -rf "$d"; mkdir -p "$d"; }
calls() { cat "$d/calls" 2>/dev/null || true; }
# m <path> <args...>: tools/managed.sh in the repo; output in $out, exit code in $rc
m() { local p=$1; shift; out=$(cd "$r" && PATH=$p bash tools/managed.sh "$@" 2>&1); rc=$?; }
WITH=$tmp/stubbin:$SYS

# --- the table of managed.sh is the `run` of every task in yard.toml ------------------------------------------------------
while read -r name script rest; do
  m "$SYS" "$name"
  script=${script#./}; want="RAN $script${rest:+ $rest}"
  [ "$rc" = 0 ] && [ "$out" = "$want" ] || bad "task $name without yard ran '$out' (rc $rc), yard.toml says '$want'"
done <<<"$tasks"
m "$SYS" affected --base origin/main
[ "$out" = "RAN check.sh --affected --base origin/main" ] || bad "extra args are not passed on directly: $out"
m "$SYS" no-such-task; [ "$rc" = 2 ] || bad "unknown task exits $rc, not 2"
m "$SYS"; [ "$rc" = 2 ] || bad "no task exits $rc, not 2"

# --- registered: yard decides, the script never runs ----------------------------------------------------------------------
reset_stub
m "$WITH" gate
[ "$rc" = 0 ] && [[ $out == *"stub: yard run gate"* ]] && [[ $out != *RAN* ]] || bad "registered gate: rc $rc: $out"
[ "$(calls)" = $'project list --json\nrun gate' ] || bad "registered gate calls: $(calls)"
reset_stub
m "$WITH" affected --base REF --dry-run
[[ "$(calls)" == *$'\nrun affected -- --base REF --dry-run' ]] || bad "extra args go after --: $(calls)"
for code in 1 2 3; do
  reset_stub; echo "$code" >"$d/run_rc"
  m "$WITH" gate
  [ "$rc" = "$code" ] || bad "yard exit $code came back as $rc"
  [[ $out != *RAN* ]] || bad "the script ran after yard exited $code: $out"
done
# exit 3 (timeout) is not green, and nothing falls back
reset_stub; echo 3 >"$d/run_rc"; m "$WITH" gate
[ "$rc" != 0 ] && [ "$(calls | grep -c '^run ')" = 1 ] || bad "timeout fell back or counted as green"
# a yard that cannot say whether the repository is registered is a failure, never a direct run
reset_stub; : >"$d/list_fail"; m "$WITH" gate
[ "$rc" = 2 ] && [[ $out != *RAN* ]] || bad "failing project list: rc $rc: $out"
# not registered: the script, no run call
reset_stub; : >"$d/unregistered"; m "$WITH" gate
[ "$rc" = 0 ] && [ "$out" = "RAN check.sh" ] && [[ "$(calls)" != *run* ]] || bad "unregistered repository: rc $rc: $out / $(calls)"
# a registration of another repository is none of ours
reset_stub; YARD_STUB_REPO=$tmp/elsewhere m "$WITH" gate
[ "$out" = "RAN check.sh" ] || bad "a project at another path counted: $out"
# a worktree belongs to the registered main checkout
reset_stub
(cd "$r" && git worktree add -q "$tmp/wt" -b wt-branch)
out=$(cd "$tmp/wt" && PATH=$WITH bash "$r/tools/managed.sh" gate 2>&1) || bad "worktree of a registered repository: $out"
(cd "$r" && git worktree remove --force "$tmp/wt")
# a missing script fails closed, with and without yard
rm "$r/check.sh"
reset_stub; m "$WITH" gate; [ "$rc" = 1 ] && [ -z "$(calls)" ] || bad "missing ./check.sh with yard: rc $rc, calls $(calls)"
m "$SYS" gate; [ "$rc" = 1 ] || bad "missing ./check.sh without yard: rc $rc"
git -C "$r" checkout -q -- check.sh
# a variable named YARD_JOB (or an inherited YARD_BIN) changes nothing: only the cgroup says "inside a job"
reset_stub; out=$(cd "$r" && YARD_JOB=7 YARD_BIN=/bin/false PATH=$WITH bash tools/managed.sh gate 2>&1); rc=$?
[ "$rc" = 0 ] && [[ $out == *"stub: yard run gate"* ]] || bad "YARD_JOB/YARD_BIN steered managed.sh: rc $rc: $out"

# inside a yard job (the cgroup says so) managed.sh runs the script and never calls yard, whatever is registered
reset_stub; reset_lib; use_cgroup "$tmp/cg.here.job"
m "$WITH" gate
[ "$rc" = 0 ] && [ "$out" = "RAN check.sh" ] && [ -z "$(calls)" ] || bad "inside a job: rc $rc: $out / calls: $(calls)"
reset_lib; use_cgroup "$tmp/cg.here.user"

# --- inside a job: read from the cgroup ---------------------------------------------------------------------------------
# shellcheck source=tools/yard-lib.sh
. "$tools/yard-lib.sh"
cg() { printf '%s\n' "$2" >"$tmp/cg.$1"; }
cg job '0::/user.slice/user-1000.slice/user@1000.service/yard.slice/yard-lichen.slice/yard-lichen-12-1.service'
cg nested '0::/user.slice/yard-x.slice/yard-x-345-2.service/sub'  # a child cgroup below the unit: not a job (shim.rs of_a_job)
cg dashes '0::/yard-my-instance-9-1.service'
cg user '0::/user.slice/user-1000.slice/session-3.scope'
cg daemon '0::/user.slice/yard-lichen.service'
cg slice '0::/yard-lichen-1-1.slice'
cg v1 $'12:cpu:/x\n1:name=systemd:/yard.slice/yard-a-3-1.service'
yard_in_job "$tmp/cg.job" || bad "a yard job's cgroup not recognised"
yard_in_job "$tmp/cg.nested" && bad "a cgroup below a job unit taken for the job itself"
yard_in_job "$tmp/cg.dashes" || bad "an instance name with dashes not recognised"
yard_in_job "$tmp/cg.v1" || bad "a v1 line not recognised"
for k in user daemon slice; do yard_in_job "$tmp/cg.$k" && bad "cgroup '$k' taken for a job"; done
yard_in_job "$tmp/none" && bad "a missing cgroup file taken for a job"
YARD_JOB=1 yard_in_job "$tmp/cg.user" && bad "YARD_JOB alone made a job"
grep -q '^if yard_in_job; then$' "$tools/managed.sh" || bad "managed.sh does not read the process's own cgroup (yard_in_job with no file)"

# --- the ELF archive after an artifact hit --------------------------------------------------------------------------------
elf() { printf 'ELF lichen-v3 %s platform esp32p4\n' "$2" >"$1"; }
export LICHEN_ELF_ARCHIVE=$tmp/elfs
out_dir=$r/target/lichen/esp32p4
hit() { # id: the restore leaves these files in target/lichen/esp32p4
  rm -rf "$out_dir"; mkdir -p "$out_dir"
  elf "$out_dir/kernel.elf" "$1"
  elf "$out_dir/kernel-check-a.elf" "$1"
  elf "$out_dir/kernel.flash.elf" "$1"
  elf "$out_dir/kernel-wifi-bench.elf" "$1"
  elf "$out_dir/kernel-old.elf" "fw-0ldbuild"
  elf "$out_dir/kernel-dirty.elf" "$1-dirty"
  printf 'x' >"$out_dir/kernel.bin"
}
id=fw-aaaa1111
reset_stub; hit "$id"; out=$(cd "$r" && LICHEN_PIN_BUILD_ID=$id PATH=$WITH bash tools/managed.sh image-esp32p4 prod 2>&1); rc=$?
got=$(ls "$LICHEN_ELF_ARCHIVE/$id" 2>/dev/null | tr '\n' ' ')
[ "$rc" = 0 ] && [ "$got" = "kernel-check-a.elf kernel.elf " ] || bad "restored ELFs archived as '$got' (rc $rc): only this build's kernels, no flash copy, no wifi-bench, none of another build"
[ -e "$LICHEN_ELF_ARCHIVE/fw-0ldbuild" ] && bad "an ELF of an older build was archived under another id"
# idempotent
snap=$(cd "$LICHEN_ELF_ARCHIVE" && find . -type f | sort | xargs sha256sum)
out=$(cd "$r" && LICHEN_PIN_BUILD_ID=$id PATH=$WITH bash tools/managed.sh image-esp32p4 prod 2>&1)
[ "$snap" = "$(cd "$LICHEN_ELF_ARCHIVE" && find . -type f | sort | xargs sha256sum)" ] || bad "archiving twice changed the archive"
# a failed run archives nothing
rm -rf "$LICHEN_ELF_ARCHIVE"; reset_stub; echo 1 >"$d/run_rc"; hit "$id"
out=$(cd "$r" && LICHEN_PIN_BUILD_ID=$id PATH=$WITH bash tools/managed.sh image-esp32p4 2>&1); rc=$?
[ "$rc" = 1 ] && [ ! -e "$LICHEN_ELF_ARCHIVE" ] || bad "a failed image run archived ELFs (rc $rc)"
# other tasks never touch the archive
reset_stub; hit "$id"; out=$(cd "$r" && LICHEN_PIN_BUILD_ID=$id PATH=$WITH bash tools/managed.sh image-qemu 2>&1)
[ ! -e "$LICHEN_ELF_ARCHIVE" ] || bad "image-qemu archived ELFs"
# archive off
reset_stub; hit "$id"; out=$(cd "$r" && LICHEN_ELF_ARCHIVE=off LICHEN_PIN_BUILD_ID=$id PATH=$WITH bash tools/managed.sh image-esp32p4 2>&1)
[ ! -e "$LICHEN_ELF_ARCHIVE" ] || bad "LICHEN_ELF_ARCHIVE=off ignored"
# the id of this commit when nothing is pinned, and the prune keeps a restored id that was old
(cd "$r" && git commit -qm more --allow-empty)
cid=$(git -C "$r" rev-parse --short=8 HEAD)
git -C "$r" diff --quiet HEAD -- . || cid=$cid-dirty
reset_stub; hit "$cid"
mkdir -p "$LICHEN_ELF_ARCHIVE"
for i in 1 2 3; do mkdir -p "$LICHEN_ELF_ARCHIVE/old$i"; touch -d "@$((1000000000 + i))" "$LICHEN_ELF_ARCHIVE/old$i"; done
mkdir -p "$LICHEN_ELF_ARCHIVE/$cid"; elf "$LICHEN_ELF_ARCHIVE/$cid/kernel.elf" "$cid"; elf "$LICHEN_ELF_ARCHIVE/$cid/kernel-check-a.elf" "$cid"; elf "$LICHEN_ELF_ARCHIVE/$cid/kernel-prev.elf" "$cid"
touch -d "@500" "$LICHEN_ELF_ARCHIVE/$cid" # the files exist already: copying over them adds no entry, so the directory stays old
out=$(cd "$r" && LICHEN_ELF_KEEP=3 PATH=$WITH bash tools/managed.sh image-esp32p4 2>&1); rc=$?
[ -f "$LICHEN_ELF_ARCHIVE/$cid/kernel.elf" ] || bad "restored ELF of this commit's id not archived ($cid): $(ls "$LICHEN_ELF_ARCHIVE")"
[ -f "$LICHEN_ELF_ARCHIVE/$cid/kernel-prev.elf" ] || bad "the prune deleted the archive of the id just restored (its directory looked old)"
[ ! -e "$LICHEN_ELF_ARCHIVE/old1" ] && [ -e "$LICHEN_ELF_ARCHIVE/old2" ] || bad "prune kept the wrong ids: $(ls "$LICHEN_ELF_ARCHIVE" | tr '\n' ' ')"

# --- build.sh and managed.sh share one archive implementation -------------------------------------------------------------
grep -q '^\. tools/archive-elf\.sh$' "$root/build.sh" || bad "build.sh does not source tools/archive-elf.sh"
grep -q 'archive_elf()' "$root/build.sh" && bad "build.sh still has an archive function of its own"
grep -q 'lichen_archive_elf "\$OUT/\$3.elf" "\$3"' "$root/build.sh" || bad "build.sh no longer archives its kernel ELFs"
( # the archive rules themselves: wifi-bench never, a name per ELF, the oldest ids pruned
  . "$tools/archive-elf.sh"
  # shellcheck disable=SC2034 # read by lichen_archive_elf
  LICHEN_BUILD_ID=fw-bbbb2222; LICHEN_ELF_ARCHIVE=$tmp/elfs2
  elf "$tmp/k.elf" fw-bbbb2222
  lichen_archive_elf "$tmp/k.elf" kernel-wifi-bench; lichen_archive_elf "$tmp/k.elf" kernel
  [ "$(ls "$tmp/elfs2/fw-bbbb2222")" = kernel.elf ]
) || bad "archive rules: wifi-bench was archived or the kernel was not"

[ "$fail" = 0 ] && echo "managed_test: ok"
exit "$fail"
