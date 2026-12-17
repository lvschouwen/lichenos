# shellcheck shell=bash
# Run commands side by side in a script under `set -e` (#865), sourced by build.sh; test: tools/tests/pool_test.sh.
#
#   pool <cmd...>   start one; waits for a free place first ($CARGO_BUILD_JOBS, else the number of CPUs)
#   pool_end        wait for all of them; ends the script with 1 when any of them failed or was killed
#
# Every pid is waited for by itself: a plain `wait` drops the statuses, and a trap inside the command does not run when
# the command is killed.
POOL=${CARGO_BUILD_JOBS:-$(nproc)}
[[ $POOL =~ ^[1-9][0-9]*$ ]] || { echo "CARGO_BUILD_JOBS must be a number above 0, not '$POOL'" >&2; exit 2; }
POOL_PIDS=()
pool() {
  while [ "$(jobs -rp | wc -l)" -ge "$POOL" ]; do wait -n || true; done # the status is kept for pool_end
  ("$@") &
  POOL_PIDS+=($!)
}
pool_end() {
  local p bad=0
  for p in "${POOL_PIDS[@]}"; do wait "$p" || bad=1; done
  POOL_PIDS=()
  [ "$bad" = 0 ] || { echo "$0: a step of the pool failed, see above" >&2; exit 1; }
}
