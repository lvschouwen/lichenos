#!/usr/bin/env bash
# #666, #776: tools/gate/check.sh honours the whole-tree stamp agent-check writes (target/) and its own per-gate
# stamps, the v3 and v2 names are aliases of the rust gate (one run, one stamp), an unknown gate exits 2, a missing
# ./check.sh fails closed under every name, and a bogus GATE_TEST_ROOT enables no override. The old v2
# (firmware/build) and v3 (v3/target) stamp locations are gone with their trees (#776), so they must NOT count.
# Written by main: the agent guard keeps stamp names out of agent-written files.
set -uo pipefail
PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fixtures/no-yard:$PATH"; export PATH # #901: a call to the real yard fails the suite (tripwire)
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/../gate" && pwd)
tmp=$(mktemp -d)
trap 'cd /; find "$tmp" -delete' EXIT
touch "$tmp/.gate-test-root"
fail() { echo "FAIL: $*" >&2; exit 1; }
r="$tmp/repo"
git init -q "$r" && git -C "$r" config user.email t@example.invalid && git -C "$r" config user.name t
mkdir -p "$r/tools/gate"
cp "$here/check.sh" "$here/select.py" "$r/tools/gate/"
printf 'target/\n' > "$r/.gitignore"
printf '#!/bin/sh\nexit 0\n' > "$r/check.sh"; chmod +x "$r/check.sh"
# the default rust command is tools/managed.sh gate (its own suite: managed_test); here it just runs ./check.sh, never yard (#901)
printf '#!/bin/sh\necho "$*" >> "${MANAGED_LOG:-/dev/null}"\nexec ./check.sh\n' > "$r/tools/managed.sh"; chmod +x "$r/tools/managed.sh"
git -C "$r" add -A && git -C "$r" commit -qm init
tree=$(git -C "$r" rev-parse 'HEAD^{tree}')
common=$(git -C "$r" rev-parse --path-format=absolute --git-common-dir)
run() { (cd "$r" && GATE_TEST_ROOT="$1" GATE_CMD_RUST="$2" tools/gate/check.sh "$3" 2>&1); }
# a command that records each run, to count them
count() { (cd "$r" && GATE_TEST_ROOT="$tmp" GATE_CMD_RUST="echo x >> $tmp/runs" tools/gate/check.sh "$1" >/dev/null 2>&1); }

# the whole-tree stamp agent-check writes (STAMP_DIR=target): the gate is skipped, so a failing command never runs
mkdir -p "$r/target" && touch "$r/target/.green-$tree"
out=$(run "$tmp" false rust) || fail "whole-tree stamp not honoured: $out"
case $out in *skipped*) ;; *) fail "rust did not report the skip: $out" ;; esac
out=$(run "$tmp" false v3) || fail "whole-tree stamp not honoured through the v3 alias: $out"
rm -f "$r/target/.green-$tree"

# the removed legacy stamp locations count for nothing
mkdir -p "$r/firmware/build" "$r/v3/target" && touch "$r/firmware/build/.green-$tree" "$r/v3/target/.green-$tree"
run "$tmp" false rust >/dev/null && fail "a legacy stamp location skipped the rust gate"
rm -f "$r/firmware/build/.green-$tree" "$r/v3/target/.green-$tree"

# no stamp: the (test) command runs and its failure fails the gate; success stamps once under the rust name
run "$tmp" false rust >/dev/null && fail "failing rust gate passed"
run "$tmp" false v2 >/dev/null && fail "failing gate passed through the v2 alias"
run "$tmp" true v3 >/dev/null || fail "passing gate failed through the v3 alias"
[ -f "$common/agent-green/.green-rust-$tree" ] || fail "the gate did not stamp under the rust name"
[ ! -f "$common/agent-green/.green-v3-$tree" ] && [ ! -f "$common/agent-green/.green-v2-$tree" ] || fail "an alias wrote its own stamp"
out=$(run "$tmp" false v2) || fail "the rust stamp was not honoured through the v2 alias: $out"
out=$(run "$tmp" false rust) || fail "per-gate stamp not honoured: $out"

# v3 then v2 (what an old base's selector asks for) runs the command once
rm -f "$common/agent-green/.green-rust-$tree"
count v3; count v2
[ "$(wc -l < "$tmp/runs")" = 1 ] || fail "v3 then v2 ran the gate $(wc -l < "$tmp/runs") times, want 1"

# an unknown gate name exits 2
(cd "$r" && tools/gate/check.sh nonsense >/dev/null 2>&1); [ $? = 2 ] || fail "an unknown gate did not exit 2"

# #677: a stamp for HEAD's tree must not cover uncommitted work: a dirty tree runs the gate (and stays unstamped)
echo wip > "$r/uncommitted.txt"
out=$(run "$tmp" false rust) && fail "a dirty tree reused HEAD's stamp: $out"
mkdir -p "$r/target" && touch "$r/target/.green-$tree"
out=$(run "$tmp" false rust) && fail "a dirty tree reused the whole-tree stamp: $out"
rm -f "$r/target/.green-$tree" "$r/uncommitted.txt"
out=$(run "$tmp" false rust) || fail "a clean tree no longer honours the stamp: $out"

# no ./check.sh: every name fails closed, also with a stamp-free tree (no gate passes because a path is absent)
git -C "$r" rm -q check.sh && git -C "$r" commit -qm "drop check.sh"
tree=$(git -C "$r" rev-parse 'HEAD^{tree}')
for g in rust v3 v2; do
  (cd "$r" && env -u GATE_TEST_ROOT tools/gate/check.sh "$g" >"$tmp/o" 2>&1) && fail "gate $g passed without ./check.sh"
  grep -q "check.sh is missing" "$tmp/o" || fail "gate $g: the refusal does not say why: $(cat "$tmp/o")"
done
git -C "$r" checkout -q HEAD~1 -- check.sh && git -C "$r" commit -qm "restore check.sh"
tree=$(git -C "$r" rev-parse 'HEAD^{tree}')
# no tools/managed.sh either: the rust gate fails closed instead of running something else
git -C "$r" rm -q tools/managed.sh && git -C "$r" commit -qm "drop managed.sh"
(cd "$r" && env -u GATE_TEST_ROOT tools/gate/check.sh rust >"$tmp/o" 2>&1) && fail "rust gate passed without tools/managed.sh"
grep -q "managed.sh is missing" "$tmp/o" || fail "the refusal for a missing managed.sh does not say why: $(cat "$tmp/o")"
git -C "$r" checkout -q HEAD~1 -- tools/managed.sh && git -C "$r" commit -qm "restore managed.sh"
tree=$(git -C "$r" rev-parse 'HEAD^{tree}')

# bogus or non-absolute GATE_TEST_ROOT: no override, so the real command (the repo's own ./check.sh, exit 0) runs
# while the override says false
for bad in /nonexistent relative /; do
  rm -f "$common/agent-green/.green-rust-$tree"
  rm -f "$tmp/managed.log"
  MANAGED_LOG=$tmp/managed.log run "$bad" false rust >/dev/null || fail "GATE_TEST_ROOT=$bad enabled the override"
  [ "$(cat "$tmp/managed.log" 2>/dev/null)" = gate ] || fail "the default rust gate is not 'tools/managed.sh gate': $(cat "$tmp/managed.log" 2>/dev/null)"
done
rm -f "$common/agent-green/.green-rust-$tree" "$tmp/.gate-test-root"
run "$tmp" false rust >/dev/null || fail "a root without the marker file enabled the override"
echo "gate_legacy_stamp_test: ok"
