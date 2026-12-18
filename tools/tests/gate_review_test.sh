#!/usr/bin/env bash
# #679, relaxed by #807: reviews are the exception, so the pre-push gate no longer wants one per commit. It refuses a
# code commit without an issue in its subject and a code commit whose issue has a pending or not-ok review record (a
# review that happened still decides); docs-only ranges pass, an owner override (LICHEN_REVIEW_OVERRIDE=<reason>)
# passes but is logged; a tree without orchrec.py, an unreadable record or a log that cannot be written fails closed.
# The review.py cases test the record tool itself. Temp repos and temp state dirs only.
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
# The range is fixed when a record is created (full SHAs, like review.py stores it) and kept on later calls, so a
# commit made after the review is really outside it; RANGE=<text> overrides.
review() { # review <issue> <name> <verdict> [finding-status]
  local f="$orch/reviews/$1-$2.md" rng="${RANGE:-}"
  [ -n "$rng" ] || { [ -f "$f" ] && rng=$(sed -n 's/^range: //p' "$f"); }
  [ -n "$rng" ] || rng="$(git -C "$r" rev-parse "$base")..$(git -C "$r" rev-parse HEAD)"
  { printf 'issue: %s\nrange: %s\n' "$1" "$rng"; [ -z "${ALSO:-}" ] || printf 'also: %s\n' "$ALSO"
    printf 'reviewer: %s\nstarted: now\n## findings\n' "$2"
    printf -- '- [M1] severity=medium status=%s file=a:1 | d | scenario: s | fix: f\n' "${4:-open}"
    printf '## coverage\n- done: x\n- remaining: none\n## verdict\n%s\n' "$3"; } > "$orch/reviews/$1-$2.md"
}
rv() { (cd "$r" && env LICHEN_ORCH_DIR="$orch" python3 -I "$src/orchestration/tools/review.py" "$@"); }  # the real review.py
# check [env...]: review_check.py over base..HEAD; sets out and rc
# a yard stub on PATH decides the approval (YARD_RC, default 1 = not approved): the real yard is never asked (#905)
mkdir -p "$tmp/ybin" "$tmp/nobin"
cat > "$tmp/ybin/yard" <<'STUB'
#!/bin/sh
[ "$1 $2" = "integrate approved" ] && [ "$5" = --project ] || exit 2
default='{"approved":true,"reviews":[{"by":"x"}]}'
[ "${YARD_RC:-1}" = 0 ] && echo "${YARD_OUT-$default}"
exit "${YARD_RC:-1}"
STUB
chmod +x "$tmp/ybin/yard"
for t in git python3; do ln -s "$(command -v $t)" "$tmp/nobin/$t"; done
check() { out=$(cd "$r" && env PATH="$tmp/ybin:$PATH" LICHEN_ORCH_DIR="$orch" "$@" python3 -I tools/gate/review_check.py "$base" HEAD 2>&1); rc=$?; }
expect() { if [ "$rc" = "$2" ]; then ok "$1"; else bad "$1: rc=$rc want $2: $out"; fi; }

newrepo docsonly; commit "docs: notes (#5)" docs/a.md; echo more >> "$r/NOTES.md"; git -C "$r" add -A; git_t -C "$r" commit -qm "docs: more"
check; expect "a docs-only range needs no review" 0

newrepo none; commit "fix(firmware): thing (#5)" firmware/a.c
check; expect "a code commit naming an issue needs no review record (#807)" 0
review 5 rv pending; check; expect "a pending review of the issue blocks it" 1
grep -q "#5: 5-rv.md: verdict 'pending' is not ok" <<<"$out" && ok "the refusal names the issue and the record" || bad "refusal text: $out"
review 5 rv ok-to-merge; check; expect "an ok-to-merge review passes" 0
review 5 rv "ok-after: M1" open; check; expect "ok-after with an open finding is refused" 1
review 5 rv "ok-after: M1" fixed:abc; check; expect "ok-after with the finding fixed passes" 0
review 5 rv2 not-ok; check; expect "one ok and one not-ok record: refused (all must be ok)" 1
review 5 rv2 ok-to-merge; check; expect "all records ok passes" 0
review 6 rv not-ok; check; expect "a not-ok record of another issue does not block #5" 0
printf 'garbage\n' > "$orch/reviews/5-bad.md"; check; expect "an unparsable record is refused or read as not ok" 1

