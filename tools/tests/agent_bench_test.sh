#!/usr/bin/env bash
# Host test (#726): tools/agent-bench.sh, the agents' lock-gated lichen-bench wrapper. A fake HOME holds badge-logs, the
# port file and a fake lichen-bench that prints its arguments, so nothing reaches a badge.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
W=$here/../agent-bench.sh
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
export HOME=$tmp XDG_CONFIG_HOME=$tmp/.config
# #901: the wrapper holds the yard lease on the badge when yard is on PATH. This suite never reaches the real coordinator:
# its first part runs with a PATH that holds no yard (checked here), the yard cases at the end put a stub first.
PATH=/usr/local/bin:/usr/bin:/bin
if command -v yard >/dev/null; then echo "agent_bench_test: a yard is installed in $PATH; cannot prove the cases without yard" >&2; exit 1; fi
mkdir -p "$tmp/.local/state/lichen-orch/bin" "$tmp/.config/why2025-badge"
fake=$tmp/.local/state/lichen-orch/bin/lichen-bench
lock=$tmp/badge-logs/bench.lock
cd "$tmp" || exit 1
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
seal() { sha256sum <"$fake" | cut -d' ' -f1 >"$fake.source"; }
check 3 "binary without a .source" 726 diag PORT mem; has "does not match"
seal
# a verb under the claim: --i-hold-bench added, PORT substituted, a duplicate hold flag dropped
check 0 "deploy under the claim" 726 deploy PORT layout.txt --i-hold-bench
has "ARGS deploy --i-hold-bench /dev/serial/by-id/usb-Test_Badge-if00 $tmp/layout.txt"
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
check 3 "backup= form" 726 recover PORT --backup=full.bin
# H1: paths stay in a slot or a temp dir; outputs never go over the binary, a hook, config or the lock
check 3 "output over the binary" 726 read-region PORT 0x0 0x1000 "$fake"; has outside
check 3 "output into a hook" 726 read-region PORT 0x0 0x1000 "$here/../../.claude/hooks/guard-badge.sh"; has outside
check 3 "--log into the home dir" 726 run PORT k.bin --log=/home/x/.bashrc; has outside
check 3 "a raw device path" 726 diag /dev/ttyACM0 mem; has outside
ln -s "$fake" "$tmp/innocent.bin"
check 3 "a symlink in tmp to the binary" 726 read-region PORT 0x0 0x1000 "$tmp/innocent.bin"; has outside
mkdir -p "$tmp/slot/.claude/hooks" && : >"$tmp/slot/.claude/settings.json"
check 3 "a slot's own hooks dir" 726 read-region PORT 0x0 0x1000 "$tmp/slot/.claude/hooks/x.sh"; has outside
check 3 "a slot's own settings" 726 read-region PORT 0x0 0x1000 "$tmp/slot/.claude/settings.json"; has outside
check 3 "output into the lock dir" 726 run PORT k.bin --log "$tmp/badge-logs/x.log"; has outside
check 0 "outputs in tmp pass" 726 read-region PORT 0x0 0x1000 "$tmp/out.bin" --log "$tmp/r.log"
has "ARGS read-region --i-hold-bench /dev/serial/by-id/usb-Test_Badge-if00 0x0 0x1000 $tmp/out.bin --log $tmp/r.log"
check 0 "a slot target linked into RAM" 726 read-region PORT 0x0 0x1000 "/dev/shm/lichen-build-$UID/wt-9/root/out.bin"
check 3 "the main checkout's RAM target" 726 read-region PORT 0x0 0x1000 "/dev/shm/lichen-build-$UID/why2025-badge/root/out.bin"; has outside
check 3 "elsewhere in /dev/shm" 726 read-region PORT 0x0 0x1000 /dev/shm/out.bin; has outside
check 0 "plain words pass" 726 diag PORT mem
# L8: a key=value with a dot is not a path; the run dir is removed after the run
check 0 "key=value untouched" 726 run PORT k.bin --config build=fw.x
has "--config build=fw.x"
check 0 "run --send passes the quoted word" 726 run PORT k.bin --slot ota_0 --send "svckill 4" --reply-timeout 10; has "svckill 4"
# #800: an image past the load-ram bound is refused before lichen-bench runs; one under it passes
python3 - "$tmp" <<'PY'
import struct, sys
def img(path, end):
    seg = end - 0x4FF01000
    d = bytearray([0xE9, 1, 0, 0]) + struct.pack("<I", 0x4FF01000) + bytes(16)
    d += struct.pack("<II", 0x4FF01000, seg) + bytes(seg)
    open(path, "wb").write(bytes(d))
