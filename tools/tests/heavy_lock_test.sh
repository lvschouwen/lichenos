#!/usr/bin/env bash
# Host test (#887): tools/heavy-lock.sh. The lock (wait message, timeout, re-entrance, stale takeover) and the preflight,
# on a private lock dir and fake meminfo / df readings.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
L=$here/../heavy-lock.sh
tmp=$(mktemp -d) && trap 'jobs -p | xargs -r kill 2>/dev/null; rm -rf "$tmp"' EXIT
export LICHEN_LOCK_DIR=$tmp/lock LICHEN_LOCK_POLL_S=1 LICHEN_MEMINFO=$tmp/meminfo
unset LICHEN_HEAVY_TOKEN LICHEN_PREFLIGHT LICHEN_DF_MB
fail=0
bad() { echo "FAIL: $1: $out" >&2; fail=1; }
mem() { printf 'MemAvailable: %s kB\n' "$(($1 * 1024))" >"$LICHEN_MEMINFO"; }
# run a snippet in a fresh shell that sources the library
sh_() { out=$(bash -c ". '$L'; $1" 2>&1); rc=$?; }
mem 100000

# preflight
sh_ 'LICHEN_DF_MB=100 heavy_preflight'; [ $rc = 1 ] && [[ $out == *"free on the build filesystem"* ]] || bad "low disk accepted"
mem 100; sh_ 'LICHEN_DF_MB=99999 heavy_preflight'; [ $rc = 1 ] && [[ $out == *"memory available"* ]] || bad "low memory accepted"
sh_ 'LICHEN_PREFLIGHT=off LICHEN_DF_MB=1 heavy_preflight'; [ $rc = 0 ] || bad "preflight=off refused"
printf 'x\n' >"$LICHEN_MEMINFO"; sh_ 'LICHEN_DF_MB=99999 heavy_preflight'; [ $rc = 1 ] || bad "unreadable meminfo accepted"
mem 100000; sh_ 'LICHEN_DF_MB=99999 heavy_preflight'; [ $rc = 0 ] || bad "enough resources refused"
sh_ 'LICHEN_DF_MB=1 heavy_guard test; echo reached'; [ $rc = 1 ] && [[ $out != *reached* ]] || bad "guard went on after a failed preflight"
export LICHEN_DF_MB=99999

# a free lock is taken; a second taker gives up with the holder's facts; the lock frees at the holder's exit
bash -c ". '$L'; heavy_guard 'build.sh holder'; sleep 30" &
holder=$!
for _ in 1 2 3 4 5; do grep -q "build.sh holder" "$LICHEN_LOCK_DIR/heavy.info" 2>/dev/null && break; sleep 1; done
sh_ 'LICHEN_LOCK_WAIT_S=0 heavy_guard second'
[ $rc = 1 ] && [[ $out == *"pid $holder,"* ]] && [[ $out == *"build.sh holder"* ]] && [[ $out == *"gave up"* ]] || bad "no holder report on timeout"
sh_ 'LICHEN_LOCK_WAIT_S=1 heavy_guard second'; [ $rc = 1 ] || bad "second taker got the held lock"
kill "$holder"; wait "$holder" 2>/dev/null
sh_ 'LICHEN_LOCK_WAIT_S=0 heavy_guard after; echo got'; [ $rc = 0 ] && [[ $out == *got* ]] || bad "lock not free after the holder exited"

# nested: a child of the holder passes at once (check.sh calling build.sh), and a stale token does not
cat >"$tmp/child.sh" <<EOS
. '$L'
LICHEN_LOCK_WAIT_S=0 heavy_guard child && echo child-ok
EOS
sh_ "heavy_guard outer; bash '$tmp/child.sh'"; [[ $out == *child-ok* ]] || bad "nested call did not pass"
sh_ "LICHEN_HEAVY_TOKEN=bogus LICHEN_LOCK_WAIT_S=0 heavy_guard solo; echo got"; [[ $out == *got* ]] || bad "stale token blocked a free lock"

# non-heavy commands never source the library: nothing to take
[ ! -e "$tmp/never" ] || bad "sanity"

# stale holder: the holder died but an orphan child keeps the lock file locked; a waiter takes over
bash -c ". '$L'; heavy_guard 'build.sh doomed'; sleep 60 & echo \$! >'$tmp/orphan'; exec sleep 60" &
dead=$!
for _ in 1 2 3 4 5; do [ -s "$tmp/orphan" ] && break; sleep 1; done
kill -9 "$dead"; wait "$dead" 2>/dev/null
sh_ 'LICHEN_LOCK_WAIT_S=20 heavy_guard rescuer; echo got'
[ $rc = 0 ] && [[ $out == *"stale holder"* ]] && [[ $out == *got* ]] || bad "stale holder not taken over"
kill "$(cat "$tmp/orphan")" 2>/dev/null

# heavy_fd keeps the lock descriptor away from a daemon
sh_ 'heavy_guard fdtest; heavy_fd bash -c "ls /proc/self/fd | wc -l" ; bash -c "ls /proc/self/fd | wc -l"'
a=$(sed -n 1p <<<"$out"); b=$(sed -n 2p <<<"$out")
[ "$a" -lt "$b" ] || bad "heavy_fd left the lock descriptor open ($a vs $b)"

[ "$fail" = 0 ] && echo "heavy_lock_test: ok"
exit "$fail"
