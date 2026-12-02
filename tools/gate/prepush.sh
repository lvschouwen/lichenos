#!/usr/bin/env bash
# PREPUSH_CHECK entry (#666), run by ~/.claude/bin/agent-pre-push for a push to a PREPUSH_BRANCHES branch when the tree
# has no whole-tree stamp. $1 = the base commit; AGENT_PREPUSH_SHA = the pushed sha (= HEAD, the hook checks that).
#
# 1. wip guard: no commit in the range may have a subject starting with "wip", any case, with or without a bracket or separator, (recoverable checkpoints, #667).
# 2. review_check.py: every code commit in the range needs an issue with an ok review record (#679).
# 3. select.py classifies every path the range touches into the gates docs, v3, v2 (infra and unknown = all).
# 4. Each selected gate runs through tools/gate/check.sh in the order docs, v3, v2; a stamped gate is free.
# With no usable base the range is "every commit not on a remote", and select.py picks all gates.
set -uo pipefail
set -f
base=${1:-${AGENT_PREPUSH_BASE:-}}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
top=$(git rev-parse --show-toplevel) || exit 2
cd "$top" || exit 2
# Resolved the repo above with whatever the hook exported; from here on no gate may inherit it (#671): the gate tests
# and v3/check.sh run git in temp repos, and -C does not override GIT_DIR.
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them, and a -c on the push must not steer the status check (#671, #678)
sha=${AGENT_PREPUSH_SHA:-$(git rev-parse HEAD)}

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
  if [ -n "$base" ] && git rev-parse -q --verify "$base^{commit}" >/dev/null && git show "$base:$f" > "$gdir/$f" 2>/dev/null; then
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
if printf '%s\n' "$subjects" | grep -qiE '^[[:space:]]*\[?wip([^[:alpha:]]|$)'; then
  echo "gate: the range has wip checkpoint commits; squash or reword them before pushing:" >&2
  printf '%s\n' "$subjects" | grep -iE '^[[:space:]]*\[?wip([^[:alpha:]]|$)' >&2
  exit 1
fi

# 2. review requirement (#679): code commits for an issue need an ok review record; the owner override is logged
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
# The gates test the working tree, so the push is only vouched for while that tree is the pushed one: HEAD and the
# porcelain status (every untracked file, submodules included, config ignored) are compared before and after (#680).
tree_state() {
  git rev-parse HEAD || return 1
  git status --porcelain --untracked-files=all --ignore-submodules=none -- . ':!dependencies.lock'
}
state0=$(tree_state) || { echo "gate: cannot read the tree state; failing closed" >&2; exit 1; }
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