newrepo noissue; commit "fix(firmware): thing" firmware/a.c; review 5 rv ok-to-merge
check; expect "a code commit without an issue in its subject is refused" 1
grep -q "(no issue)" <<<"$out" && ok "the refusal says no issue" || bad "noissue text: $out"

newrepo twoissues; commit "fix(firmware): both (#5, #6)" firmware/a.c; review 5 rv ok-to-merge
check; expect "a commit naming two issues passes when neither has an open review" 0
review 6 rv not-ok; check; expect "a not-ok record of any issue the commit names blocks it" 1

newrepo later; commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge; commit "fix: b (#5)" firmware/b.c
check; expect "a commit after an ok review needs no new review" 0

newrepo mixed; commit "docs: a" docs/a.md; commit "fix: code" tools/x.sh
check; expect "a docs commit needs no issue but a code commit does" 1
grep -q "fix: code" <<<"$out" && ! grep -q "docs: a" <<<"$out" && ok "only the code commit is named" || bad "mixed text: $out"

newrepo merge; commit "fix: a (#5)" firmware/a.c
git -C "$r" checkout -q -b side "$base"; commit "docs: side" docs/s.md; git -C "$r" checkout -q main
git_t -C "$r" merge -q --no-ff -m "merge side" side
check; expect "a clean merge commit needs no issue of its own" 0

# a merge carrying code that no parent has (evil merge) is a code commit of its own and needs an issue
newrepo evilmerge; commit "fix: a (#5)" firmware/a.c
git -C "$r" checkout -q -b side "$base"; commit "docs: side" docs/s.md; git -C "$r" checkout -q main
git_t -C "$r" merge -q --no-ff --no-commit side; echo evil > "$r/firmware/evil.c"; git -C "$r" add -A
git_t -C "$r" commit -qm "merge side"
check; expect "a merge that adds code beyond its parents is refused without an issue" 1
grep -q "no issue" <<<"$out" && ok "the refusal names the merge as a commit without an issue" || bad "merge text: $out"

# the docs exemption is the gate's own docs class: a .md under tools/, .claude/ or orchestration/tools is code
# agent-loaded markdown (CLAUDE.md, rules, commands, .claude/docs) is policy and needs an issue too (#691)
for f in tools/x.md .claude/hooks/n.md orchestration/tools/n.md CLAUDE.md .claude/rules/r.md .claude/commands/c.md .claude/docs/d.md; do
  newrepo "mdcode$RANDOM"; commit "docs: note" "$f"
  check; expect "a markdown file at $f is code (needs an issue)" 1
done
newrepo mddocs; commit "docs: note" docs/ok.md
check; expect "markdown under docs/ stays exempt" 0

# no valid base: only the gated branches count as pushed
newrepo nobase; git -C "$r" checkout -q -b fix/x; commit "fix: a" firmware/a.c; head=$(git -C "$r" rev-parse HEAD)
git -C "$r" update-ref refs/remotes/origin/main "$base"; git -C "$r" update-ref refs/remotes/origin/other "$head"
out=$(cd "$r" && env LICHEN_ORCH_DIR="$orch" python3 -I tools/gate/review_check.py 0000000000000000000000000000000000000000 HEAD 2>&1); rc=$?
expect "no valid base: a commit on a non-gated remote-tracking ref is still checked" 1

# M1: the real review.py flow: ok-after, fix commit, resolve verified <fix> covers the fix; extend covers later work
newrepo flow; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null
grep -qE '^range: [0-9a-f]{40}\.\.[0-9a-f]{40}$' "$orch/reviews/5-rv.md" && ok "review.py stores full SHAs" || bad "range: $(sed -n 2p "$orch/reviews/5-rv.md")"
rv verdict 5 "ok-after: M1"
commit "fix: review fix (#5)" firmware/a.c; fix=$(git -C "$r" rev-parse HEAD)
rv resolve 5 M1 verified "${fix:0:9}"
check; expect "an ok-after record with its finding verified passes" 0
commit "fix: later (#5)" firmware/b.c
rv extend 5 --to HEAD && ok "review.py extend still records later work" || bad "extend"
newrepo flow2; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null
commit "fix: more (#5)" firmware/a.c
rv extend 5 --to HEAD 2>/dev/null && bad "extend with an open finding must be refused" || ok "extend is refused while a finding is open"
rv add 5 rv2 --sev low --file a:1 --summary s --fix f --range "not-a-ref..HEAD" 2>/dev/null && bad "an unresolvable range must be refused" || ok "review.py refuses a range that does not resolve"

