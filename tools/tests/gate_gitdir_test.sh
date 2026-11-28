#!/usr/bin/env bash
# #671: git exports GIT_DIR (and friends) to hooks, and `git -C <tmp>` does not override it, so the gate tests once
# rewrote the real repository when a push ran them. Here the suites run with GIT_DIR pointing at a SACRIFICIAL repo
# and that repo's config, refs, HEAD and index must come out unchanged; the gate scripts must also hand a clean git
# environment to the gate commands they run. Never point GIT_DIR at a real repository in this file.
set -uo pipefail
GIT_VARS=(GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR
  GIT_PREFIX GIT_QUARANTINE_PATH)
unset "${GIT_VARS[@]}" # this test may itself run inside a hook
src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
touch "$tmp/.gate-test-root"
fail() { echo "FAIL: $*" >&2; exit 1; }

s="$tmp/sacrificial"
git init -q -b main "$s"
echo one > "$s/f"; git -C "$s" add -A
git -C "$s" -c user.email=s@example.invalid -c user.name=s commit -qm sacrificial
snap() { # config, HEAD, refs, index and the worktree file list
  { cat "$s/.git/config" "$s/.git/HEAD"; git -C "$s" for-each-ref; sha256sum "$s/.git/index"; ls -A "$s"; } 2>&1
}
before=$(snap)

# the environment a hook gets: GIT_DIR and GIT_WORK_TREE (and an index file) of the sacrificial repo
hookenv() { env GIT_DIR="$s/.git" GIT_WORK_TREE="$s" GIT_INDEX_FILE="$s/.git/index" GATE_TEST_ROOT="$tmp" "$@"; }

for suite in "python3 -I $src/tools/gate/test_select.py" \
  "bash $src/tools/tests/gate_prepush_test.sh" \
  "bash $src/tools/tests/gate_legacy_stamp_test.sh" \
  "bash $src/tools/tests/gate_hook_e2e_test.sh"; do
  out=$(hookenv $suite 2>&1) || fail "'$suite' failed under a hook environment: $(tail -n 5 <<<"$out")"
  [ "$(snap)" = "$before" ] || fail "'$suite' changed the sacrificial repository: $(diff <(echo "$before") <(snap) | head -n 8)"
done

# the gate scripts clear the variables before running a gate command: a fake v3 gate records what it sees
r="$tmp/repo"
git init -q -b main "$r"
mkdir -p "$r/tools/gate" "$r/v3"
cp "$src"/tools/gate/{select.py,check.sh,prepush.sh} "$r/tools/gate/"
printf '#!/bin/sh\nexit 0\n' > "$r/v3/check.sh"; chmod +x "$r/v3/check.sh"
git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm base
base=$(git -C "$r" rev-parse HEAD)
echo x > "$r/v3/a.rs"; git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm v3
seen="$tmp/seen.log"; : > "$seen"
(cd "$r" && env GIT_DIR="$r/.git" GIT_WORK_TREE="$r" GIT_INDEX_FILE="$r/.git/index" GIT_PREFIX= GIT_COMMON_DIR="$r/.git" \
  GATE_TEST_ROOT="$tmp" GATE_CMD_V3="env | grep '^GIT_' | grep -v '^GIT_EDITOR' >> $seen; true" \
  AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" >/dev/null 2>&1) || fail "prepush.sh failed"
[ ! -s "$seen" ] || fail "a gate command saw git variables: $(tr '\n' ' ' < "$seen")"
echo "gate_gitdir_test: ok"
