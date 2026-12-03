#!/usr/bin/env bash
# #666 end to end through the REAL shared hook (~/.claude/bin/agent-pre-push): with PREPUSH_ALWAYS=1 a whole-tree
# green stamp no longer skips the change-aware gates, so a wip commit or a failing v3 gate is still refused; without
# it the stamp skips everything (the control, proving the test bites). Written by main: the agent guard keeps stamp
# names out of agent-written files. Skips (exit 0) when the hook is not installed.
set -uo pipefail
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
hook=${AGENT_PRE_PUSH:-$HOME/.claude/bin/agent-pre-push}
[ -x "$hook" ] || { echo "gate_hook_e2e_test: skipped (no $hook)"; exit 0; }
src=$(cd "$(dirname "${BASH_SOURCE[0]}")/../gate" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
touch "$tmp/.gate-test-root"
export GATE_TEST_ROOT=$tmp
export LICHEN_ORCH_DIR=$tmp/orch LICHEN_REVIEW_OVERRIDE=test # the commits here carry no review records (#679)
fail() { echo "FAIL: $*" >&2; exit 1; }
g() { git -c user.email=t@example.invalid -c user.name=t "$@"; }

r="$tmp/repo"
git init -q -b main "$r"
mkdir -p "$r/tools/gate" "$r/.claude" "$r/firmware" "$r/v3" "$r/docs"
cp "$src/select.py" "$src/check.sh" "$src/prepush.sh" "$src/review_check.py" "$r/tools/gate/"
printf '#!/bin/sh\nexit 0\n' > "$r/firmware/build.sh"
printf '#!/bin/sh\nexit 0\n' > "$r/v3/check.sh"
chmod +x "$r/firmware/build.sh" "$r/v3/check.sh"
printf 'CHECK=true\nPREPUSH_BRANCHES=main v3\nPREPUSH_CHECK=tools/gate/prepush.sh\nPREPUSH_ALWAYS=1\n' > "$r/.claude/agent-wt.conf"
echo base > "$r/docs/a.md"
g -C "$r" add -A && g -C "$r" commit -qm base
base=$(git -C "$r" rev-parse HEAD)
common=$(git -C "$r" rev-parse --path-format=absolute --git-common-dir)

stamp_tree() { mkdir -p "$common/agent-green"; touch "$common/agent-green/.green-$(git -C "$r" rev-parse 'HEAD^{tree}')"; }
push() { (cd "$r" && printf 'refs/heads/main %s refs/heads/main %s\n' "$(git rev-parse HEAD)" "$base" \
  | GATE_CMD_V2=true GATE_CMD_V3="${V3:-true}" "$hook" 2>&1); }

# (a) a wip commit under a whole-tree stamp is still refused
echo x >> "$r/docs/a.md"; g -C "$r" commit -qam 'wip(docs): x'; stamp_tree
out=$(push) && fail "(a) wip commit passed under a stamp: $out"
case $out in *wip*) ;; *) fail "(a) refused, but not by the wip guard: $out" ;; esac

# (b) a v3 change with a failing v3 gate under a whole-tree stamp is still refused
g -C "$r" reset -q --hard "$base"
echo 'fn f() {}' > "$r/v3/a.rs"; g -C "$r" add -A; g -C "$r" commit -qm 'feat(v3): a'; stamp_tree
out=$(V3=false push) && fail "(b) failing v3 gate passed under a stamp: $out"
case $out in *"gate v3"*) ;; *) fail "(b) refused, but the v3 gate did not run: $out" ;; esac
out=$(push) || fail "(b) passing v3 gate refused: $out"

# control: without PREPUSH_ALWAYS the whole-tree stamp skips the wip guard (so (a) really tests the setting)
g -C "$r" reset -q --hard "$base"
sed -i '/^PREPUSH_ALWAYS=/d' "$r/.claude/agent-wt.conf"; g -C "$r" commit -qam 'wip(conf): drop always'; stamp_tree
out=$(push) || fail "control: without PREPUSH_ALWAYS the stamp did not skip: $out"
case $out in *"green stamp"*) ;; *) fail "control: expected the stamp skip: $out" ;; esac
echo "gate_hook_e2e_test: ok"
