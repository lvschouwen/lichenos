#!/usr/bin/env bash
# #679: the pre-push gate refuses a range with a code commit whose issue has no ok review record (the rule recover.py
# uses: at least one record, all ok), lets docs-only ranges and reviewed commits through, and an owner override
# (LICHEN_REVIEW_OVERRIDE=<reason>) passes but is logged; a tree without orchrec.py or a log that cannot be written
# fails closed. Temp repos and temp state dirs only.
set -uo pipefail
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # (#671)
unset LICHEN_REVIEW_OVERRIDE
src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
tmp=$(mktemp -d)
trap 'find "$tmp" -delete' EXIT
touch "$tmp/.gate-test-root"
export GATE_TEST_ROOT=$tmp
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1" >&2; fails=$((fails + 1)); }
git_t() { git -c user.email=t@example.invalid -c user.name=t "$@"; }

# newrepo <name> [noorchrec]: a repo with the gate scripts and orchrec.py, one base commit; sets r, base and the state dir
newrepo() {
  r="$tmp/$1"; orch="$tmp/orch-$1"; mkdir -p "$orch/reviews"
  git init -q -b main "$r"; mkdir -p "$r/tools/gate" "$r/orchestration/tools"
  cp "$src"/tools/gate/{select.py,check.sh,prepush.sh,review_check.py} "$r/tools/gate/"
  [ "${2:-}" = noorchrec ] || cp "$src/orchestration/tools/orchrec.py" "$r/orchestration/tools/"
  echo x > "$r/README.md"; git -C "$r" add -A; git_t -C "$r" commit -qm base
  base=$(git -C "$r" rev-parse HEAD)
}
commit() { # commit <msg> <path>
  mkdir -p "$(dirname "$r/$2")"; echo "$RANDOM" >> "$r/$2"; git -C "$r" add -A; git_t -C "$r" commit -qm "$1"
}
review() { # review <issue> <name> <verdict> [finding-status]
  { printf 'issue: %s\nrange: %s\nreviewer: %s\nstarted: now\n## findings\n' "$1" "${RANGE:-$base..$(git -C "$r" rev-parse HEAD)}" "$2"
    printf -- '- [M1] severity=medium status=%s file=a:1 | d | scenario: s | fix: f\n' "${4:-open}"
    printf '## coverage\n- done: x\n- remaining: none\n## verdict\n%s\n' "$3"; } > "$orch/reviews/$1-$2.md"
}
# check [env...]: review_check.py over base..HEAD; sets out and rc
check() { out=$(cd "$r" && env LICHEN_ORCH_DIR="$orch" "$@" python3 -I tools/gate/review_check.py "$base" HEAD 2>&1); rc=$?; }
expect() { if [ "$rc" = "$2" ]; then ok "$1"; else bad "$1: rc=$rc want $2: $out"; fi; }

newrepo docsonly; commit "docs: notes (#5)" docs/a.md; echo more >> "$r/NOTES.md"; git -C "$r" add -A; git_t -C "$r" commit -qm "docs: more"
check; expect "a docs-only range needs no review" 0

newrepo none; commit "fix(firmware): thing (#5)" firmware/a.c
check; expect "a code commit with no review record is refused" 1
grep -q "#5: no review record" <<<"$out" && ok "the refusal names the issue" || bad "refusal text: $out"

newrepo pending; commit "fix(firmware): thing (#5)" firmware/a.c; review 5 rv pending
check; expect "a pending review is refused" 1
review 5 rv ok-to-merge; check; expect "an ok-to-merge review passes" 0
review 5 rv "ok-after: M1" open; check; expect "ok-after with an open finding is refused" 1
review 5 rv "ok-after: M1" fixed:abc; check; expect "ok-after with the finding fixed passes" 0
review 5 rv2 not-ok; check; expect "one ok and one not-ok record: refused (all must be ok)" 1
review 5 rv2 ok-to-merge; check; expect "all records ok passes" 0
review 6 rv ok-to-merge; check; expect "a review for another issue does not count" 0   # #5 is still ok
printf 'garbage\n' > "$orch/reviews/5-bad.md"; check; expect "an unparsable record is refused or read as not ok" 1

newrepo noissue; commit "fix(firmware): thing" firmware/a.c; review 5 rv ok-to-merge
check; expect "a code commit without an issue in its subject is refused" 1

newrepo twoissues; commit "fix(firmware): both (#5, #6)" firmware/a.c; review 5 rv ok-to-merge
check; expect "a commit naming two issues needs both reviewed" 1
review 6 rv ok-to-merge; check; expect "both reviewed passes" 0

newrepo mixed; commit "docs: a (#5)" docs/a.md; commit "fix: code (#7)" tools/x.sh; review 5 rv ok-to-merge
check; expect "a docs commit does not need a review but the code commit does" 1

newrepo merge; commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge
git -C "$r" checkout -q -b side "$base"; commit "docs: side" docs/s.md; git -C "$r" checkout -q main
git_t -C "$r" merge -q --no-ff -m "merge side" side
check; expect "a merge commit itself needs no review" 0

