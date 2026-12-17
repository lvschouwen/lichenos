#!/usr/bin/env bash
# tools/gate/prepush.sh in temp repos with fake gate commands (#666, #776: gates docs and rust): which gates run for a range, the stamp skip,
# the wip guard, a failing gate, a missing or zero base. Standalone: bash tools/tests/gate_prepush_test.sh
set -uo pipefail
PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fixtures/no-yard:$PATH"; export PATH # #901: a call to the real yard fails the suite (tripwire)
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
root=$(mktemp -d)
trap 'cd /; find "$root" -delete' EXIT
touch "$root/.gate-test-root" # check.sh honours the fake gates only under a marked temp root
export GATE_TEST_ROOT=$root
# these tests commit code without review records; the override is what the review gate (#679) logs into this temp dir
export LICHEN_ORCH_DIR=$root/orch LICHEN_REVIEW_OVERRIDE=test
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1" >&2; fails=$((fails + 1)); }

# new_repo <name> [bare]: a repo under $root with the gate scripts and one base commit; sets base and leaves the shell
# inside it. Never call it in $(...): the cd would be lost and later git commands would hit the real checkout.
new_repo() {
  local d=$root/$1
  mkdir -p "$d/tools/gate" && cd "$d" || exit 1
  git init -q -b main . || exit 1
  [ "$(git rev-parse --show-toplevel)" = "$d" ] || exit 1
  git config user.email t@example.invalid && git config user.name t
  echo ran.log >> .git/info/exclude
  cp "$src"/tools/gate/{select.py,check.sh,prepush.sh,review_check.py} tools/gate/
  echo x > README.md
  # the rust gate's entry point exists unless the repo is made "bare" (the second argument)
  if [ "${2:-}" != bare ]; then printf '#!/bin/sh\nexit 77\n' > check.sh; chmod +x check.sh; fi # a real gate run must fail
  git add -A && git commit -q -m base || exit 1
  base=$(git rev-parse HEAD)
}
commit() { # commit <msg> <path>...
  local m=$1; shift
  for p in "$@"; do mkdir -p "$(dirname "$p")"; echo "$RANDOM" > "$p"; done
  git add -A && git commit -q -m "$m"
}
# run <base> [env...]: sets out and rc; the fake gates append their name to ran.log (excluded from the tree check)
run() {
  local base=$1; shift
  : > ran.log
  out=$(env GATE_CMD_RUST='echo rust >> ran.log' "$@" \
    AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1)
  rc=$?
}
ran() { tr '\n' ' ' < ran.log; }
expect() { # expect <label> <rc> <ran>
  if [ "$rc" = "$2" ] && [ "$(ran)" = "$3" ]; then ok "$1"; else bad "$1: rc=$rc ran='$(ran)' want rc=$2 ran='$3'"; echo "$out" >&2; fi
}

new_repo docs
commit docs "docs/a.md"
run "$base"; expect "docs only runs no rust gate" 0 ""
grep -q "selects: docs$" <<<"$out" && ok "docs only selects docs" || bad "docs only selects docs: $out"
run "$base"; grep -q "docs: green stamp" <<<"$out" && ok "docs stamp skips the rerun" || bad "docs stamp: $out"
commit leak "docs/b.md"; echo "gateway 10.1.2.3" >> docs/b.md; git commit -qam leak
run "$base"; expect "private IPv4 in an added doc line refuses" 1 ""
new_repo docs2
commit ws "docs/c.md"; echo "trailing  " >> docs/c.md; git commit -qam ws2
run "$base"; expect "git diff --check whitespace refuses" 1 ""

new_repo attrs
echo '*.md -whitespace' > .gitattributes; printf 'trailing  \n' > docs.md; git add -A; git commit -qm attrs
run "$base"; expect "a pushed .gitattributes cannot switch off the whitespace check" 1 ""

# #680: a tree that changes while the gates run is refused even though every gate passed
new_repo race1
commit r "firmware/a.c"
run "$base" GATE_CMD_RUST='echo rust >> ran.log; echo z >> README.md'; expect "a tracked file edited during the gates refuses" 1 "rust "
grep -q "changed while the gates ran" <<<"$out" && ok "the change is named" || bad "change message: $out"
new_repo race2
commit r "firmware/a.c"
run "$base" GATE_CMD_RUST='echo rust >> ran.log; echo z > new-untracked.txt'; expect "an untracked file created during the gates refuses" 1 "rust "
new_repo race3
commit r "firmware/a.c"
run "$base" GATE_CMD_RUST='echo rust >> ran.log; git commit -q --allow-empty -m moved'; expect "HEAD moving during the gates refuses" 1 "rust "
new_repo race4
commit r "firmware/a.c"
run "$base" GATE_CMD_RUST='echo rust >> ran.log; echo z >> dependencies.lock'; expect "a file written by the build is no longer tolerated (#776: no dependencies.lock exemption)" 1 "rust "

new_repo v3only
commit v3 "boot/a.rs"
run "$base"; expect "a Rust path runs the rust gate" 0 "rust "
run "$base"; expect "rust stamp skips the second run" 0 ""
grep -q "rust: green stamp" <<<"$out" && ok "skip says why" || bad "skip says why: $out"

new_repo v2only
commit v2 "firmware/a.c"
run "$base"; expect "a legacy path runs the rust gate" 0 "rust "
run "$base"; expect "rust stamp skips" 0 ""