# #686 bug 1: resolve verified stores the full SHA; normalize converts a record with short SHAs once
newrepo shortsha; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; rv verdict 5 "ok-after: M1"
commit "fix: fix (#5)" firmware/a.c; fix=$(git -C "$r" rev-parse HEAD)
rv resolve 5 M1 verified "${fix:0:7}"
grep -q "verified:$fix" "$orch/reviews/5-rv.md" && ok "resolve verified stores the full SHA" || bad "verified sha: $(grep M1 "$orch/reviews/5-rv.md")"
rv resolve 5 M1 verified deadbee 2>/dev/null && bad "verified with an unresolvable sha must be refused" || ok "verified needs a sha that resolves"
newrepo normalize; commit "fix: a (#5)" firmware/a.c; commit "fix: b (#5)" firmware/b.c; h=$(git -C "$r" rev-parse HEAD)
printf 'issue: 5\nrange: %s...%s\nreviewer: rv\nstarted: now\n## findings\n- [M1] severity=medium status=verified:%s file=a:1 | d | fix: f\n## coverage\n- done: x\n- remaining: none\n## verdict\nok-after: M1\n' "${base:0:8}" "${h:0:8}" "${h:0:8}" > "$orch/reviews/5-rv.md"
rv normalize >/dev/null
grep -q "range: $base...$h" "$orch/reviews/5-rv.md" && ok "normalize keeps the range form and writes full SHAs" || bad "normalize range: $(sed -n 2p "$orch/reviews/5-rv.md")"

# #686 bug 2: deferred:#N needs an open follow-up issue, counts for extend and verdict, fixed still never covers
mkdir -p "$tmp/bin"; printf '#!/bin/sh\n[ "$3" = 77 ] && echo OPEN || echo CLOSED\n' > "$tmp/bin/gh"; chmod +x "$tmp/bin/gh"
rvg() { (cd "$r" && env PATH="$tmp/bin:$PATH" LICHEN_ORCH_DIR="$orch" python3 -I "$src/orchestration/tools/review.py" "$@"); }
newrepo deferred; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null
rv add 5 rv --sev low --file a:2 --summary s --fix f >/dev/null
rv verdict 5 "ok-after: M1,L1"
commit "fix: review fix (#5)" firmware/a.c; fix=$(git -C "$r" rev-parse HEAD)
rv resolve 5 M1 verified "$fix"
rvg resolve 5 L1 deferred "#8" 2>/dev/null && bad "deferred to a closed issue must be refused" || ok "deferred needs an open follow-up issue"
rvg resolve 5 L1 deferred "nope" 2>/dev/null && bad "deferred needs #N" || ok "deferred needs the #N form"
rv extend 5 --to HEAD 2>/dev/null && bad "extend must refuse an open finding" || ok "extend refuses while L1 is open"
rvg resolve 5 L1 deferred "#77" && ok "deferred:#77 resolves against an open issue" || bad "deferred #77"
commit "fix: more review fixes (#5)" firmware/b.c
rv extend 5 --to HEAD && ok "extend accepts verified and deferred findings" || bad "extend with deferred"
check; expect "the record with verified and deferred findings is ok" 0

# extend takes both range forms
newrepo threedot; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base...HEAD" >/dev/null
commit "fix: fix (#5)" firmware/a.c; fix=$(git -C "$r" rev-parse HEAD); rv resolve 5 M1 verified "$fix"
rv extend 5 --to HEAD && grep -q "range: $base\.\.\.$fix" "$orch/reviews/5-rv.md" && ok "extend accepts a three-dot range and keeps it" || bad "threedot: $(sed -n 2p "$orch/reviews/5-rv.md")"

