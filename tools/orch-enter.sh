#!/usr/bin/env bash
# The entry of build.sh and check.sh into the host coordinator (#900), sourced after `cd` to the tree:
#
#   . tools/orch-enter.sh; orch_enter build|check "$@"
#
# - Already inside a managed job (a path part `lichen-job-*` in this process's cgroup): returns, the script runs
#   directly. The cgroup cannot be inherited by accident or set by hand, unlike a variable: no token, no environment.
# - lichen-orch installed ($HOME/.local/state/lichen-orch/bin/lichen-orch): exec it, `run <kind> -- "$@"` on this tree.
#   It queues, budgets and names the work, then runs this same script again inside a job, where the line above applies.
# - The state dir exists but the binary does not: refuses and names tools/orch-install.sh (never builds unmanaged on a
#   managed host).
# - No state dir (a fresh clone, the public): returns, the script runs directly; there is nothing to coordinate with.

# 0 when the cgroup file (default: this process's) puts the process under a lichen-job-* unit
orch_in_job() {
  local path
  path=$(sed -n 's/^0:://p' "${1:-/proc/self/cgroup}" 2>/dev/null) || return 1
  case "$path/" in */lichen-job-*) return 0 ;; esac
  return 1
}

orch_enter() { # build|check args...
  local kind=$1 state=$HOME/.local/state/lichen-orch
  shift
  orch_in_job && return 0
  if [ -x "$state/bin/lichen-orch" ]; then
    exec "$state/bin/lichen-orch" run --tree "$PWD" "$kind" -- "$@"
  fi
  if [ -d "$state" ]; then
    echo "$kind: lichen-orch is not installed on this host: main runs tools/orch-install.sh" >&2
    exit 1
  fi
  return 0
}