new_repo mixed
commit m "firmware/a.c" "v3/a.rs" "kernel/a.rs" "docs/a.md"
run "$base"; expect "mixed runs the rust gate once" 0 "rust "

# #690 L4: the snapshot is taken first and must be the pushed commit, clean
new_repo dirty
commit d1 "docs/a.md"
echo stray > untracked.txt
run "$base"; expect "an untracked file in the pushed tree refuses before any gate" 1 ""
grep -q "not the pushed commit, clean" <<<"$out" && ok "the refusal names the tree" || bad "dirty tree message: $out"
rm untracked.txt
echo changed >> docs/a.md
run "$base"; expect "a modified tracked file refuses" 1 ""
git checkout -q docs/a.md
out=$(env GATE_CMD_RUST='echo rust >> ran.log' AGENT_PREPUSH_SHA="$base" bash tools/gate/prepush.sh "$base" 2>&1); rc=$?
[ "$rc" = 1 ] && grep -q "not the pushed commit" <<<"$out" && ok "a pushed sha that is not HEAD refuses" || bad "sha not HEAD: rc=$rc $out"

# #690 L3: LICHEN_ORCH_DIR (the review records) counts only under the test-root marker
new_repo orchdir
commit o1 "kernel/src/x.rs"
mkdir -p "$root/fake-orch"
out=$(env -u LICHEN_REVIEW_OVERRIDE -u GATE_TEST_ROOT LICHEN_ORCH_DIR="$root/fake-orch" GATE_CMD_RUST='echo rust >> ran.log' AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); rc=$?
[ ! -e "$root/fake-orch/gate-overrides.log" ] && ok "LICHEN_ORCH_DIR without the marker root is not used" || bad "orch dir honoured: $out"

new_repo infra
commit i "tools/x.sh"
run "$base"; expect "infra runs every gate" 0 "rust "
new_repo infra_nocheck bare
commit i "tools/x.sh"
# no GATE_TEST_ROOT: with it the fake-gate path would skip the missing-script check
out=$(env -u GATE_TEST_ROOT AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); rc=$?
[ "$rc" != 0 ] && grep -q "check.sh is missing" <<<"$out" && ok "an infra push without ./check.sh fails closed (no gate passes by absence)" || bad "infra without check.sh: rc=$rc $out"

new_repo unknown
commit u "weird.dat"
run "$base"; expect "unknown top-level file runs every gate" 0 "rust "

new_repo revert
commit add "firmware/a.c"; git rm -q firmware/a.c; git commit -qm rm
commit d "docs/a.md"
run "$base"; expect "a reverted legacy path still runs the rust gate" 0 "rust "

new_repo fail
commit f "firmware/a.c"
run "$base" GATE_CMD_RUST='echo rust >> ran.log; exit 3'; expect "a failing gate refuses" 1 "rust "
run "$base"; expect "a failed gate left no stamp, the rerun runs it" 0 "rust "

new_repo wip
commit "wip(tools): checkpoint (#1)" "docs/a.md"
commit "docs: real" "docs/b.md"
run "$base"; expect "a wip subject refuses" 1 ""
grep -q "wip(tools)" <<<"$out" && ok "wip message names the commit" || bad "wip message: $out"

n=0
for subj in "wip-x: a" "wip2 a" "wip_x a" "wip/x a" "[wip] x" "WIP: x" "Wip(tools): x" "  wip x"; do
  n=$((n + 1)); new_repo "wipv$n"
  commit "$subj" "docs/a.md"
  run "$base"; expect "wip variant '$subj' refuses" 1 ""
done
for subj in "wipe the cache" "wiper fix" "docs: wip mention"; do
  n=$((n + 1)); new_repo "wipok$n"
  commit "$subj" "docs/a.md"
  run "$base"; expect "subject '$subj' is not a wip commit" 0 ""
done

new_repo nobase
commit n "docs/a.md"
run ""; expect "no base and no origin/main or origin/v3 fails closed before any gate" 1 ""
grep -q "failing closed" <<<"$out" && ok "the no-base refusal says why" || bad "no base text: $out"
git update-ref refs/remotes/origin/main "$base"
run ""; expect "no base selects all gates and the docs gate fails closed" 1 ""
grep -q "selects: docs rust" <<<"$out" && ok "no base selects all" || bad "no base selects all: $out"
run "0000000000000000000000000000000000000000"; expect "zero base fails closed" 1 ""
run "ffffffffffffffffffffffffffffffffffffffff"; expect "an unknown base fails closed" 1 ""

new_repo rustmissing bare
commit v "kernel/a.rs"
# no GATE_TEST_ROOT here: with it the fake-gate path would skip the missing-script check
out=$(env -u GATE_TEST_ROOT AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); rc=$?
[ "$rc" != 0 ] && grep -q "check.sh is missing" <<<"$out" && ok "rust without ./check.sh fails closed" || bad "rust missing: rc=$rc $out"

new_repo override
commit o "firmware/a.c"
: > ran.log
out=$(GATE_TEST_ROOT=/nonexistent GATE_CMD_RUST='echo rust >> ran.log' AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); rc=$?
[ "$rc" != 0 ] && [ ! -s ran.log ] && ok "override ignored outside GATE_TEST_ROOT" || bad "override honoured outside root: rc=$rc $out"

[ "$fails" = 0 ] && echo "gate_prepush_test: all passed" || { echo "gate_prepush_test: $fails failed" >&2; exit 1; }