# H1: no --rebased; extend refuses an end that does not descend from the range end, and new commits naming other issues
newrepo rebasedext; commit "fix: a (#5)" firmware/a.c; old=$(git -C "$r" rev-parse HEAD)
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..$old" >/dev/null; rv resolve 5 M1 verified "$old"; rv verdict 5 ok-to-merge
git -C "$r" checkout -q -b moved "$base"; commit "docs: moved" docs/m.md; git_t -C "$r" cherry-pick "$old" >/dev/null; commit "fix: later (#5)" firmware/b.c
rv extend 5 --to HEAD 2>/dev/null && bad "extend to a non-descendant must be refused" || ok "extend refuses an end that does not descend from the range end"
rv extend 5 --to HEAD --rebased 2>/dev/null && bad "--rebased must not exist" || ok "extend has no --rebased"
newrepo foreignext; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; f1=$(git -C "$r" rev-parse HEAD); rv resolve 5 M1 verified "$f1"
commit "fix: other issue (#999)" firmware/o.c
rv extend 5 --to HEAD 2>/dev/null && bad "extend over a commit naming an unlisted issue must be refused" || ok "extend refuses new commits that name an issue the record does not list"
rv also 5 "#999"; rv extend 5 --to HEAD && ok "after also: #999 extend accepts them" || bad "extend after also"
grep -q "^also: #999" "$orch/reviews/5-rv.md" && ok "review.py also writes the header line" || bad "also line: $(sed -n 1,4p "$orch/reviews/5-rv.md")"
# verified must descend from the range base
newrepo outside; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null
git -C "$r" update-ref refs/heads/lone "$(git -C "$r" commit-tree -m lone "$(git -C "$r" rev-parse "$base^{tree}")")"
lone=$(git -C "$r" rev-parse lone)
rv resolve 5 M1 verified "$lone" 2>/dev/null && bad "a verified sha outside the range base's history must be refused" || ok "verified needs a sha descending from the range base"

# L9: a verified sha is one non-merge commit in the range or after its end; a merge of main into the branch is refused
newrepo vmerge; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; a1=$(git -C "$r" rev-parse HEAD)
git -C "$r" checkout -q -b mainline "$base"; commit "docs: elsewhere" docs/e.md; git -C "$r" checkout -q main
git_t -C "$r" merge -q --no-ff -m "merge mainline into the branch (#5)" mainline; mg=$(git -C "$r" rev-parse HEAD)
rv resolve 5 M1 verified "$mg" 2>/dev/null && bad "a merge commit must be refused as verified" || ok "verified refuses a merge commit"
rv resolve 5 M1 verified "$(git -C "$r" rev-parse mainline)" 2>/dev/null && bad "a commit outside the range must be refused" || ok "verified refuses a commit outside the range and not after its end"
rv resolve 5 M1 verified "$a1" && ok "verified accepts a commit inside the range" || bad "verified in range"
commit "fix: after (#5)" firmware/b.c
rv resolve 5 M1 verified "$(git -C "$r" rev-parse HEAD)" && ok "verified accepts a commit after the range end" || bad "verified after"

# M3: deferred for critical or high is refused, so are the record's own issue and the epic; a deferred C/H is open
newrepo defer; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev high --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; rv add 5 rv --sev low --file a:2 --summary s --fix f >/dev/null
rvg resolve 5 H1 deferred "#77" 2>/dev/null && bad "deferred must be refused for a high finding" || ok "deferred is refused for a high finding"
rvg resolve 5 L1 deferred "#5" 2>/dev/null && bad "deferred to the record's own issue must be refused" || ok "deferred to the own issue is refused"
rvg resolve 5 L1 deferred "#642" 2>/dev/null && bad "deferred to the epic must be refused" || ok "deferred to the #642 epic is refused"
# a deferred high written into the record by hand still leaves the verdict not ok
sed -i 's/status=open file=a:1/status=deferred:#77 file=a:1/' "$orch/reviews/5-rv.md"; rv verdict 5 "ok-after: H1"
check; expect "a deferred high finding does not make ok-after: H1 ok" 1

# extend accepts wontfix like the verdict does; open and fixed still refuse
newrepo wontfix; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev low --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; commit "fix: b (#5)" firmware/b.c
rv extend 5 --to HEAD 2>/dev/null && bad "extend over an open finding must be refused" || ok "extend refuses an open finding"
rv resolve 5 L1 fixed "$(git -C "$r" rev-parse HEAD)"; rv extend 5 --to HEAD 2>/dev/null && bad "extend over a fixed finding must be refused" || ok "extend refuses a fixed finding"
rv resolve 5 L1 wontfix "not-worth-it"; rv verdict 5 ok-to-merge; rv extend 5 --to HEAD && ok "extend accepts a wontfix finding" || bad "extend wontfix"
check; expect "a record with a wontfix low finding is ok" 0

# wontfix on a critical or high finding is open: resolve refuses it, a hand-edited record does not pass verdict or extend
newrepo wontfixhigh; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev high --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; commit "fix: b (#5)" firmware/b.c
rv resolve 5 H1 wontfix "not-worth-it" 2>/dev/null && bad "wontfix must be refused for a high finding" || ok "resolve refuses wontfix for a high finding"
sed -i 's/status=open file=a:1/status=wontfix:not-worth-it file=a:1/' "$orch/reviews/5-rv.md"; rv verdict 5 "ok-after: H1"
rv extend 5 --to HEAD 2>/dev/null && bad "extend over a wontfix high must be refused" || ok "extend refuses a wontfix high finding"
check; expect "a wontfix high finding does not make ok-after: H1 ok" 1

