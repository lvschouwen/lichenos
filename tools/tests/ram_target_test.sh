#!/usr/bin/env bash
# Host test (#853): tools/ram-target.sh. A throwaway git tree, a RAM root and a meminfo file under a temp dir.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
S=$here/../ram-target.sh
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
export LICHEN_RAM_TARGET=1 LICHEN_RAM_ROOT=$tmp/ram LICHEN_RAM_MEMINFO=$tmp/meminfo LICHEN_RAM_MAX_MB=8 LICHEN_RAM_MIN_AVAIL_MB=100
fail=0
bad() { echo "FAIL: $1: $out" >&2; fail=1; }
run() { # $1 = expected exit, $2 = label, rest = args
  local want=$1 label=$2
  shift 2
  out=$(bash "$S" "$@" 2>&1)
  local got=$?
  [ "$got" = "$want" ] || bad "$label: exit $got, expected $want"
}
avail() { printf 'MemTotal: 999999 kB\nMemAvailable: %s kB\n' "$(($1 * 1024))" >"$LICHEN_RAM_MEMINFO"; }
new_tree() {
  mkdir -p "$tmp/$1/boot" && : >"$tmp/$1/check.sh" && : >"$tmp/$1/Cargo.toml"
  git -C "$tmp/$1" init -q
}
linked() { [ -L "$tmp/$1/target" ] && [[ $(readlink "$tmp/$1/target") == "$LICHEN_RAM_ROOT/$1/"* ]] && [ -d "$tmp/$1/target" ]; }
on_disk() { [ -d "$tmp/$1/target" ] && [ ! -L "$tmp/$1/target" ]; }
avail 1000

new_tree a
run 0 "guard on a tree without links is a no-op" --guard "$tmp/a"
[ -z "$out" ] && [ ! -e "$tmp/a/target" ] || bad "no-op guard did something"
run 0 "link" "$tmp/a"
linked a && [ -L "$tmp/a/boot/target" ] || bad "tree not linked"
[ -z "$(git -C "$tmp/a" status --porcelain -- target boot/target)" ] || bad "the links show in git status"

# a reboot empties the RAM root: the guard makes the links usable again
rm -rf "$LICHEN_RAM_ROOT"
run 0 "guard after a reboot" --guard "$tmp/a"
linked a && [ -d "$tmp/a/boot/target" ] || bad "dangling link not repaired"

# a real directory on disk is only deleted when asked for
new_tree b && mkdir -p "$tmp/b/target" && : >"$tmp/b/target/old"
run 1 "refuses a real target dir" "$tmp/b"
[ -e "$tmp/b/target/old" ] || bad "real dir touched without --replace"
run 0 "--replace" --replace "$tmp/b"
linked b && [ ! -e "$tmp/b/target/old" ] || bad "--replace did not link"

# over budget: this tree's own output goes, another tree's stays
head -c 6M /dev/zero >"$tmp/a/target/big"
head -c 3M /dev/zero >"$tmp/b/target/keep"
run 0 "guard over budget" --guard "$tmp/a"
linked a && [ ! -e "$tmp/a/target/big" ] && [ -e "$tmp/b/target/keep" ] || bad "pruned the wrong output"

# still over budget because of other trees: this tree builds on disk
head -c 9M /dev/zero >"$tmp/b/target/keep"
run 0 "guard, others hold the budget" --guard "$tmp/a"
on_disk a && on_disk_boot=$([ ! -L "$tmp/a/boot/target" ] && echo y) && [ "$on_disk_boot" = y ] || bad "no fallback to disk"
[[ $out == *disk* ]] || bad "silent fallback"
[ -e "$tmp/b/target/keep" ] || bad "touched another tree"
run 1 "no linking over budget" --replace "$tmp/a"

# little free memory: build on disk, and do not link
rm -f "$tmp/b/target/keep"
avail 50
run 0 "guard with little memory" --guard "$tmp/b"
on_disk b || bad "kept in RAM with little memory"
run 1 "no linking with little memory" --replace "$tmp/b"
printf 'nothing\n' >"$LICHEN_RAM_MEMINFO"
run 1 "unreadable meminfo does not link" --replace "$tmp/b"
avail 1000

run 0 "link again" --replace "$tmp/b"
# opt-in only (#887): the default guard puts a linked tree back on disk, its own output only
out=$(env -u LICHEN_RAM_TARGET bash "$S" --guard "$tmp/b" 2>&1) || bad "default guard failed"
on_disk b || bad "default guard kept the RAM link"
run 0 "link again" --replace "$tmp/b"
run 0 "--drop" --drop "$tmp/b"
[ ! -e "$tmp/b/target" ] && [ ! -e "$LICHEN_RAM_ROOT/b" ] || bad "--drop left something"
new_tree c && rm "$tmp/c/check.sh"
run 2 "refuses a directory that is no Lichen tree" "$tmp/c"
[ "$fail" = 0 ] && echo "ram_target_test: ok"
exit "$fail"
