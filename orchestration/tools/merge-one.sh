#!/bin/bash
# usage: merge-one.sh <slot> <branch> <tag>   (merges into the main checkout; stops on anything unexpected)
# Logs and notes go to $SOAK_SCRATCH (default: this directory; set it to a scratch directory outside the repo).
# #776: the v2 standard-baseline and CMake-list handling is gone with those trees. A conflict in the workspace
# Cargo.toml (member lists) is union-merged by union.py when the hunks line up; every other conflict stops.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(git -C "$HERE" rev-parse --show-toplevel)" || exit 1
S="${SOAK_SCRATCH:-$HERE}"; W="$ROOT/.claude/worktrees/$1"; B="$2"; T="$3"
cd "$ROOT" || exit 1
[ -z "$(git status --porcelain)" ] || { echo "$T: main tree not clean"; exit 1; }
[ -z "$(git -C "$W" status --porcelain)" ] || { echo "$T: slot not clean"; exit 1; }
git -C "$W" rebase main >/dev/null 2>&1
for _ in 1 2 3 4 5 6; do
  git -C "$W" status -s | grep -qE '^(UU|AA)' || break
  for f in $(git -C "$W" diff --name-only --diff-filter=U); do
    case "$f" in
      Cargo.toml) python3 -I "$HERE/union.py" "$W/$f" && git -C "$W" add "$f" || { echo "$T: union failed in $f"; exit 1; };;
      *) echo "$T: UNHANDLED CONFLICT in $f"; exit 1;;
    esac
  done
  GIT_EDITOR=true git -C "$W" rebase --continue >/dev/null 2>&1
done
git -C "$W" status -sb | grep -q "^## $B" || { echo "$T: rebase did not finish"; git -C "$W" status -sb | head -3; exit 1; }
git merge --ff-only "$B" >/dev/null 2>&1 || { echo "$T: ff merge failed"; exit 1; }
~/.claude/bin/agent-check > "$S/check-main-$T.log" 2>&1; rc=$?
grep -E "tests passed|tests failed|check.sh: OK" "$S/check-main-$T.log" | tail -1
grep -q "agent-check: green" "$S/check-main-$T.log" || { echo "$T: CHECK NOT GREEN (exit $rc)"; grep -E "FAILED|error:|fail " "$S/check-main-$T.log" | head -8; exit 1; }
st="$(git status --porcelain)"
if [ -n "$st" ]; then echo "$T: unexpected tree state after the check"; git status -s | head -5; exit 1; fi
echo "$T: merged, check green, HEAD $(git rev-parse --short HEAD)"