# L1: extend keeps the note of a range line; L3: normalize never freezes a branch name
newrepo notes; commit "fix: a (#5)" firmware/a.c; commit "fix: b (#5)" firmware/b.c
rv add 5 rv --sev low --file a:1 --summary s --fix f --range "$base..HEAD~1" >/dev/null; h1=$(git -C "$r" rev-parse HEAD~1); h2=$(git -C "$r" rev-parse HEAD)
rv resolve 5 L1 verified "$h1"; sed -i "s|^range: .*|& (7 commits, a note)|" "$orch/reviews/5-rv.md"
rv extend 5 --to HEAD && grep -q "^range: $base\.\.$h2 (7 commits, a note)" "$orch/reviews/5-rv.md" && ok "extend parses a range line with a note and keeps it" || bad "note: $(sed -n 2p "$orch/reviews/5-rv.md")"
newrepo branchname; commit "fix: a (#5)" firmware/a.c; git -C "$r" branch fix/x
printf 'issue: 5\nrange: origin/main...fix/x\nreviewer: rv\nstarted: now\n## findings\n## coverage\n- done: x\n- remaining: none\n## verdict\nok-to-merge\n' > "$orch/reviews/5-rv.md"
out=$(rv normalize 2>&1); grep -q "^range: origin/main...fix/x" "$orch/reviews/5-rv.md" && grep -q "unresolved" <<<"$out" && ok "normalize leaves a branch-name range alone and reports it" || bad "normalize branch: $out $(sed -n 2p "$orch/reviews/5-rv.md")"

# L2: a merge that silently drops a side's change is a code commit of its own (--remerge-diff; --cc listed nothing),
# so it needs an issue like any code commit.
newrepo dropmerge; commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge
git -C "$r" checkout -q -b side "$base"; commit "fix: side (#5)" firmware/s.c; sidesha=$(git -C "$r" rev-parse HEAD); git -C "$r" checkout -q main
RANGE="$base..$sidesha" review 5 rv2 ok-to-merge
git_t -C "$r" merge -q --no-ff -m "merge clean" side
check; expect "a clean merge of a covered side needs nothing of its own" 0
git -C "$r" reset -q --hard HEAD~1
git_t -C "$r" merge -q --no-ff -s ours -m "merge drops side" side
check; expect "a merge that drops the side's change needs a review of its own" 1
grep -q "merge drops side" <<<"$out" && ok "the refusal names the merge commit" || bad "dropmerge text: $out"

# L2 (#686): an octopus merge is refused explicitly
newrepo octopus; git -C "$r" checkout -q -b s1 "$base"; commit "docs: s1" docs/s1.md; git -C "$r" checkout -q -b s2 "$base"; commit "docs: s2" docs/s2.md
git -C "$r" checkout -q main; git_t -C "$r" merge -q --no-ff -m "merge s1 s2 (#5)" s1 s2 2>/dev/null
review 5 rv ok-to-merge
check; expect "an octopus merge is refused" 1
grep -q "is an octopus merge" <<<"$out" && ok "the refusal says octopus" || bad "octopus text: $out"

# M3: agent and skill definitions are policy, gated like code
newrepo policy; commit "docs: tidy agent" .claude/agents/lichen-implementer.md
check; expect "an agent definition is a code commit (needs an issue)" 1
newrepo policy2; commit "docs: tidy skill" .claude/skills/x/SKILL.md
check; expect "a skill is a code commit (needs an issue)" 1

# M4: submodule pointer moves are code even when config says to ignore submodules
newrepo subm; sub="$tmp/subsrc"; git init -q -b main "$sub"; echo s > "$sub/s"; git -C "$sub" add -A; git_t -C "$sub" commit -qm s
git_t -C "$r" -c protocol.file.allow=always submodule add -q "$sub" sub >/dev/null 2>&1; git_t -C "$r" commit -qm "add sub (#5)" ; base=$(git -C "$r" rev-parse HEAD)
echo t >> "$sub/s"; git -C "$sub" add -A; git_t -C "$sub" commit -qm t
git -C "$r/sub" -c protocol.file.allow=always pull -q origin main 2>/dev/null; git -C "$r" add sub; git_t -C "$r" commit -qm "bump sub"
git -C "$r" config submodule.sub.ignore all; git -C "$r" config diff.ignoreSubmodules all
check; expect "a submodule bump with ignore=all is still a code commit" 1

