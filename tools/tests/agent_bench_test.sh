#!/usr/bin/env bash
# Host test (#726): tools/agent-bench.sh, the agents' lock-gated lichen-bench wrapper. A fake HOME holds badge-logs, the
# port file and a fake lichen-bench that prints its arguments, so nothing reaches a badge.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
W=$here/../agent-bench.sh
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
export HOME=$tmp XDG_CONFIG_HOME=$tmp/.config
mkdir -p "$tmp/.local/state/lichen-orch/bin" "$tmp/.config/why2025-badge"
fake=$tmp/.local/state/lichen-orch/bin/lichen-bench
lock=$tmp/badge-logs/bench.lock
fail=0
check() { # $1 = expected exit, $2 = label, rest = wrapper args; output in $out
  local want=$1 label=$2
  shift 2
  out=$(bash "$W" "$@" 2>&1)
  local got=$?
  [ "$got" = "$want" ] || { echo "FAIL: $label: exit $got, expected $want: $out" >&2; fail=1; }
}
has() { [[ $out == *"$1"* ]] || { echo "FAIL: output lacks '$1': $out" >&2; fail=1; }; }

# no binary installed yet, no claim
check 3 "verb without a claim" 726 diag PORT mem; has "no claim"
check 0 "status free" status; has free
check 0 "claim" claim 726
check 3 "binary missing" 726 diag PORT mem; has "not installed"
printf '#!/bin/sh\necho "ARGS $*"\n' >"$fake" && chmod +x "$fake"
printf '/dev/serial/by-id/usb-Test_Badge-if00\n' >"$tmp/.config/why2025-badge/port"
# a verb under the claim: --i-hold-bench added, PORT substituted, a duplicate hold flag dropped
check 0 "deploy under the claim" 726 deploy PORT layout.txt --i-hold-bench
has "ARGS deploy --i-hold-bench /dev/serial/by-id/usb-Test_Badge-if00 layout.txt"
# the claim is bench.lock, in the form lichen-bench treats as not its own (so main's runs refuse while it stands)
grep -qE '^agent 726 [0-9]+$' "$lock" || { echo "FAIL: claim file: $(cat "$lock")" >&2; fail=1; }
grep -q '^lichen-bench ' "$lock" && { echo "FAIL: claim looks like lichen-bench's own lock" >&2; fail=1; }
# another issue: refused while the claim stands, for claims and verbs alike
check 3 "second claimer" claim 627; has "#726 holds"
check 3 "verb under another claim" 627 run PORT k.bin; has "held by 726"
check 0 "extend own claim" claim 726 90
# refusals that never reach the binary
check 3 "verb outside the allowlist" 726 c6img pack x
check 3 "efuse argument" 726 write-region PORT 0x0 burn-EFUSE.bin; has eFuses
check 3 "whole-flash restore" 726 recover PORT --backup full.bin
check 3 "bad issue" claim abc
check 3 "minutes over the max" claim 726 500
# a run in progress (flock held) blocks release and takeover
(flock 9; sleep 3) 9<"$lock" &
sleep 0.3
check 3 "release during a run" release 726; has "still holds"
wait
check 0 "release" release 726
[ -e "$lock" ] && { echo "FAIL: release left the lock" >&2; fail=1; }
# an expired claim is taken over; a live one of main is never touched
printf 'agent 627 1\n' >"$lock"
check 0 "take over expired" claim 726; has "expired claim of #627"
check 3 "release of a claim that is not yours" release 627
rm -f "$lock"
: >"$lock"
check 3 "main's empty bench.lock" claim 726; has "main holds"
check 3 "verb under main's lock" 726 diag PORT mem; has "held by main"
check 3 "release main's lock" release 726
[ -e "$lock" ] || { echo "FAIL: main's lock was removed" >&2; fail=1; }
check 0 "status main" status; has "main holds"
[ "$fail" = 0 ] && echo "agent_bench_test: ok"
exit "$fail"
