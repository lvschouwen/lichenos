#!/usr/bin/env bash
# Run one gate on the checked-out tree and stamp it green (#666).
#
#   tools/gate/check.sh <docs|rust|v3|v2> [BASE]
#
#   docs  `git --attr-source=BASE diff --check BASE HEAD` (a pushed .gitattributes cannot switch the check off) + the private-data scan of added doc lines (select.py scan); needs BASE
#   rust  ./check.sh (boot, kernel integration, bench, host, QEMU) through tools/managed.sh gate: `yard run gate` when yard has
#         this repository registered, ./check.sh directly otherwise; fails closed when ./check.sh or managed.sh is missing here
#   v3, v2  aliases of rust (#776): an older base's select.py still names them, and each runs the full rust gate;
#         the stamp is the rust one, so a push that selects both runs it once. Neither passes because a directory
#         is absent.
#
# A gate is skipped when its stamp exists. Stamps live in <git common dir>/agent-green: `.green-<gate>-<tree>`, and
# for docs `.green-docs-<commit>-<base12>` (that gate depends on the history of the range). The whole-tree stamp
# written by agent-check counts too: STAMP_DIR=target. The old v2 (firmware/build) and v3 (v3/target) stamp
# locations are gone with their trees (#776).
# A gate stamps only when it passed on a clean tree that did not change while it ran.
#
# Tests only: GATE_CMD_<GATE> replaces a gate command, honoured only when GATE_TEST_ROOT is set and this repo lies
# under it, so the overrides cannot skip a real gate.
set -uo pipefail
set -f
gate=${1:-}
base=${2:-}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
top=$(git rev-parse --show-toplevel) || exit 2
cd "$top" || exit 2
# Resolved the repo above with whatever the hook exported; from here on no gate may inherit it (#671): the gate tests
# and v3/check.sh run git in temp repos, and -C does not override GIT_DIR.
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them, and a -c on the push must not steer the status check (#671, #678)

requested=$gate
case $gate in
  docs|rust) ;;
  v3|v2) gate=rust ;;
  *) echo "gate: unknown gate '$gate' (docs|rust|v3|v2)" >&2; exit 2 ;;
esac

override=
case ${GATE_TEST_ROOT:-} in
  /?*)
    # Overrides come only from a marker file the test harness drops in its own temp root; nothing inherited from the
    # environment (TMPDIR included, #672) can enable them. An unresolvable root gives none (an empty root would make the
    # pattern "/"* match every repo), the repo must lie inside the root, and a repo with a remote is a real clone.
    if root=$(cd "$GATE_TEST_ROOT" 2>/dev/null && pwd -P) && [ -n "$root" ] && [ "$root" != / ] \
      && [ -f "$root/.gate-test-root" ] && remotes=$(git remote) && [ -z "$remotes" ]; then
      case "$(cd "$top" && pwd -P)/" in "$root/"?*) override=1 ;; esac
    fi
    ;;
esac
cmd_for() {
  # the override is looked up under the canonical name and under the name the caller asked for (an alias)
  local var="GATE_CMD_${1^^}" avar="GATE_CMD_${requested^^}"
  if [ -n "$override" ] && [ -n "${!var:-}" ]; then printf '%s' "${!var}"; return; fi
  if [ -n "$override" ] && [ -n "${!avar:-}" ]; then printf '%s' "${!avar}"; return; fi
  case $1 in
    rust) printf '%s' 'tools/managed.sh gate' ;; # yard when this repository is registered, ./check.sh itself otherwise (#901)
  esac
}

# The flags win over status.showUntrackedFiles, submodule.<name>.ignore and diff.ignoreSubmodules, so config cannot make
# a dirty tree look clean (#678). A git error is "not clean": the stamp is not trusted and not written.
clean() {
  local st flagged
  # assume-unchanged (lowercase tag) and skip-worktree (S) entries are invisible to status
  flagged=$(git ls-files -v) || return 1
  grep -qE '^([a-z]|S) ' <<<"$flagged" && return 1
  st=$(git status --porcelain --untracked-files=all --ignore-submodules=none -- .) || return 1
  [ -z "$st" ]
}
tree=$(git rev-parse 'HEAD^{tree}')
dir="$(git rev-parse --path-format=absolute --git-common-dir)/agent-green"
key="$gate-$tree"
if [ "$gate" = docs ]; then
  # Resolve once to a full sha and use only that, so the check here and select.py's scan judge the same base.
  if [ -z "$base" ] || ! base=$(git rev-parse -q --verify "$base^{commit}"); then
    echo "gate docs: no valid base, so the range cannot be scanned; failing closed" >&2
    exit 1
  fi
  # Keyed on the pushed commit, not the tree: the scan reads every commit's added lines, so the same tree reached
  # by another history (a leak added, then removed) must not reuse a clean stamp.
  key="docs-$(git rev-parse HEAD)-${base:0:12}"
fi
# A stamp covers HEAD's tree only: uncommitted work always runs the gate (#677).
if clean && { [ -f "$dir/.green-$key" ] \
  || { [ "$gate" = rust ] && [ -f "target/.green-$tree" ]; }; }; then
  echo "gate $gate: green stamp for tree ${tree:0:12}, skipped"
  exit 0
fi

was_clean=0; clean && was_clean=1
echo "gate $gate: running on tree ${tree:0:12}"
case $gate in
  docs)
    git --attr-source="$base" diff --check "$base" HEAD && python3 -I "$here/select.py" scan "$base" HEAD
    ;;
  rust)
    if [ -z "$override" ] && [ ! -x ./check.sh ]; then
      echo "gate $requested: ./check.sh is missing in this checkout; failing closed" >&2
      exit 1
    fi
    if [ -z "$override" ] && [ ! -x tools/managed.sh ]; then
      echo "gate $requested: tools/managed.sh is missing in this checkout; failing closed" >&2
      exit 1
    fi
    bash -c "$(cmd_for rust)"
    ;;
esac
rc=$?
if [ "$rc" -ne 0 ]; then
  echo "gate $gate: FAILED (exit $rc)" >&2
  exit "$rc"
fi
if [ "$was_clean" = 1 ] && clean && [ "$(git rev-parse 'HEAD^{tree}')" = "$tree" ]; then
  mkdir -p "$dir"
  touch "$dir/.green-$key"
  echo "gate $gate: green, stamped ${key:0:40}"
else
  echo "gate $gate: green, not stamped (the tree is dirty or changed during the run)"
fi
exit 0