# M2 and M5 through prepush.sh
newrepo selfjudge; commit "fix(firmware): a (#5)" firmware/a.c; : > "$r/firmware/build.sh"; review 5 rv ok-to-merge
git -C "$r" add -A; git_t -C "$r" commit -qm "build (#5)"; review 5 rv ok-to-merge
base=$(git -C "$r" rev-parse HEAD); echo ran.log >> "$r/.git/info/exclude"
printf '\n_c = classify\ndef classify(p):\n    return (["docs"], "docs")\n' >> "$r/tools/gate/select.py"
commit "fix: widen docs" firmware/b.c
push() { (cd "$r" && : > ran.log; env LICHEN_ORCH_DIR="$orch" GATE_CMD_RUST='echo v2 >> ran.log' AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); }
out=$(push); rc=$?; [ "$rc" != 0 ] && grep -q "no issue" <<<"$out" && ok "a push that widens select.classify is judged by the base's copy and refused" || bad "selfjudge: rc=$rc $out"
newrepo hidden; commit "fix(firmware): a (#5)" firmware/a.c; : > "$r/firmware/build.sh"; git -C "$r" add -A; git_t -C "$r" commit -qm "b (#5)"
review 5 rv ok-to-merge; base=$(git -C "$r" rev-parse "$base"); echo ran.log >> "$r/.git/info/exclude"
git -C "$r" update-index --skip-worktree firmware/a.c
out=$(push); rc=$?; [ "$rc" != 0 ] && grep -q "skip-worktree" <<<"$out" && ok "prepush refuses skip-worktree entries" || bad "skip-worktree: rc=$rc $out"
git -C "$r" update-index --no-skip-worktree firmware/a.c; git -C "$r" update-index --assume-unchanged firmware/a.c
out=$(push); rc=$?; [ "$rc" != 0 ] && ok "prepush refuses assume-unchanged entries" || bad "assume-unchanged: rc=$rc $out"

# M6: prepush.sh is a gate file too; a commit that drops its review_check line is judged by the base's copy
newrepo selfhook; mkdir -p "$r/firmware"; : > "$r/firmware/build.sh"
git -C "$r" add -A; git_t -C "$r" commit -qm "build (#5)"; review 5 rv ok-to-merge
base=$(git -C "$r" rev-parse HEAD); echo ran.log >> "$r/.git/info/exclude"
sed -i '/review_check.py" "\$base"/d' "$r/tools/gate/prepush.sh"; echo "# edit" >> "$r/tools/gate/prepush.sh"
git -C "$r" add -A; git_t -C "$r" commit -qm "fix: drop the review step"
push() { (cd "$r" && : > ran.log; env LICHEN_ORCH_DIR="$orch" GATE_CMD_RUST='echo v2 >> ran.log' AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "${PB:-$base}" 2>&1); }
grep -q 'review_check.py" ' "$r/tools/gate/prepush.sh" && bad "test setup: the review line is still in prepush.sh"
out=$(push); rc=$?; [ "$rc" != 0 ] && grep -q "no issue" <<<"$out" && ok "a commit removing the review_check line from prepush.sh is still refused" || bad "selfhook: rc=$rc $out"

# the hand-over to the base copy cannot be steered from the environment or by calling the inner mode from the tree
out=$(LICHEN_GATE_BASE=$base LICHEN_PREPUSH_HERE="$r/tools/gate" push); rc=$?
[ "$rc" != 0 ] && grep -q "no issue" <<<"$out" && ok "an exported LICHEN_GATE_BASE does not skip the base copy" || bad "envmarker: rc=$rc $out"
out=$(cd "$r" && AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh --gate-inner "$base" "$r/tools/gate" "$base" 2>&1); rc=$?
[ "$rc" != 0 ] && grep -q "refused" <<<"$out" && ok "--gate-inner from inside the repo tree is refused" || bad "inner: rc=$rc $out"

