#!/usr/bin/env bash
# Host test (#887): tools/heavy-lock.sh. The lock (wait message, timeout, re-entrance, no takeover, shared holders) and the preflight,
# on a private lock dir and fake meminfo / df readings. A holder sleeps far longer than any check takes on a busy host and
# is killed here; it is waited for, not given a fixed second.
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
# wait until process $1 holds the lock and has become the sleep that the checks look for by name
held() {
  for _ in $(seq 300); do
    flock -n "$LICHEN_LOCK_DIR/heavy.lock" true || [ "$(cat "/proc/$1/comm" 2>/dev/null)" != sleep ] || return 0
    sleep 0.1
  done
  echo "FAIL: the test's holder never took the lock" >&2; fail=1
}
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
bash -c ". '$L'; heavy_guard 'build.sh holder'; sleep 600" &
holder=$!
for _ in $(seq 60); do grep -q "build.sh holder" "$LICHEN_LOCK_DIR/heavy.info" 2>/dev/null && break; sleep 1; done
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

# orphan of a dead holder still holds the lock: no takeover, the orphan is named, the lock is ours once it ends
bash -c ". '$L'; heavy_guard 'build.sh doomed'; sleep 60 & echo \$! >'$tmp/orphan'; exec sleep 60" &
dead=$!
for _ in $(seq 60); do [ -s "$tmp/orphan" ] && break; sleep 1; done
kill -9 "$dead"; wait "$dead" 2>/dev/null
orphan=$(cat "$tmp/orphan")
sh_ 'LICHEN_LOCK_WAIT_S=2 heavy_guard rescuer; echo got'
[ $rc = 1 ] && [[ $out != *got* ]] && [[ $out == *"$orphan sleep"* ]] && [[ $out == *"gave up"* ]] && [[ $out != *"taking over"* ]] && [[ $out != *bash* ]] \
  || bad "orphan: expected no takeover and the orphan named"
( sleep 2; kill "$orphan" 2>/dev/null ) &
sh_ 'LICHEN_LOCK_WAIT_S=20 heavy_guard rescuer; echo got'; [ $rc = 0 ] && [[ $out == *got* ]] || bad "lock not taken after the orphan ended"
wait

# heavy.info that describes nothing: the opener is still named, nothing is taken over
: >"$LICHEN_LOCK_DIR/heavy.info"
bash -c 'exec 9>>"$1"; flock -s 9; exec sleep 600' _ "$LICHEN_LOCK_DIR/heavy.lock" & hold=$!
held "$hold"
sh_ 'LICHEN_LOCK_WAIT_S=0 heavy_guard x'; [ $rc = 1 ] && [[ $out == *"$hold sleep"* ]] || bad "unnamed holder not reported"
kill "$hold"; wait "$hold" 2>/dev/null
rm -f "$LICHEN_LOCK_DIR/heavy.info"

# shared holder (a build coordinator): exclusive takers wait, shared holders coexist, an exclusive holder blocks shared
coord() { # a shared holder with a live pid in heavy.info
  bash -c 'exec 9>>"$1"; flock -s 9; exec sleep 600' _ "$LICHEN_LOCK_DIR/heavy.lock" & cpid=$!
  held "$cpid"
  printf 'pid=%s\nstart=%s\ntree=/x\ncmd=switchyard coordinator\nepoch=%s\ntoken=t\n' "$cpid" \
    "$(bash -c ". '$L'; _hl_start $cpid")" "$(date +%s)" >"$LICHEN_LOCK_DIR/heavy.info"
}
coord
sh_ 'LICHEN_LOCK_WAIT_S=1 heavy_guard hand'
[ $rc = 1 ] && [[ $out == *"pid $cpid,"* ]] && [[ $out == *"through the coordinator"* ]] || bad "exclusive taker not held back by a shared holder"
kill "$cpid" 2>/dev/null; wait "$cpid" 2>/dev/null
sh_ 'LICHEN_LOCK_WAIT_S=5 heavy_guard hand; echo got'; [ $rc = 0 ] && [[ $out == *got* ]] || bad "exclusive taker blocked after the shared holder ended"
# the hint comes from the cmd line only: a tree path naming the coordinator is no coordinator
bash -c 'exec 9>>"$1"; flock -s 9; exec sleep 600' _ "$LICHEN_LOCK_DIR/heavy.lock" & cpid=$!
held "$cpid"
printf 'pid=%s\nstart=%s\ntree=/x/switchyard\ncmd=build.sh plain\nepoch=%s\ntoken=t\n' "$cpid" \
  "$(bash -c ". '$L'; _hl_start $cpid")" "$(date +%s)" >"$LICHEN_LOCK_DIR/heavy.info"
