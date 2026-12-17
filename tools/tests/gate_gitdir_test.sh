#!/usr/bin/env bash
# #671: git exports GIT_DIR (and friends) to hooks, and `git -C <tmp>` does not override it, so the gate tests once
# rewrote the real repository when a push ran them. Here the suites run with GIT_DIR pointing at a SACRIFICIAL repo
# and that repo's config, refs, HEAD and index must come out unchanged; the gate scripts must also hand a clean git
# environment to the gate commands they run. Never point GIT_DIR at a real repository in this file.
#
# Parts (#865): every suite in each of the two environments is one part, everything after them is the part "rest".
#   gate_gitdir_test.sh            all parts, in order
#   gate_gitdir_test.sh --list     the part names, one a line (check.sh turns each into a step of its own)
#   gate_gitdir_test.sh <part>     only that part, with a sacrificial repository and a before/after snapshot of its own
# The list and the loop come from one table (SUITES x MODES), so a suite cannot be in one and not the other. The long
# suites come first: the gate starts the parts in this order and the last ones should be short.
set -uo pipefail
GIT_VARS=(GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR
  GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT)
# shellcheck disable=SC2046
unset "${GIT_VARS[@]}" $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # this test may itself run inside a hook
# what the gate scripts promise to clear: the repo-location variables (#671). GIT_EXEC_PATH and the like are
# exported to every real hook and are harmless, so the fake gate must not count them (#675).
LOC_RE='^(GIT_DIR|GIT_WORK_TREE|GIT_INDEX_FILE|GIT_OBJECT_DIRECTORY|GIT_ALTERNATE_OBJECT_DIRECTORIES|GIT_COMMON_DIR|GIT_PREFIX|GIT_QUARANTINE_PATH)='
src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
# name | command; the name is the part's name up to the mode
SUITES=(
  "gate_hook_e2e_test|bash $src/tools/tests/gate_hook_e2e_test.sh"
  "gate_prepush_test|bash $src/tools/tests/gate_prepush_test.sh"
  "gate_dirty_test|bash $src/tools/tests/gate_dirty_test.sh"
  "guard_agent_test|bash $src/tools/tests/guard_agent_test.sh"
  "v3_load_ram_test|python3 -I $src/tools/tests/v3_load_ram_test.py"
  "test_records|python3 -I $src/orchestration/tools/test_records.py"
  "gate_override_test|bash $src/tools/tests/gate_override_test.sh"
  "gate_legacy_stamp_test|bash $src/tools/tests/gate_legacy_stamp_test.sh"
  "load_ram_run_test|python3 -I $src/tools/tests/load_ram_run_test.py"
  "test_select|python3 -I $src/tools/gate/test_select.py"
)
MODES=(hookenv slotenv)
parts() { local e m; for e in "${SUITES[@]}"; do for m in "${MODES[@]}"; do echo "${e%%|*}.$m"; done; done; echo rest; }

case "${1:-}" in
  --list) parts; exit 0 ;;
  "") only= ;;
  *) only=$1
     # no pipe: grep -q leaves at the first match, and under pipefail the writer's SIGPIPE would read as "unknown"
     grep -qxF -- "$only" <<<"$(parts)" || { echo "gate_gitdir_test: unknown part '$only' (see --list)" >&2; exit 2; } ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
touch "$tmp/.gate-test-root"
export LICHEN_ORCH_DIR=$tmp/orch LICHEN_REVIEW_OVERRIDE=test # the commits here carry no review records (#679)
fail() { echo "FAIL: $*" >&2; exit 1; }

