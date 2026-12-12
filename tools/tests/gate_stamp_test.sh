#!/usr/bin/env bash
# Host test (#887): tools/gate-stamp.sh. A clean tree stamps and is then found valid; any change, a forced rerun or
# a different tree is not. Runs in a private temp repo.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
S=$here/../gate-stamp.sh
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR LICHEN_CHECK_FORCE
fail=0
bad() { echo "FAIL: $1" >&2; fail=1; }
cd "$tmp" && git init -q . && git config user.email t@t && git config user.name t
echo a >f && git add f && git commit -qm one
. "$S"
gs_valid && bad "valid before any stamp"
t1=$(gs_tree)
gs_write "$t1" 1 >/dev/null; gs_valid || bad "no match after a clean stamp"
LICHEN_CHECK_FORCE=1 gs_valid && bad "forced rerun still matched"
echo b >>f; gs_valid && bad "dirty tracked change matched"; git checkout -q f
echo u >untracked; gs_valid && bad "untracked file matched"; rm untracked
git update-index --assume-unchanged f; gs_valid && bad "assume-unchanged matched"; git update-index --no-assume-unchanged f
gs_valid || bad "clean tree lost its stamp"
echo c >g && git add g && git commit -qm two; gs_valid && bad "a new tree matched the old stamp"
t2=$(gs_tree)
out=$(gs_write "$t2" 0); [[ $out == *"not stamped"* ]] || bad "dirty start stamped"
gs_valid && bad "stamped a run that started dirty"
out=$(gs_write "$t1" 1); [[ $out == *"not stamped"* ]] || bad "tree changed during the run stamped"
[ -d "$(gs_dir)" ] && [ ! -e "$(gs_dir)/.green-rust-$t2" ] || bad "stray stamp for the second tree"
exit $fail