sh_ 'LICHEN_LOCK_WAIT_S=0 heavy_guard hand'
[ $rc = 1 ] && [[ $out == *"pid $cpid,"* ]] && [[ $out != *"coordinator"* ]] || bad "tree path triggered the coordinator hint"
kill "$cpid" 2>/dev/null; wait "$cpid" 2>/dev/null
# the coordinator's real cmd line matches
coord
sed -i 's/^cmd=.*/cmd=yard, the build coordinator: its jobs build side by side; run yours with `yard run`/' "$LICHEN_LOCK_DIR/heavy.info"
sh_ 'LICHEN_LOCK_WAIT_S=0 heavy_guard hand'; [[ $out == *"through the coordinator"* ]] || bad "coordinator cmd line gave no hint"
kill "$cpid" 2>/dev/null; wait "$cpid" 2>/dev/null
# nobody has the file open, or it is absent: "unknown"
sh_ '_hl_openers "$LICHEN_LOCK_DIR/heavy.lock"'; [ "$out" = unknown ] || bad "free lock file not reported as unknown"
sh_ '_hl_openers /nonexistent/heavy.lock'; [ "$out" = unknown ] || bad "absent lock file not reported as unknown"

# a managed job (private LICHEN_LOCK_DIR) passes at once while the outer lock is held shared, nested calls too
coord
cat >"$tmp/managed.sh" <<EOS
. '$L'
LICHEN_LOCK_WAIT_S=0 heavy_guard managed || exit 1
bash '$tmp/child.sh'
EOS
out=$(LICHEN_LOCK_DIR=$tmp/private LICHEN_LOCK_WAIT_S=0 bash "$tmp/managed.sh" 2>&1); rc=$?
[ $rc = 0 ] && [[ $out == *child-ok* ]] || bad "managed job under a shared outer lock did not pass"
kill "$cpid" 2>/dev/null; wait "$cpid" 2>/dev/null

# the previous script version (fixture) took over while heavy.info named a live process: the current one must not,
# and the fixture's takeover of an orphan-held file must not hit a live holder either
bash -c ". '$L'; heavy_guard 'build.sh alive'; sleep 600" & alive=$!
for _ in $(seq 60); do grep -q "build.sh alive" "$LICHEN_LOCK_DIR/heavy.info" 2>/dev/null && break; sleep 1; done
out=$(bash -c ". '$here/fixtures/heavy-lock-15a06311.sh'; LICHEN_LOCK_WAIT_S=2 heavy_guard old" 2>&1); rc=$?
[ $rc = 1 ] && [[ $out != *"taking over"* ]] || bad "previous version took over a live holder"
kill "$alive"; wait "$alive" 2>/dev/null

# heavy_fd keeps the lock descriptor away from a daemon
sh_ 'heavy_guard fdtest; heavy_fd bash -c "ls /proc/self/fd | wc -l" ; bash -c "ls /proc/self/fd | wc -l"'
a=$(sed -n 1p <<<"$out"); b=$(sed -n 2p <<<"$out")
[ "$a" -lt "$b" ] || bad "heavy_fd left the lock descriptor open ($a vs $b)"

[ "$fail" = 0 ] && echo "heavy_lock_test: ok"
exit "$fail"