img(sys.argv[1] + "/over.bin", 0x4FF38FC0 + 4)
img(sys.argv[1] + "/under.bin", 0x4FF38FC0)
PY
# #747: a value after --require is a row id; anything else keeps the path rule
check 0 "--require row id" 726 load-ram PORT --require irq.sweep --require low.load "$tmp/under.bin"
has "--require irq.sweep --require low.load"
check 0 "--require=row id" 726 load-ram PORT --require=irq.sweep "$tmp/under.bin"; has "--require=irq.sweep"
check 0 "--require star is no row id" 726 load-ram PORT --require "irq.*" "$tmp/under.bin"; has "--require $tmp/irq.*"
# enough ../ to reach / from $tmp at any depth (check.sh puts it under a private TMPDIR, #819)
esc=$(sed 's|/[^/]*|../|g' <<<"$tmp")etc
check 3 "--require ../../etc/x" 726 load-ram PORT --require "$esc/x"; has outside
check 3 "--require=../../etc/x" 726 load-ram PORT "--require=$esc/x"; has outside
check 3 "--require with a slash" 726 load-ram PORT --require /etc/a.b; has outside
check 3 "--require=/etc/x.y" 726 load-ram PORT --require=/etc/x.y; has outside
check 3 "--require leading dot" 726 load-ram PORT --require "$esc/.x.y"; has outside
# not row-id shaped after --require: the path rule resolves it as before (here into the run's cwd)
check 0 "--require uppercase is a path" 726 load-ram PORT --require Irq.sweep "$tmp/under.bin"; has "--require $tmp/Irq.sweep"
check 0 "--require .hid.x is a path" 726 load-ram PORT --require .hid.x "$tmp/under.bin"; has "--require $tmp/.hid.x"
# a row-id-shaped value elsewhere is still a path
check 0 "row id shape outside --require" 726 load-ram PORT irq.sweep "$tmp/under.bin"; has "$tmp/irq.sweep"
check 0 "row id shape after --log" 726 run PORT k.bin --log irq.sweep; has "--log $tmp/irq.sweep"
check 3 "row id shape outside, escaping" 726 load-ram PORT "$esc/x.y"; has outside
check 0 "second value after a row id is a path" 726 load-ram PORT --require irq.sweep low.load "$tmp/under.bin"; has "irq.sweep $tmp/low.load"
check 0 "flag between --require and id" 726 load-ram PORT --require --log irq.sweep "$tmp/under.bin"; has "--log $tmp/irq.sweep"
# #850: a dotted settings key or a storage path after --send is a console word, handed over as given; nothing else is
check 0 "--send setting key" 726 run PORT --reset-only --send "setting get display.brightness"
has "--send setting get display.brightness"
check 0 "--send storage path" 726 run PORT --reset-only --send "fs sum /sys/a.bin"; has "--send fs sum /sys/a.bin"
check 0 "--send storage remove" 726 run PORT --reset-only --send "fs rm /apps/hello/app.elf"; has "--send fs rm /apps/hello/app.elf"
check 0 "--send C6 bundle on the card" 726 run PORT --reset-only --send "c6up sd /c6/fw.c6img"; has "--send c6up sd /c6/fw.c6img"
check 0 "--send P4 update from the card" 726 run PORT --reset-only --send "p4up sd /up/kernel.slot.bin" --send "p4up c6 sd /up/fw.c6img"; has "--send p4up sd /up/kernel.slot.bin --send p4up c6 sd /up/fw.c6img"
check 0 "--send C6 words without a path" 726 run PORT --reset-only --send "c6up upload" --send "c6up status"; has "--send c6up upload --send c6up status"
check 3 "--send other path" 726 run PORT --reset-only --send /etc/x.y; has outside
check 0 "--send setting with a slash is a path" 726 run PORT --send "setting get a/b"; has "--send $tmp/setting get a/b"
check 0 "setting words without --send are paths" 726 run PORT --log "setting get a.b"; has "--log $tmp/setting get a.b"
check 3 "load-ram image past the bound" 726 load-ram PORT "$tmp/over.bin"; has "outside the loaded window"
check 0 "load-ram image under the bound" 726 load-ram PORT "$tmp/under.bin" --timeout 5; has "ARGS load-ram"
check 0 "other verbs skip the load-ram check" 726 run PORT "$tmp/over.bin"
check 0 "set-trial is a verb under the claim (#797)" 726 set-trial PORT --slot kernel_b --sha 0123abcd --image "$tmp/under.bin"; has "ARGS set-trial"
check 0 "scenario is a verb under the claim (#809)" 726 scenario c6-link PORT --image "$tmp/under.bin" --slot kernel_b; has "ARGS scenario"
check 0 "screenshot is a verb under the claim (#916)" 726 screenshot PORT /tmp/shot.png --scale 2; has "ARGS screenshot"
check 3 "scenario: an over-bound --ram-image is refused" 726 scenario c6-link PORT --ram-image "$tmp/over.bin"; has "outside the loaded window"
check 3 "scenario: an over-bound --ram-image=path is refused" 726 scenario c6-link PORT "--ram-image=$tmp/over.bin"; has "outside the loaded window"
check 3 "scenario: trailing --ram-image" 726 scenario c6-link PORT --ram-image; has "needs a file"
check 3 "scenario: empty --ram-image=" 726 scenario c6-link PORT --ram-image=; has "existing image file"
check 3 "scenario: --ram-image of a missing file" 726 scenario c6-link PORT --ram-image "$tmp/nope.bin"; has "existing image file"
check 3 "scenario: --ram-image= of a missing file" 726 scenario c6-link PORT "--ram-image=$tmp/nope.bin"; has "existing image file"
check 3 "scenario: --ram-image followed by a flag" 726 scenario c6-link PORT --ram-image --log x.log; has "existing image file"
check 3 "scenario: a bare-name --ram-image is no resolved path" 726 scenario c6-link PORT --ram-image under; has "resolved absolute"
check 0 "scenario: the binary gets the absolute path" 726 scenario c6-link PORT --ram-image ./under.bin; has "$tmp/under.bin"
check 0 "scenario: an in-bound --ram-image= passes" 726 scenario c6-link PORT "--ram-image=$tmp/under.bin"; has "ARGS scenario"
check 0 "scenario: an in-bound --ram-image passes" 726 scenario c6-link PORT --ram-image "$tmp/under.bin"; has "ARGS scenario"
check 0 "scenario: a slot --image is not window-checked" 726 scenario c6-link PORT --image "$tmp/over.bin" --slot kernel_b
check 3 "--timeout value before an over-bound image" 726 load-ram PORT --timeout 30 "$tmp/over.bin"; has "outside the loaded window"
check 3 "--require id before an over-bound image" 726 load-ram PORT --require x.y "$tmp/over.bin"; has "outside the loaded window"
check 3 "an over-bound image first, then options" 726 load-ram PORT "$tmp/over.bin" --follow; has "outside the loaded window"
check 3 "a non-existent image" 726 load-ram PORT "$tmp/nope.bin"; has "no image file"
check 3 "no image at all" 726 load-ram PORT --follow; has "no image file"
# M3: a hard link into tmp (or a slot) to the binary or a hook passes realpath, so it is refused by link count
# (M4: also cargo's hard-linked release outputs as inputs): the binary gets a private copy, never the linked inode
ln "$fake" "$tmp/hard.bin"
cp "$fake" "$tmp/fake.before"
check 0 "a hard link is passed as a copy" 726 read-region PORT 0x0 0x1000 "$tmp/hard.bin"
[[ $out == *"/tmp/agent-bench."*"/linked."*"/hard.bin"* ]] || { echo "FAIL: hard link not replaced by a copy: $out" >&2; fail=1; }
[[ $out == *" $tmp/hard.bin"* ]] && { echo "FAIL: the linked path reached the binary: $out" >&2; fail=1; }
# #728: what the run writes there arrives under the name the caller gave; the file's other name keeps what it had
cp "$fake" "$tmp/fake.keep"
two() { rm -f "$tmp/$1" "$tmp/$1.other"; echo before >"$tmp/$1" && ln "$tmp/$1" "$tmp/$1.other"; } # a file with two names
runs() { printf '#!/bin/sh\nfor a; do :; done\n%s\n' "$1" >"$fake"; seal; } # in the run $a is the last argument
holds() { [ "$(cat "$tmp/$1" 2>&1)" = "$2" ] || { echo "FAIL: $1 holds '$(cat "$tmp/$1" 2>&1)', expected '$2'" >&2; fail=1; }; }
two region.bin
runs 'echo after >"$a"'
check 0 "an output with two names" 726 read-region PORT 0x0 0x1000 "$tmp/region.bin"
holds region.bin after; holds region.bin.other before
[ "$(stat -c %a "$tmp/region.bin")" = "$(stat -c %a "$tmp/region.bin.other")" ] || { echo "FAIL: the output has another mode" >&2; fail=1; }
# one file as two arguments, the last one written
two region.bin
check 0 "a file given twice" 726 read-region PORT "$tmp/region.bin" "$tmp/region.bin"
holds region.bin after
# a copy that the run only read never goes back: a build may have replaced the file meanwhile, or removed it
two image.bin
runs "rm $tmp/image.bin; echo newer >$tmp/image.bin"
check 0 "an input replaced during the run" 726 write-region PORT 0x10000 "$tmp/image.bin"
holds image.bin newer
two image.bin
runs "rm $tmp/image.bin"
check 0 "an input removed during the run" 726 write-region PORT 0x10000 "$tmp/image.bin"
[ -e "$tmp/image.bin" ] && { echo "FAIL: a removed input came back" >&2; fail=1; }
# a link to a directory that took the name is replaced, never followed
two region.bin; mkdir "$tmp/dir"
runs "echo after >\"\$a\"; rm $tmp/region.bin; ln -s $tmp/dir $tmp/region.bin"
check 0 "an output whose name became a link" 726 read-region PORT 0x0 0x1000 "$tmp/region.bin"
holds region.bin after
[ -z "$(ls -A "$tmp/dir")" ] || { echo "FAIL: the output went into the directory behind the link" >&2; fail=1; }
# no place for it any more: the run fails, keeps the output and says where
mkdir "$tmp/gone" && two gone/region.bin
runs "echo after >\"\$a\"; rm -r $tmp/gone"
check 1 "an output without a place" 726 read-region PORT 0x0 0x1000 "$tmp/gone/region.bin"; has "could not be written"
kept=$(sed -n 's/.* wrote is in //p' <<<"$out")
[[ $kept == /tmp/agent-bench.*/unsaved.* ]] && [ "$(cat "$kept/region.bin")" = after ] && rm -r -- "${kept%/unsaved.*}" ||
  { echo "FAIL: the output was not kept: $out" >&2; fail=1; }