# L6: an invalid base takes the gate files from the merge-base with origin/main (or origin/v3), else fails closed
PB=0000000000000000000000000000000000000000
out=$(push); rc=$?; [ "$rc" != 0 ] && grep -q "failing closed" <<<"$out" && ok "an invalid base without origin/main or origin/v3 fails closed" || bad "nobase: rc=$rc $out"
git -C "$r" update-ref refs/remotes/origin/main "$base"
out=$(push); rc=$?; [ "$rc" != 0 ] && grep -q "no issue" <<<"$out" && ok "an invalid base loads the gate from the merge-base with origin/main and refuses" || bad "mbbase: rc=$rc $out"
unset PB

# M8: a base whose prepush.sh predates the hand-over (landing base bc9e8c5c) still works: the whole base tools/gate is
# copied next to it and it is run with the old interface
if git -C "$src" cat-file -e bc9e8c5c:tools/gate/prepush.sh 2>/dev/null; then
  newrepo oldbase; mkdir -p "$r/firmware"; : > "$r/firmware/build.sh"
  git -C "$src" show bc9e8c5c:tools/gate/prepush.sh > "$r/tools/gate/prepush.sh"
  git -C "$r" add -A; git_t -C "$r" commit -qm "old gate (#5)"; base=$(git -C "$r" rev-parse HEAD); echo ran.log >> "$r/.git/info/exclude"
  cp "$src/tools/gate/prepush.sh" "$r/tools/gate/prepush.sh"  # the pushed tree has the new script, the base the old one
  commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge
  out=$(push); rc=$?; [ "$rc" = 0 ] && grep -q v2 "$r/ran.log" && ok "a base prepush.sh older than the hand-over still runs and passes" || bad "oldbase: rc=$rc $out"
else
  echo "skip M8 test: bc9e8c5c not available"
fi

# M7: extend over a finding the implementer only marked fixed is refused (only the reviewer's verified counts)
newrepo claim; commit "fix: a (#5)" firmware/a.c
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null
rv verdict 5 "ok-after: M1"
commit "fix: unreviewed (#5)" firmware/b.c; u=$(git -C "$r" rev-parse HEAD)
rv resolve 5 M1 fixed "${u:0:9}"
rv extend 5 --to HEAD 2>/dev/null && bad "extend over a fixed (not verified) finding must be refused" || ok "extend is refused while a finding is only fixed"

# the inner run refuses a <gbase> that is not the one it computes itself
newrepo gbasemis; mkdir -p "$tmp/innercopy"; cp "$r/tools/gate/prepush.sh" "$tmp/innercopy/prepush.sh"; commit "fix: a (#5)" firmware/a.c
out=$(cd "$r" && AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash "$tmp/innercopy/prepush.sh" --gate-inner "$(git rev-parse HEAD)" "$r/tools/gate" "$base" 2>&1); rc=$?
[ "$rc" != 0 ] && grep -q "does not match" <<<"$out" && ok "--gate-inner with a mismatching gbase is refused" || bad "gbase mismatch: rc=$rc $out"

newrepo noorchrec noorchrec; commit "fix: a (#5)" firmware/a.c; review 5 rv ok-to-merge
check; expect "a tree without orchrec.py fails closed" 1

newrepo invalidbase; commit "fix: a" firmware/a.c
out=$(cd "$r" && env LICHEN_ORCH_DIR="$orch" python3 -I tools/gate/review_check.py 0000000000000000000000000000000000000000 HEAD 2>&1); rc=$?
expect "no valid base: every commit no remote has is checked" 1

