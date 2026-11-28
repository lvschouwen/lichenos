#!/usr/bin/env bash
# PREPUSH_CHECK entry (#666), run by ~/.claude/bin/agent-pre-push for a push to a PREPUSH_BRANCHES branch when the tree
# has no whole-tree stamp. $1 = the base commit; AGENT_PREPUSH_SHA = the pushed sha (= HEAD, the hook checks that).
#
# 1. wip guard: no commit in the range may have a subject starting with "wip", any case, with or without a bracket or separator, (recoverable checkpoints, #667).
# 2. select.py classifies every path the range touches into the gates docs, v3, v2 (infra and unknown = all).
# 3. Each selected gate runs through tools/gate/check.sh in the order docs, v3, v2; a stamped gate is free.
# With no usable base the range is "every commit not on a remote", and select.py picks all gates.
set -uo pipefail
set -f
base=${1:-${AGENT_PREPUSH_BASE:-}}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
top=$(git rev-parse --show-toplevel) || exit 2
cd "$top" || exit 2
sha=${AGENT_PREPUSH_SHA:-$(git rev-parse HEAD)}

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

sel=$(python3 -I "$here/select.py" select "$base" "$sha") || { echo "gate: select.py failed" >&2; exit 1; }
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
for g in $gates; do
  "$here/check.sh" "$g" "$base" || exit 1
done
echo "gate: all selected gates green ($gates)"