cp "$tmp/fake.keep" "$fake"; seal
cmp -s "$fake" "$tmp/fake.before" || { echo "FAIL: the binary changed" >&2; fail=1; }
rm -f "$tmp/hard.bin" "$tmp/fake.before"
# soak (#663): its --out is a directory, there again when a stopped run goes on; nowhere else is a directory a path
check 0 "soak into a new directory" 726 soak PORT --hours 1 --no-app --out "$tmp/soak/1"; has "--out $tmp/soak/1"
mkdir -p "$tmp/soak/1" && : >"$tmp/soak/1/samples.jsonl"
check 0 "soak goes on in its directory" 726 soak PORT --hours 1 --no-app --out "$tmp/soak/1"; has "--out $tmp/soak/1"
check 0 "the same with an equals sign" 726 soak PORT --hours 1 "--out=$tmp/soak/1"; has "--out=$tmp/soak/1"
check 0 "a bare name is a directory here, not in the run dir" 726 soak PORT --hours 1 --out soak1; has "--out $tmp/soak1"
check 0 "soak for a part of an hour" 726 soak PORT --hours 0.17 --out "$tmp/soak/1"; has "--hours 0.17"
check 0 "the same with an equals sign" 726 soak PORT --hours=0.17 --out "$tmp/soak/1"; has "--hours=0.17"
check 0 "that number is a path for another option" 726 soak PORT --hours 1 --limits 0.17 --out "$tmp/soak/1"; has "--limits $tmp/0.17"
check 3 "soak into the home dir" 726 soak PORT --hours 1 --out /home/x/soak; has outside
check 3 "soak with a directory for its limits" 726 soak PORT --hours 1 --limits "$tmp/soak/1" --out "$tmp/soak/2"; has "not a regular file"
check 3 "a directory for another verb" 726 run PORT k.bin --log "$tmp/soak/1"; has "not a regular file"
ln "$tmp/soak/1/samples.jsonl" "$tmp/soak/second-name"
check 3 "soak into a file with a second name" 726 soak PORT --hours 1 --out "$tmp/soak/1"; has "file of its own"
rm "$tmp/soak/1/samples.jsonl" && ln -s "$fake" "$tmp/soak/1/samples.jsonl"
check 3 "soak through a link" 726 soak PORT --hours 1 --out "$tmp/soak/1"; has "file of its own"
mkfifo "$tmp/fifo.bin"
check 3 "a fifo as output" 726 read-region PORT 0x0 0x1000 "$tmp/fifo.bin"; has "not a regular file"
printf 'x' >"$tmp/plain.bin"
check 0 "an existing plain file passes" 726 write-region PORT 0x10000 "$tmp/plain.bin"
# TMPDIR is not an allowed root
TMPDIR=$tmp/.config check 3 "TMPDIR is no root" 726 run PORT k.bin --log "$tmp/.config/x.log"; has outside
# a refusal after the run dir exists leaves no run dir behind (#819; another wrapper run at the same instant could add one)
runs0=$(compgen -G '/tmp/agent-bench.*' | sort)
check 3 "refused path" 726 run PORT k.bin --log "$tmp/.config/x.log"; has outside
runs1=$(compgen -G '/tmp/agent-bench.*' | sort)
left=$(comm -13 <(printf '%s\n' "$runs0") <(printf '%s\n' "$runs1"))
[ -z "$left" ] || { echo "FAIL: a refusal left its run dir: $left" >&2; fail=1; }
# a bare name runs from a fresh temp dir, not the caller's cwd; relative paths reach the binary canonical
printf '#!/bin/sh\necho "ARGS $*"; echo "CWD $PWD"\n' >"$fake"
check 3 "binary changed after install" 726 diag PORT mem; has "does not match"
seal
mkdir -p "$tmp/slot/sub" && cd "$tmp/slot/sub" || exit 1
check 0 "bare name" 726 read-region PORT 0x0 0x1000 out
[[ $out == *"CWD $tmp/slot/sub"* ]] && { echo "FAIL: ran in the caller's cwd: $out" >&2; fail=1; }
rundir=$(sed -n 's/^CWD //p' <<<"$out")
[[ $rundir == /tmp/agent-bench.* ]] || { echo "FAIL: run dir: $rundir" >&2; fail=1; }
[ -e "$rundir" ] && { echo "FAIL: run dir left behind: $rundir" >&2; fail=1; }
check 0 "relative path made canonical" 726 run PORT ../k.bin --log=./r.log
has "ARGS run --i-hold-bench /dev/serial/by-id/usb-Test_Badge-if00 $tmp/slot/k.bin --log=$tmp/slot/sub/r.log"
cd "$tmp" || exit 1
# a bad port file is refused before anything runs
cp "$tmp/.config/why2025-badge/port" "$tmp/port.good"
printf '/etc/passwd\n' >"$tmp/.config/why2025-badge/port"
check 3 "bad port file" 726 diag PORT mem; has "no valid port"
cp "$tmp/port.good" "$tmp/.config/why2025-badge/port"
check 3 "bad issue" claim abc
check 3 "minutes over the max" claim 726 500
# a run in progress (flock held) blocks release and takeover
(flock 9; sleep 3) 9<"$lock" &
sleep 0.3
check 3 "release during a run" release 726; has "still holds"
wait
check 0 "release" release 726
# an own expired claim: verbs refuse, a fresh claim takes it back
printf 'agent 726 1\n' >"$lock"
check 3 "own expired claim" 726 diag PORT mem; has expired
check 0 "reclaim own expired" claim 726
check 0 "release again" release 726
[ -e "$lock" ] && { echo "FAIL: release left the lock" >&2; fail=1; }
# an expired claim is taken over; a live one of main is never touched
printf 'agent 627 1\n' >"$lock"
check 0 "take over expired" claim 726; has "expired claim of #627"
check 3 "release of a claim that is not yours" release 627
# L2: a stale lichen-bench lock (its run died, flock free) is taken over; a live one is not
printf 'lichen-bench 4242\n' >"$lock"
check 3 "verb under a lichen-bench lock" 726 diag PORT mem; has "held by run"
(flock 9; sleep 3) 9<"$lock" &
sleep 0.3
check 3 "live lichen-bench run" claim 726
wait
check 0 "stale lichen-bench lock taken over" claim 726; has "stale lichen-bench"
grep -qE '^agent 726 [0-9]+$' "$lock" || { echo "FAIL: takeover content: $(cat "$lock")" >&2; fail=1; }
rm -f "$lock"
: >"$lock"
check 3 "main's empty bench.lock" claim 726; has "main holds"
check 3 "verb under main's lock" 726 diag PORT mem; has "held by main"
check 3 "release main's lock" release 726
[ -e "$lock" ] || { echo "FAIL: main's lock was removed" >&2; fail=1; }
check 0 "status main" status; has "main holds"

