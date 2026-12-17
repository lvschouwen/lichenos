#!/usr/bin/env bash
# #678: a stamped HEAD must not cover uncommitted work, whatever git config or a -c on the push says about untracked
# files and submodules, and a git error never reads as clean. Each case stamps a clean tree through a passing fake
# gate, dirties the tree, then runs a recording fake gate: it must run (a stamp would have skipped it) and report
# that it did not stamp. Without --untracked-files=all --ignore-submodules=none in check.sh the config cases fail.
set -uo pipefail
PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fixtures/no-yard:$PATH"; export PATH # #901: a call to the real yard fails the suite (tripwire)
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../gate" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
touch "$tmp/.gate-test-root"
fail() { echo "FAIL: $*" >&2; exit 1; }
n=0
git_t() { git -c user.email=t@example.invalid -c user.name=t "$@"; }

# newrepo: a repo under $tmp with check.sh and a submodule "sub"; sets r and leaves a clean tree already gated green
newrepo() {
  n=$((n + 1)); r="$tmp/repo$n"; local sub_src="$tmp/subsrc$n"
  git init -q -b main "$sub_src"; echo s > "$sub_src/s.txt"; git -C "$sub_src" add -A; git_t -C "$sub_src" commit -qm s
  git init -q -b main "$r"; mkdir -p "$r/tools/gate"
  cp "$src/check.sh" "$src/select.py" "$r/tools/gate/"
  echo x > "$r/tracked.txt"; git -C "$r" add -A; git_t -C "$r" commit -qm base
  git_t -C "$r" -c protocol.file.allow=always submodule add -q "$sub_src" sub >/dev/null 2>&1
  git_t -C "$r" commit -qm sub
  gate "true" >/dev/null || fail "setup: a clean passing gate failed"
}
# gate <cmd> [env...]: runs check.sh v2 with GATE_CMD_RUST=<cmd>
gate() { local c=$1; shift; (cd "$r" && env "$@" GATE_TEST_ROOT="$tmp" GATE_CMD_RUST="$c" tools/gate/check.sh v2 2>&1); }
# expect_runs <label> [env...]: the recording gate must run and must report that nothing was stamped
expect_runs() {
  local label=$1; shift; local out; rm -f "$tmp/ran"
  out=$(gate "touch $tmp/ran" "$@")
  [ -e "$tmp/ran" ] || fail "$label: a green gate covered a dirty tree, the gate was skipped: $out"
  case $out in *"not stamped"*) ;; *) fail "$label: no 'not stamped' report: $out" ;; esac
  echo "ok   $label"
}

newrepo; echo wip > "$r/untracked.txt"
expect_runs "untracked file"
newrepo; echo wip > "$r/untracked.txt"; git -C "$r" config status.showUntrackedFiles no
expect_runs "untracked file, status.showUntrackedFiles=no"
newrepo; echo wip > "$r/untracked.txt"
expect_runs "untracked file, -c on the push (GIT_CONFIG_PARAMETERS)" GIT_CONFIG_PARAMETERS="'status.showuntrackedfiles=no'"
newrepo; echo wip > "$r/untracked.txt"
expect_runs "untracked file, -c on the push (GIT_CONFIG_COUNT)" GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=status.showUntrackedFiles GIT_CONFIG_VALUE_0=no
newrepo; echo more >> "$r/tracked.txt"
expect_runs "modified file"
newrepo; echo more >> "$r/tracked.txt"; git -C "$r" add tracked.txt
expect_runs "staged file"
newrepo; echo new > "$r/new.txt"; git -C "$r" add new.txt
expect_runs "staged new file"
newrepo; echo dirty >> "$r/sub/s.txt"; git -C "$r" config submodule.sub.ignore all
expect_runs "dirty submodule, submodule.sub.ignore=all"
newrepo; echo dirty >> "$r/sub/s.txt"; git -C "$r" config diff.ignoreSubmodules all
expect_runs "dirty submodule, diff.ignoreSubmodules=all"
newrepo; echo wip > "$r/sub/untracked.txt"; git -C "$r" config submodule.sub.ignore all
expect_runs "untracked file inside a submodule, ignore=all"
newrepo; echo more >> "$r/tracked.txt"; git -C "$r" update-index --assume-unchanged tracked.txt
expect_runs "modified file hidden by assume-unchanged"
newrepo; echo more >> "$r/tracked.txt"; git -C "$r" update-index --skip-worktree tracked.txt
expect_runs "modified file hidden by skip-worktree"
newrepo; printf 'garbage' > "$r/.git/index"
expect_runs "unreadable index (a git status error is not clean)"

# control: a clean tree still honours the green result
newrepo; rm -f "$tmp/ran"; out=$(gate "touch $tmp/ran") || fail "control: clean rerun failed: $out"
[ ! -e "$tmp/ran" ] || fail "control: a clean, already green tree ran the gate again"
echo "gate_dirty_test: ok"
