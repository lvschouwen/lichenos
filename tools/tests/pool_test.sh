#!/usr/bin/env bash
# tools/pool.sh (#865): a failure that is lost here leaves a stale image behind a green gate.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
tmp=$(mktemp -d); trap 'rm -rf -- "$tmp"' EXIT
fail() { echo "pool_test: FAIL: $1" >&2; exit 1; }
# run <script text>: under set -e like build.sh; prints its output, returns its status
run() { (cd "$tmp" && bash -euo pipefail -c ". '$here/pool.sh'; $1" 2>&1); }

out=$(run 'f() { echo "got $1"; }; pool f a; pool f b; pool_end; echo end') || fail "green commands end red"
[ "$(sort <<<"$out")" = $'end\ngot a\ngot b' ] || fail "output: $out"
run 'pool false; pool true; pool_end; echo end' | grep -q '^end' && fail "a failure is lost"
run 'f() { false; touch late; }; pool f; pool_end' >/dev/null && fail "set -e is off inside a command"
[ ! -e "$tmp/late" ] || fail "a command went on after its failure"
for sig in KILL TERM; do
  run "f() { kill -$sig \$BASHPID; sleep 5; }; pool f; pool_end" >/dev/null && fail "a command ended by SIG$sig passes"
done
# the failure ended long before pool_end, and wait -n saw it first
CARGO_BUILD_JOBS=1 run 'pool false; pool true; pool true; pool_end' >/dev/null && fail "a failure seen by wait -n is lost"
run 'pool true; pool_end; pool false; pool_end' >/dev/null && fail "the second round is not judged"
run 'pool_end; echo end' | grep -q '^end' || fail "an empty pool is red"
t0=$(date +%s%N); CARGO_BUILD_JOBS=4 run 'for i in 1 2 3 4; do pool sleep 0.5; done; pool_end' || fail "sleepers"
[ $((($(date +%s%N) - t0) / 1000000)) -lt 1500 ] || fail "no overlap"
CARGO_BUILD_JOBS=2 run 'f() { echo "$(jobs -rp | wc -l)" >/dev/null; sleep 0.1; }; n() { [ "$(jobs -rp | wc -l)" -le 2 ]; }; for i in 1 2 3 4 5; do pool f; n; done; pool_end' || fail "more than its places"
for bad in 0 -1 x; do CARGO_BUILD_JOBS=$bad run 'echo no' | grep -q '^no' && fail "CARGO_BUILD_JOBS=$bad accepted"; done
echo "pool_test: ok"
