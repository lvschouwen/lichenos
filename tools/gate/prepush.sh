#!/usr/bin/env bash
# PREPUSH_CHECK entry (#666), run by ~/.claude/bin/agent-pre-push for a push to a PREPUSH_BRANCHES branch when the tree
# has no whole-tree stamp. $1 = the base commit; AGENT_PREPUSH_SHA = the pushed sha (= HEAD, the hook checks that).
#
# 1. wip guard: no commit in the range may have a subject starting with "wip", any case, with or without a bracket or separator, (recoverable checkpoints, #667).
# 2. review_check.py: every code commit names an issue, and a pending or not-ok review record of that issue blocks it (#679, #807).
# 3. select.py classifies every path the range touches into the gates docs and rust (infra and unknown = all; v3 and v2 are aliases of rust, #776).
# 4. Each selected gate runs through tools/gate/check.sh in the order docs, rust; a stamped gate is free.
# With no usable base the range is "every commit not on a remote", and select.py picks all gates.
set -uo pipefail
set -f
# Nothing the pusher exports may steer the base-copy hand-over (#679): the outer run passes it to the base copy as
# positional arguments (--gate-inner <gbase> <here> <base>) and the inner run verifies them.
unset LICHEN_GATE_BASE LICHEN_PREPUSH_HERE
inner=
if [ "${1:-}" = --gate-inner ]; then
  inner=1; igbase=${2:-}; ihere=${3:-}; shift 3 2>/dev/null || exit 2
fi
base=${1:-${AGENT_PREPUSH_BASE:-}}
self=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
here=${ihere:-$self}
top=$(git rev-parse --show-toplevel) || exit 2
cd "$top" || exit 2
# Resolved the repo above with whatever the hook exported; from here on no gate may inherit it (#671): the gate tests
# and v3/check.sh run git in temp repos, and -C does not override GIT_DIR.
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them, and a -c on the push must not steer the status check (#671, #678)
sha=${AGENT_PREPUSH_SHA:-$(git rev-parse HEAD)}

# The tree snapshot comes first (#690, L4): before review_check or select run, the tree must be the pushed commit and
# clean, so no later step reads a tree that is something else; the same snapshot is compared after the gates (#680).
tree_state() {
  git rev-parse HEAD || return 1
  git status --porcelain --untracked-files=all --ignore-submodules=none -- .
}
state0=$(tree_state) || { echo "gate: cannot read the tree state; failing closed" >&2; exit 1; }
if [ "$(head -n1 <<<"$state0")" != "$sha" ] || [ "$(wc -l <<<"$state0")" -ne 1 ]; then
  echo "gate: the working tree is not the pushed commit, clean (HEAD $(head -n1 <<<"$state0" | cut -c1-12), pushed ${sha:0:12}); push refused:" >&2
  tail -n +2 <<<"$state0" | head -n 20 >&2
  exit 1
fi

# The review records are the orchestration state dir's, and a push must not point the gate at records of its own (#690,
# L3): LICHEN_ORCH_DIR is honoured only under the test-root marker rule check.sh uses for GATE_CMD_*.
case ${GATE_TEST_ROOT:-} in
  /?*) [ -f "$GATE_TEST_ROOT/.gate-test-root" ] || unset LICHEN_ORCH_DIR ;;
  *) unset LICHEN_ORCH_DIR ;;
esac

# gbase: the commit the gate's own files come from (#679, L6). The base when it is valid; with an empty or invalid base
# (force push, remote sha not fetched) the merge-base with origin/main or origin/v3, so a gate-editing commit never
# judges itself; none of them = fail closed.
gbase=
if [ -n "$base" ] && git rev-parse -q --verify "$base^{commit}" >/dev/null; then
  gbase=$base
else
  for rb in origin/main origin/v3; do
    gbase=$(git merge-base "$sha" "$rb" 2>/dev/null) && [ -n "$gbase" ] && break
    gbase=
  done
fi
if [ -z "$gbase" ]; then
  echo "gate: no valid base and no merge-base with origin/main or origin/v3, so the gate files cannot be taken from a trusted commit; failing closed" >&2
  exit 1