# #905: a rebased, verified record passes; changed code still blocks; yard approval lets a blocked issue through
newrepo rebased; commit "fix: a (#5)" firmware/a.c; old_a=$(git -C "$r" rev-parse HEAD)
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..HEAD" >/dev/null; rv verdict 5 "ok-after: M1"
commit "fix: review fix (#5)" firmware/b.c; old_fix=$(git -C "$r" rev-parse HEAD)
git -C "$r" checkout -q -b moved "$base"; commit "docs: moved" docs/m.md
git_t -C "$r" cherry-pick "$old_a" "$old_fix" >/dev/null; new_fix=$(git -C "$r" rev-parse HEAD)
rv resolve 5 M1 verified "$new_fix" && ok "verified accepts a rebased commit with the same patch id" || bad "rebased verified"
grep -q "verified:$new_fix" "$orch/reviews/5-rv.md" && grep -q "^rebased: $new_fix <- $old_fix" "$orch/reviews/5-rv.md" && ok "both SHAs are recorded" || bad "rebased record: $(cat "$orch/reviews/5-rv.md")"
check; expect "a rebased, verified record passes the gate" 0
git -C "$r" checkout -q -b changed "$base"; commit "docs: moved too" docs/m2.md; git_t -C "$r" cherry-pick "$old_a" >/dev/null; commit "fix: other code (#5)" firmware/c.c
rv resolve 5 M1 verified "$(git -C "$r" rev-parse HEAD)" 2>/dev/null && bad "differing patch id must be refused" || ok "a rebased commit whose patch id differs is refused"
newrepo rebasedtip; commit "fix: a (#5)" firmware/a.c; old=$(git -C "$r" rev-parse HEAD)
rv add 5 rv --sev medium --file a:1 --summary s --fix f --range "$base..$old" >/dev/null; rv resolve 5 M1 verified "$old"
git -C "$r" checkout -q -b moved "$base"; commit "docs: moved" docs/m.md; git_t -C "$r" cherry-pick "$old" >/dev/null
rv extend 5 --to HEAD && ok "extend accepts the range end rebased" || bad "extend rebased tip"
newrepo yardok; commit "fix: a (#5)" firmware/a.c; review 5 rv pending
check; expect "a blocking record with yard exit 1 stays blocked" 1
check YARD_RC=2; expect "yard exit 2 is a refusal" 1
check PATH="$tmp/nobin"; expect "a missing yard binary is a refusal" 1
check YARD_RC=0; expect "yard exit 0 lets the blocked issue pass" 0
check YARD_RC=0 LICHEN_REVIEW_OVERRIDE=""; expect "yard approval needs no override" 0
check YARD_RC=0 YARD_OUT='{"approved":true,"reviews":[]}'; expect "a vacuous approval (no review) is a refusal" 1
check YARD_RC=0 YARD_OUT='not json'; expect "malformed yard JSON is a refusal" 1
check YARD_RC=0 YARD_OUT='{"approved":false,"reviews":[{"by":"x"}]}'; expect "approved false with exit 0 is a refusal" 1
review 5 rv pending; check YARD_RC=0; expect "yard clears a pending (stale) record" 0
review 5 rv "ok-after: M1" open; check YARD_RC=0; expect "yard clears a record with open findings" 0
review 5 rv not-ok; check YARD_RC=0; expect "a not-ok record is not cleared by yard exit 0" 1
review 5 rv changes-requested; check YARD_RC=0; expect "a changes-requested record is not cleared by yard" 1

# override: passes, is logged with the reason; a state dir that cannot be written refuses
newrepo override; commit "fix: a" firmware/a.c
check LICHEN_REVIEW_OVERRIDE="owner says so"; expect "the owner override passes" 0
grep -q "owner says so" "$orch/gate-overrides.log" 2>/dev/null && ok "the override is logged with its reason" || bad "override log: $(cat "$orch/gate-overrides.log" 2>&1)"
grep -q "(no issue)" "$orch/gate-overrides.log" && ok "the log names what was waived" || bad "log content"
check LICHEN_REVIEW_OVERRIDE="   "; expect "a blank override reason does not override" 1
find "$orch" -delete; : > "$orch"
check LICHEN_REVIEW_OVERRIDE="x"; expect "an override that cannot be logged is refused" 1
rm -f "$orch"; mkdir -p "$orch/reviews"

# through prepush.sh: an issue with a not-ok review is refused before any gate runs; once ok it passes and runs the gate
newrepo viapush; commit "fix(firmware): thing (#5)" firmware/a.c; : > "$r/firmware/build.sh"; git -C "$r" add -A; git_t -C "$r" commit -qm "build (#5)"
push() { (cd "$r" && : > ran.log; env LICHEN_ORCH_DIR="$orch" GATE_CMD_RUST='echo v2 >> ran.log' AGENT_PREPUSH_SHA="$(git rev-parse HEAD)" bash tools/gate/prepush.sh "$base" 2>&1); }
echo ran.log >> "$r/.git/info/exclude"; review 5 rv not-ok
out=$(push); rc=$?; [ "$rc" != 0 ] && [ ! -s "$r/ran.log" ] && ok "prepush refuses a push blocked by a not-ok review before any gate" || bad "prepush not-ok: rc=$rc ran=$(cat "$r/ran.log") $out"
review 5 rv ok-to-merge
out=$(push); rc=$?; [ "$rc" = 0 ] && grep -q v2 "$r/ran.log" && ok "prepush runs the gates for a reviewed push" || bad "prepush reviewed: rc=$rc $out"

[ "$fails" = 0 ] && echo "gate_review_test: all passed" || { echo "gate_review_test: $fails failed" >&2; exit 1; }