# --- the yard lease (#901): a claim also holds the lease `badge` as bench-<issue>; the file stays the truth ---------------
repo=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir) && repo=${repo%/.git}
d=$tmp/stub && mkdir -p "$d" "$tmp/stubbin" && cp "$here/fixtures/yard-stub.sh" "$tmp/stubbin/yard" && chmod +x "$tmp/stubbin/yard"
export YARD_STUB_DIR=$d YARD_STUB_REPO=$repo YARD_STUB_LOCK=$lock
BASEPATH=$PATH
reset_stub() { rm -rf "$d"; mkdir -p "$d"; rm -f "$lock"; PATH=$tmp/stubbin:$BASEPATH; }
calls() { cat "$d/calls" 2>/dev/null; }
ncalls() { calls | grep -c "$1" || true; }
held() { grep -c " $1 held$" "$d/leases" 2>/dev/null || true; }
nofile() { [ -e "$lock" ] && { echo "FAIL: $1: the claim file is there: $(cat "$lock")" >&2; fail=1; }; return 0; }

reset_stub
check 0 "claim with yard" claim 726 30
[ "$(ncalls '^lease acquire badge --as bench-726 --for 30m ')" = 1 ] || { echo "FAIL: no lease acquired: $(calls)" >&2; fail=1; }
[ "$(held bench-726)" = 1 ] || { echo "FAIL: lease not held" >&2; fail=1; }
grep -qE '^agent 726 [0-9]+$' "$lock" || { echo "FAIL: claim file: $(cat "$lock")" >&2; fail=1; }
check 0 "extend with yard" claim 726 90
[ "$(ncalls '^lease renew 41 --for 90m --as bench-726')" = 1 ] && [ "$(ncalls '^lease acquire')" = 1 ] || { echo "FAIL: extend did not renew the one lease: $(calls)" >&2; fail=1; }
check 3 "second claimer with yard" claim 627; has "held by someone else"
[ "$(held bench-627)" = 0 ] && [ "$(held bench-726)" = 1 ] || { echo "FAIL: a refused claim changed the leases: $(cat "$d/leases")" >&2; fail=1; }
check 3 "release of another's claim with yard" release 627
[ "$(held bench-726)" = 1 ] || { echo "FAIL: a refused release gave the lease back" >&2; fail=1; }
check 0 "release with yard" release 726
[ "$(held bench-726)" = 0 ] && [ ! -e "$lock" ] || { echo "FAIL: release left the lease or the file" >&2; fail=1; }