fi
# This script is itself a gate file (#679, M6): the pushed tree's copy must not decide whether review_check runs, so the
# base commit's copy runs instead (a base without the file is the bootstrap case and runs this one). The inner run
# must be the temp copy the outer run made (outside the repo tree) and must compute the same gbase itself.
if [ -n "$inner" ]; then
  case "$self/" in "$top"/*) echo "gate: --gate-inner from inside the repo tree; refused" >&2; exit 1 ;; esac
  [ "$igbase" = "$gbase" ] || { echo "gate: --gate-inner base does not match the computed one; refused" >&2; exit 1; }
else
  pdir=$(mktemp -d) || exit 2
  # the whole tools/gate of the base (a base copy finds select.py and check.sh next to itself), with check.sh from the
  # pushed tree as designed; a base copy that predates --gate-inner is run with the old interface (base only)
  if git archive "$gbase" tools/gate 2>/dev/null | tar -x -C "$pdir" 2>/dev/null && [ -s "$pdir/tools/gate/prepush.sh" ]; then
    cp "$here/check.sh" "$pdir/tools/gate/check.sh" 2>/dev/null || :
    if grep -q -e '--gate-inner' "$pdir/tools/gate/prepush.sh"; then
      bash "$pdir/tools/gate/prepush.sh" --gate-inner "$gbase" "$here" "$base"; rc=$?
    else
      bash "$pdir/tools/gate/prepush.sh" "$base"; rc=$?
    fi
    find "$pdir" -delete
    exit "$rc"
  fi
  find "$pdir" -delete
fi

# assume-unchanged (lowercase tag) and skip-worktree (S) entries hide local edits from git status, so the gates could
# test content that is not the pushed commit (#679, M5)
hidden=$(git ls-files -v) || { echo "gate: git ls-files failed; failing closed" >&2; exit 1; }
hidden=$(grep -E '^([a-z]|S) ' <<<"$hidden")
if [ -n "$hidden" ]; then
  echo "gate: index entries flagged assume-unchanged or skip-worktree hide local edits; clear them (git update-index --no-assume-unchanged --no-skip-worktree <path>) and push again:" >&2
  printf '%s\n' "$hidden" >&2
  exit 1
fi

# The rules judge the push, so the push must not rewrite them: when the base is valid, review_check.py, select.py and
# orchrec.py are the BASE commit's copies (a file the base lacks falls back to the pushed tree, which is only the
# bootstrap case: no gate existed to bypass). The commit that introduces a gate change is therefore judged by the old
# gate and the next push by the new one.
gdir=$(mktemp -d) || exit 2
trap 'find "$gdir" -delete' EXIT
for f in tools/gate/review_check.py tools/gate/select.py orchestration/tools/orchrec.py; do
  mkdir -p "$gdir/$(dirname "$f")"
  if git show "$gbase:$f" > "$gdir/$f" 2>/dev/null; then
    :
  else
    # the failed redirect above leaves an empty file: an absent file must stay absent (the check fails closed on it)
    find "$gdir/$f" -delete 2>/dev/null
    cp "$top/$f" "$gdir/$f" 2>/dev/null || :
  fi
done

if [ -n "$base" ] && git rev-parse -q --verify "$base^{commit}" >/dev/null; then
  subjects=$(git log --format=%s "$base..$sha")
else
  subjects=$(git log --format=%s "$sha" --not --remotes)
fi
# not through a pipe: under pipefail a grep -q that ends early would turn a match into "no match"
if grep -qiE '^[[:space:]]*\[?wip([^[:alpha:]]|$)' <<<"$subjects"; then
  echo "gate: the range has wip checkpoint commits; squash or reword them before pushing:" >&2
  printf '%s\n' "$subjects" | grep -iE '^[[:space:]]*\[?wip([^[:alpha:]]|$)' >&2
  exit 1
fi

# 2. review gate (#679, #807): code commits name an issue; an open review of it blocks; the owner override is logged
python3 -I "$gdir/tools/gate/review_check.py" "$base" "$sha" || exit 1

sel=$(python3 -I "$gdir/tools/gate/select.py" select "$base" "$sha") || { echo "gate: select.py failed" >&2; exit 1; }
gates=$(printf '%s' "$sel" | python3 -I -c 'import json,sys; print(" ".join(json.load(sys.stdin)["gates"]))') \
  || { echo "gate: unreadable selection" >&2; exit 1; }
[ -n "$gates" ] || { echo "gate: nothing selected for a non-empty push; failing closed" >&2; exit 1; }
echo "gate: range ${base:0:12}..${sha:0:12} (${AGENT_PREPUSH_REF:-?}) selects: $gates"
printf '%s' "$sel" | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
by = {}
for p, why in d["paths"].items():
    by.setdefault(why, []).append(p)
for why in sorted(by):
    ps = by[why]
    print(f"  {why}: {len(ps)} path(s), e.g. {ps[0]}")
if d.get("reason"):
    print("  " + d["reason"])'
# The gates test the working tree, so the push is only vouched for while that tree is the pushed one (state0, above).
for g in $gates; do
  "$here/check.sh" "$g" "$base" || exit 1
done
state1=$(tree_state) || { echo "gate: cannot read the tree state after the gates; failing closed" >&2; exit 1; }
if [ "$state0" != "$state1" ]; then
  echo "gate: the working tree or HEAD changed while the gates ran, so they did not test the pushed commit; push refused:" >&2
  diff <(printf '%s\n' "$state0") <(printf '%s\n' "$state1") >&2
  exit 1
fi
echo "gate: all selected gates green ($gates)"