# a merge carrying code that no parent has (evil merge) needs a review of its own; the merge itself is a code commit
newrepo evilmerge; commit "fix: a (#5)" firmware/a.c
git -C "$r" checkout -q -b side "$base"; commit "docs: side" docs/s.md; git -C "$r" checkout -q main
git_t -C "$r" merge -q --no-ff --no-commit side; echo evil > "$r/firmware/evil.c"; git -C "$r" add -A
git_t -C "$r" commit -qm "merge side"
review 5 rv ok-to-merge
check; expect "a merge that adds code beyond its parents is refused" 1
grep -q "no issue" <<<"$out" && ok "the refusal names the merge as a commit without an issue" || bad "merge text: $out"

# the docs exemption is the gate's own docs class: a .md under tools/, .claude/ or orchestration/tools is code
for f in tools/x.md .claude/hooks/n.md orchestration/tools/n.md; do
  newrepo "mdcode$RANDOM"; commit "docs: note (#5)" "$f"
  check; expect "a markdown file at $f is not exempt as docs" 1
done
newrepo mddocs; commit "docs: note" docs/ok.md; commit "docs: rules" .claude/rules/r.md
check; expect "markdown under docs/ and .claude/rules/ stays exempt" 0

# review range: a later commit under an old ok review is refused; a rebased commit keeps coverage by patch-id
newrepo later; commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge
commit "fix: b (#5)" firmware/b.c
check; expect "a commit after the reviewed range is refused" 1
grep -q "not covered" <<<"$out" && grep -q "fix: b" <<<"$out" && ok "the refusal names the uncovered commit" || bad "later text: $out"
grep -q "fix: a" <<<"$out" && bad "the covered commit is named as uncovered: $out" || ok "the covered commit is not named"
review 5 rv2 ok-to-merge; check; expect "a second ok record covering the new tip passes" 0

newrepo rebased; commit "fix: a (#5)" firmware/a.c; old=$(git -C "$r" rev-parse HEAD); review 5 rv ok-to-merge
git -C "$r" checkout -q "$base"; commit "docs: moved base" docs/m.md; base=$(git -C "$r" rev-parse HEAD)
git_t -C "$r" cherry-pick "$old" >/dev/null
check; expect "a rebased commit keeps its coverage by patch-id" 0
RANGE=unknown review 5 rv ok-to-merge; check; expect "an unknown range covers nothing" 1
RANGE="nosuchref..alsonot" review 5 rv ok-to-merge; check; expect "an unresolvable range covers nothing" 1

newrepo noorchrec noorchrec; commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge
check; expect "a tree without orchrec.py fails closed" 1

newrepo invalidbase; commit "fix: a (#5)" firmware/a.c
out=$(cd "$r" && env LICHEN_ORCH_DIR="$orch" python3 -I tools/gate/review_check.py 0000000000000000000000000000000000000000 HEAD 2>&1); rc=$?
expect "no valid base: every commit no remote has is checked" 1

# override: passes, is logged with the reason; a state dir that cannot be written refuses
newrepo override; commit "fix: a (#5)" firmware/a.c
check LICHEN_REVIEW_OVERRIDE="owner says so"; expect "the owner override passes" 0
grep -q "owner says so" "$orch/gate-overrides.log" 2>/dev/null && ok "the override is logged with its reason" || bad "override log: $(cat "$orch/gate-overrides.log" 2>&1)"
grep -q "#5: no review record" "$orch/gate-overrides.log" && ok "the log names what was waived" || bad "log content"
check LICHEN_REVIEW_OVERRIDE="   "; expect "a blank override reason does not override" 1
find "$orch" -delete; : > "$orch"
check LICHEN_REVIEW_OVERRIDE="x"; expect "an override that cannot be logged is refused" 1
rm -f "$orch"; mkdir -p "$orch/reviews"

# through prepush.sh: an unreviewed code commit is refused before any gate runs; reviewed passes and runs the gate
newrepo viapush; commit "fix(firmware): thing (#5)" firmware/a.c; : > "$r/firmware/build.sh"; git -C "$r" add -A; git_t -C "$r" commit -qm "build (#5)"
push() { (cd "$r" && : > ran.log; env LICHEN_ORCH_DIR="$orch" GATE_CMD_V2='echo v2 >> ran.log' AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); }
echo ran.log >> "$r/.git/info/exclude"
out=$(push); rc=$?; [ "$rc" != 0 ] && [ ! -s "$r/ran.log" ] && ok "prepush refuses an unreviewed code push before any gate" || bad "prepush unreviewed: rc=$rc ran=$(cat "$r/ran.log") $out"
review 5 rv ok-to-merge
out=$(push); rc=$?; [ "$rc" = 0 ] && grep -q v2 "$r/ran.log" && ok "prepush runs the gates for a reviewed push" || bad "prepush reviewed: rc=$rc $out"

[ "$fails" = 0 ] && echo "gate_review_test: all passed" || { echo "gate_review_test: $fails failed" >&2; exit 1; }
