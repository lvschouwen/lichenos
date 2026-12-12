#!/usr/bin/env bash
# The full-gate stamp (#887), sourced by check.sh. A green full ./check.sh on a clean, unchanged tree stamps
# `.green-rust-<tree sha>` in <git common dir>/agent-green: the file tools/gate/check.sh (pre-push) reads, shared by
# main and every worktree. The same tree is never gated twice: a later ./check.sh or push finds the stamp and stops.
# LICHEN_CHECK_FORCE=1 reruns anyway. Dirty trees (tracked changes, untracked files, assume-unchanged entries) never
# match and never stamp, the same rules as tools/gate/check.sh.

gs_clean() {
  local flagged st
  flagged=$(git ls-files -v) || return 1
  grep -qE '^([a-z]|S) ' <<<"$flagged" && return 1
  st=$(git status --porcelain --untracked-files=all --ignore-submodules=none -- .) || return 1
  [ -z "$st" ]
}
gs_tree() { git rev-parse 'HEAD^{tree}'; }
gs_dir() { printf '%s/agent-green' "$(git rev-parse --path-format=absolute --git-common-dir)"; }

# 0 when this clean tree already has a green full-gate stamp and no rerun is forced
gs_valid() {
  [ -z "${LICHEN_CHECK_FORCE:-}" ] || return 1
  gs_clean || return 1
  [ -f "$(gs_dir)/.green-rust-$(gs_tree)" ]
}

# gs_write <tree sha at the start of the run> <tree was clean at the start: 1|0>
gs_write() {
  [ "$2" = 1 ] && gs_clean && [ "$(gs_tree)" = "$1" ] || { echo "check.sh: green, not stamped (the tree was or became dirty)"; return 0; }
  mkdir -p "$(gs_dir)" && touch "$(gs_dir)/.green-rust-$1" && echo "check.sh: stamped tree ${1:0:12}"
}