# the sacrificial repository, its linked worktree and the snapshot the suites must leave unchanged
s="$tmp/sacrificial"
setup_sacrificial() {
  git init -q -b main "$s"
  echo one > "$s/f"; git -C "$s" add -A
  git -C "$s" -c user.email=s@example.invalid -c user.name=s commit -qm sacrificial
  git -C "$s" worktree add -q "$tmp/slot" -b slotbranch # the incident's shape: git sets only GIT_DIR in a linked worktree
  before=$(snap)
  wtdir=$(echo "$s"/.git/worktrees/*)
}
snap() { # config, HEAD, refs, index, the linked worktrees' own HEAD and index, and the file lists
  { cat "$s/.git/config" "$s/.git/HEAD" "$s"/.git/worktrees/*/HEAD; git -C "$s" for-each-ref
    sha256sum "$s/.git/index" "$s"/.git/worktrees/*/index; ls -A "$s" "$tmp/slot"; } 2>&1
}

# the environments a hook gets: the plain repo (GIT_DIR, GIT_WORK_TREE, index) and a linked worktree (GIT_DIR only)
hookenv() { env GIT_DIR="$s/.git" GIT_WORK_TREE="$s" GIT_INDEX_FILE="$s/.git/index" GATE_TEST_ROOT="$tmp" "$@"; }
slotenv() { (cd "$tmp/slot" && env GIT_DIR="$wtdir" GATE_TEST_ROOT="$tmp" "$@"); }

run_suite() { # suite command, mode
  local suite=$1 mode=$2 out
  # shellcheck disable=SC2086
  out=$($mode $suite 2>&1) || fail "'$suite' failed under $mode: $(tail -n 40 <<<"$out")"
  [ "$(snap)" = "$before" ] || fail "'$suite' changed the sacrificial repository under $mode: $(diff <(echo "$before") <(snap) | head -n 8)"
}

run_rest() {
# the gate scripts clear the variables before running a gate command: a fake rust gate records what it sees
r="$tmp/repo"
git init -q -b main "$r"
mkdir -p "$r/tools/gate" "$r/kernel"
cp "$src"/tools/gate/{select.py,check.sh,prepush.sh,review_check.py} "$r/tools/gate/"
printf '#!/bin/sh\nexit 0\n' > "$r/check.sh"; chmod +x "$r/check.sh"
git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm base
base=$(git -C "$r" rev-parse HEAD)
echo x > "$r/kernel/a.rs"; git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm v3
seen="$tmp/seen.log"; ran="$tmp/ran.log"; : > "$seen"; : > "$ran"
(cd "$r" && env GIT_EXEC_PATH="$(git --exec-path)" GIT_DIR="$r/.git" GIT_WORK_TREE="$r" GIT_INDEX_FILE="$r/.git/index" GIT_PREFIX= GIT_COMMON_DIR="$r/.git" \
  GIT_CONFIG_PARAMETERS="'status.showuntrackedfiles=no'" GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.bare GIT_CONFIG_VALUE_0=true \
  GATE_TEST_ROOT="$tmp" GATE_CMD_RUST="echo ran >> $ran; env | grep -E '$LOC_RE' >> $seen; true" \
  AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" >/dev/null 2>&1) || fail "prepush.sh failed"
[ -s "$ran" ] || fail "the fake gate never ran through prepush.sh (a stamp skipped it?), so the check above proves nothing"
[ ! -s "$seen" ] || fail "a gate command saw git variables: $(tr '\n' ' ' < "$seen")"
# check.sh on its own (not only through prepush.sh) clears them as well; the run above stamped this tree, so commit
# something new first or the gate would be skipped and the test would prove nothing
echo y > "$r/kernel/b.rs"; git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm v3b
: > "$seen"; : > "$ran"
(cd "$r" && env GIT_EXEC_PATH="$(git --exec-path)" GIT_DIR="$r/.git" GIT_WORK_TREE="$r" GIT_CONFIG_PARAMETERS="'status.showuntrackedfiles=no'" GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.bare GIT_CONFIG_VALUE_0=true \
  GATE_TEST_ROOT="$tmp" GATE_CMD_RUST="echo ran >> $ran; env | grep -E '$LOC_RE' >> $seen; true" \
  bash tools/gate/check.sh rust >/dev/null 2>&1) || fail "check.sh failed"
[ -s "$ran" ] || fail "the fake gate never ran through check.sh (a stamp skipped it?)"
[ ! -s "$seen" ] || fail "check.sh handed git variables to a gate command: $(tr '\n' ' ' < "$seen")"
}

for e in "${SUITES[@]}"; do
  for m in "${MODES[@]}"; do
    if [ -z "$only" ] || [ "$only" = "${e%%|*}.$m" ]; then
      [ -d "$s" ] || setup_sacrificial
      run_suite "${e#*|}" "$m"
    fi
  done
done
if [ -z "$only" ] || [ "$only" = rest ]; then run_rest; fi
echo "gate_gitdir_test: ok${only:+ ($only)}"
