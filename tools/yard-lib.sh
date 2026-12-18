# shellcheck shell=bash
# Shared by tools/managed.sh and tools/agent-bench.sh (#901): is this tree under the `yard` build coordinator?
# Sourced, never run. The caller sets YARD_BIN (an absolute path, or empty when yard is absent) before it calls
# yard_managed; never inherit it from the environment.

# 0 when the process runs inside a yard job. Read from the cgroup (unit yard-<instance>-<job>-<attempt>.service), never
# from an environment variable: a variable can be left behind or set by hand, the cgroup cannot.
yard_in_job() { # [cgroup file, for tests]
  local f=${1:-/proc/self/cgroup} line path part
  [ -r "$f" ] || return 1
  while IFS= read -r line; do
    path=${line#*:}; path=${path#*:}
    # yard's own rule (shim.rs of_a_job): the LAST component is the job's unit; a child cgroup below it is not a job's own
    part=${path##*/}
    [[ $part =~ ^yard-.+-[0-9]+-[0-9]+\.service$ ]] && return 0
  done <"$f"
  return 1
}

# The main checkout of the repository a directory belongs to: yard registers that one, not the worktree.
yard_repo() { # dir
  local c
  c=$(git -C "$1" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || return 1
  case $c in */.git) printf '%s' "${c%/.git}" ;; *) return 1 ;; esac
}

# 0: yard is present and registered this repository. 1: no yard, or the repository is not registered: run the old way.
# 2: yard is there but could not answer (never a reason to fall back).
yard_managed() { # dir
  local repo list
  [ -n "${YARD_BIN:-}" ] && [ -x "$YARD_BIN" ] || return 1
  repo=$(yard_repo "$1") || return 1
  list=$("$YARD_BIN" project list --json) || { echo "yard: 'project list' failed; no verdict possible" >&2; return 2; }
  printf '%s' "$list" | python3 -I -c '
import json, os, sys
try:
    projects = json.load(sys.stdin)
    mine = os.path.realpath(sys.argv[1])
    sys.exit(0 if any(os.path.realpath(p["repo"]) == mine for p in projects) else 1)
except Exception:
    sys.exit(2)
' "$repo"
}
