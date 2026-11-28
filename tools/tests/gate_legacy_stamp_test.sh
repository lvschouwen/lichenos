#!/usr/bin/env bash
# #666: tools/gate/check.sh honours the whole-tree stamps agent-check writes (v2: firmware/build, v3: v3/target) and
# its own per-gate stamps, and a bogus GATE_TEST_ROOT enables no override. Written by main: the agent guard keeps
# stamp names out of agent-written files.
set -uo pipefail
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/../gate" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
touch "$tmp/.gate-test-root"
fail() { echo "FAIL: $*" >&2; exit 1; }
r="$tmp/repo"
git init -q "$r" && git -C "$r" config user.email t@example.invalid && git -C "$r" config user.name t
mkdir -p "$r/tools/gate" "$r/v3" "$r/firmware"
cp "$here/check.sh" "$here/select.py" "$r/tools/gate/"
printf 'build/\ntarget/\n' > "$r/firmware/.gitignore"; cp "$r/firmware/.gitignore" "$r/v3/.gitignore"
printf '#!/bin/sh\nexit 0\n' > "$r/v3/check.sh"; chmod +x "$r/v3/check.sh"
git -C "$r" add -A && git -C "$r" commit -qm init
tree=$(git -C "$r" rev-parse 'HEAD^{tree}')
run() { (cd "$r" && GATE_TEST_ROOT="$1" GATE_CMD_V2="$2" GATE_CMD_V3="$2" tools/gate/check.sh "$3" 2>&1); }

# legacy v2 stamp: the gate is skipped, so a failing command never runs
mkdir -p "$r/firmware/build" && touch "$r/firmware/build/.green-$tree"
out=$(run "$tmp" false v2) || fail "legacy v2 stamp not honoured: $out"
case $out in *skipped*) ;; *) fail "v2 did not report the skip: $out" ;; esac
rm -f "$r/firmware/build/.green-$tree"

# legacy v3 stamp
mkdir -p "$r/v3/target" && touch "$r/v3/target/.green-$tree"
out=$(run "$tmp" false v3) || fail "legacy v3 stamp not honoured: $out"
rm -f "$r/v3/target/.green-$tree"

# no stamp: the (test) command runs and its failure fails the gate; success stamps per gate, the rerun is free
run "$tmp" false v2 >/dev/null && fail "failing v2 gate passed"
run "$tmp" true v2 >/dev/null || fail "passing v2 gate failed"
common=$(git -C "$r" rev-parse --path-format=absolute --git-common-dir)
[ -f "$common/agent-green/.green-v2-$tree" ] || fail "v2 gate did not stamp"
out=$(run "$tmp" false v2) || fail "per-gate stamp not honoured: $out"

# #677: a stamp for HEAD's tree must not cover uncommitted work: a dirty tree runs the gate (and stays unstamped)
echo wip > "$r/uncommitted.txt"
out=$(run "$tmp" false v2) && fail "a dirty tree reused HEAD's stamp: $out"
mkdir -p "$r/v3/target" && touch "$r/v3/target/.green-$tree"
out=$(run "$tmp" false v3) && fail "a dirty tree reused the legacy v3 stamp: $out"
rm -f "$r/v3/target/.green-$tree" "$r/uncommitted.txt"
out=$(run "$tmp" false v2) || fail "a clean tree no longer honours the stamp: $out"

# bogus or non-absolute GATE_TEST_ROOT: no override, so the real v2 command would run; prove it with v3, whose real
# command is the repo's own v3/check.sh (exit 0) while the override says false
rm -f "$common/agent-green/.green-v3-$tree"
run /nonexistent false v3 >/dev/null || fail "bogus GATE_TEST_ROOT enabled the override"
rm -f "$common/agent-green/.green-v3-$tree"
run relative false v3 >/dev/null || fail "relative GATE_TEST_ROOT enabled the override"
rm -f "$common/agent-green/.green-v3-$tree"
run / false v3 >/dev/null || fail "GATE_TEST_ROOT=/ enabled the override"
rm -f "$common/agent-green/.green-v3-$tree" "$tmp/.gate-test-root"
run "$tmp" false v3 >/dev/null || fail "a root without the marker file enabled the override"
echo "gate_legacy_stamp_test: ok"