# a lease held by somebody else refuses a new claim and leaves nothing behind
reset_stub; echo "50 bench-999 held" >"$d/leases"
check 3 "claim while another holds the lease" claim 726; has "not available: badge is held by someone else"
nofile "claim refused by yard"
[ "$(held bench-726)" = 0 ] || { echo "FAIL: a lease was taken after the refusal" >&2; fail=1; }
# the same for an extension: the file stays as it was, lease untouched
reset_stub; printf 'agent 726 %s\n' "$(( $(date +%s) + 600 ))" >"$lock"; before=$(cat "$lock"); echo "50 bench-999 held" >"$d/leases"
check 3 "extend while another holds the lease" claim 726 90
[ "$(cat "$lock")" = "$before" ] || { echo "FAIL: a refused extension changed the file: $(cat "$lock")" >&2; fail=1; }
# no yard call happens while bench.lock exists on a new claim (a hung or killed yard must not leave an empty file)
reset_stub; check 0 "fresh claim" claim 726 30
[ ! -s "$d/calls_with_file" ] || { echo "FAIL: yard was called with bench.lock present: $(cat "$d/calls_with_file")" >&2; fail=1; }
# yard that never answers: killed mid-claim, the lock file is never created
reset_stub; printf '#!/bin/sh\nsleep 30\n' >"$tmp/stubbin/yard"
( timeout 1 bash "$W" claim 726 >/dev/null 2>&1 ); nofile "yard hung and killed"
cp "$here/fixtures/yard-stub.sh" "$tmp/stubbin/yard"
# an acquire that is granted but unreadable is refused and the lease given back
reset_stub; : >"$d/acquire_garbage"
check 3 "unreadable acquire" claim 726; has "unreadable"
nofile "unreadable acquire"
[ "$(held bench-726)" = 0 ] || { echo "FAIL: the lease of an unreadable acquire stayed" >&2; fail=1; }
# the own lease cannot be renewed: the file is not touched
reset_stub; check 0 "claim" claim 726 30; before=$(cat "$lock"); : >"$d/renew_fail"
check 3 "renew fails" claim 726 90; has "renew"
[ "$(cat "$lock")" = "$before" ] || { echo "FAIL: a failed renew changed the file" >&2; fail=1; }
# yard that cannot answer: no claim at all
reset_stub; : >"$d/list_fail"
check 3 "project list fails" claim 726; has "no answer"
nofile "yard silent"
reset_stub; : >"$d/list_fail_lease"
check 3 "lease list fails" claim 726; has "lease list"
nofile "lease list failed"
# a release yard refuses leaves the claim whole, and it can be tried again
reset_stub; check 0 "claim" claim 726 30; : >"$d/release_fail"
check 3 "release refused by yard" release 726; has "release"
[ -e "$lock" ] && [ "$(held bench-726)" = 1 ] || { echo "FAIL: a failed release left a half state" >&2; fail=1; }
rm "$d/release_fail"; check 0 "release again" release 726
[ ! -e "$lock" ] && [ "$(held bench-726)" = 0 ] || { echo "FAIL: second release left something" >&2; fail=1; }
# a lease without a claim file (the claim lapsed) goes back with a release
reset_stub; check 0 "claim" claim 726 30; rm -f "$lock"
check 0 "release without a file" release 726
[ "$(held bench-726)" = 0 ] || { echo "FAIL: a lease without a file stayed" >&2; fail=1; }
# an expired claim of another issue is taken over, with a lease of its own
reset_stub; printf 'agent 627 1\n' >"$lock"
check 0 "take over expired with yard" claim 726; has "expired claim of #627"
[ "$(held bench-726)" = 1 ] || { echo "FAIL: no lease after the takeover" >&2; fail=1; }
# not registered: as before, yard is never asked for a lease
reset_stub; : >"$d/unregistered"
check 0 "claim, repository not registered" claim 726
[ "$(ncalls '^lease')" = 0 ] && grep -q '^agent 726 ' "$lock" || { echo "FAIL: unregistered repository: $(calls)" >&2; fail=1; }
check 0 "release, repository not registered" release 726
[ "$(ncalls '^lease')" = 0 ] || { echo "FAIL: release asked yard: $(calls)" >&2; fail=1; }
# an inherited YARD_BIN names no yard
reset_stub; PATH=$BASEPATH
YARD_BIN=$tmp/stubbin/yard check 0 "claim, yard absent, YARD_BIN inherited" claim 726
[ -z "$(calls)" ] || { echo "FAIL: an inherited YARD_BIN was used: $(calls)" >&2; fail=1; }
PATH=$BASEPATH

[ "$fail" = 0 ] && echo "agent_bench_test: ok"
exit "$fail"
