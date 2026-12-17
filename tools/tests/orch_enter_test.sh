#!/usr/bin/env bash
# Host test (#900): tools/orch-enter.sh, the way build.sh and check.sh reach the coordinator. A fake HOME holds a stub
# lichen-orch that only records its arguments, and the real build.sh and check.sh run in a temp repo against stubs of
# everything else, so no build runs and the real daemon is never reached.
set -uo pipefail
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these (#671)
here=$(cd "$(dirname "$0")/../.." && pwd)
. "$here/tools/orch-enter.sh"
# The gate runs this test inside a managed job, where every entry point runs directly by design: leave the job's
# cgroup (a transient scope under the user manager) so the scripts below see an ordinary shell
if orch_in_job && [ -z "${ORCH_TEST_ESCAPED:-}" ]; then
  exec systemd-run --user --scope --quiet --setenv=ORCH_TEST_ESCAPED=1 -- bash "$0"
fi
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
export HOME=$tmp/home
mkdir -p "$HOME"
fail=0
bad() { echo "FAIL: $*" >&2; fail=1; }

# --- orch_in_job: a path part that starts with lichen-job-, from the cgroup file
cg() { printf '0::%s\n' "$1" >"$tmp/cg"; orch_in_job "$tmp/cg"; }
cg /user.slice/user-1000.slice/user@1000.service/app.slice/lichen-job-41.service || bad "a lichen-job-41 unit is not a job"
cg /user.slice/lichen-job-7.service/sub/cgroup || bad "a job's child cgroup is not a job"
cg /user.slice/user@1000.service/app.slice/tmux.service && bad "a plain unit is a job"
cg /user.slice/xlichen-job-1.service && bad "a part that merely contains the name is a job"
cg /user.slice/lichen-orchd.service && bad "the daemon's own unit is a job"
cg /lichen-jobx && bad "lichen-jobx is a job"
orch_in_job "$tmp/none" && bad "an unreadable cgroup file is a job"

# --- the real scripts in a temp repo
r=$tmp/repo
mkdir -p "$r/tools"
cp "$here/check.sh" "$here/build.sh" "$r/"
cp "$here/tools/orch-enter.sh" "$here/tools/gate-stamp.sh" "$r/tools/"
printf '#!/bin/sh\nexit 0\n' >"$r/tools/ram-target.sh"
printf 'print("plan")\n' >"$r/tools/check_affected.py"
chmod +x "$r/tools/ram-target.sh" "$r/check.sh" "$r/build.sh"
git -C "$r" init -q
git -C "$r" add -A
git -C "$r" -c user.name=t -c user.email=t@example.invalid commit -q -m init
state=$HOME/.local/state/lichen-orch
runit() { # script args...; output in $out, status in $rc
  out=$(cd "$r" && env -u LICHEN_CHECK_FORCE "$@" 2>&1)
  rc=$?
}

# no state dir (a fresh clone): the script runs by itself
runit ./check.sh --affected --dry-run
[ $rc = 0 ] && [[ $out == *plan* ]] || bad "without a state dir the plan did not run: rc=$rc $out"

# the state dir without the binary: refuse, name the installer, run nothing
mkdir -p "$state/bin"
runit ./check.sh --affected
[ $rc = 1 ] && [[ $out == *tools/orch-install.sh* ]] && [[ $out != *plan* ]] || bad "no refusal naming the installer (check): rc=$rc $out"
runit ./build.sh esp32p4 prod
[ $rc = 1 ] && [[ $out == *tools/orch-install.sh* ]] || bad "no refusal naming the installer (build): rc=$rc $out"

# the binary: exec'd with run <kind> -- args, on this tree
printf '#!/bin/sh\nprintf "ORCH %%s\\n" "$*"\n' >"$state/bin/lichen-orch"
chmod +x "$state/bin/lichen-orch"
runit ./check.sh --affected --base main
[ $rc = 0 ] && [[ $out == "ORCH run --tree $r check -- --affected --base main" ]] || bad "check was not handed over: rc=$rc $out"
runit ./build.sh esp32p4 sys-dev
[ $rc = 0 ] && [[ $out == "ORCH run --tree $r build -- esp32p4 sys-dev" ]] || bad "build was not handed over: rc=$rc $out"
runit ./check.sh
[[ $out == "ORCH run --tree $r check --" ]] || bad "the full gate was not handed over: $out"

# plans never go through it
runit ./check.sh --affected --dry-run
[[ $out == plan ]] || bad "--affected --dry-run went through the coordinator: $out"
runit ./check.sh --affected --json --dry-run
[[ $out == plan ]] || bad "--json plan went through the coordinator: $out"

# the green stamp ends the run before the coordinator is asked; LICHEN_CHECK_FORCE reruns
tree=$(git -C "$r" rev-parse 'HEAD^{tree}')
mkdir -p "$r/.git/agent-green" && touch "$r/.git/agent-green/.green-rust-$tree"
runit ./check.sh
[ $rc = 0 ] && [[ $out == *"green stamp"* ]] && [[ $out != *ORCH* ]] || bad "a stamped tree asked the coordinator: rc=$rc $out"
out=$(cd "$r" && LICHEN_CHECK_FORCE=1 ./check.sh 2>&1)
[[ $out == "ORCH run --tree $r check --" ]] || bad "LICHEN_CHECK_FORCE did not rerun through the coordinator: $out"

[ "$fail" = 0 ] && echo "orch_enter_test: OK"
exit "$fail"
