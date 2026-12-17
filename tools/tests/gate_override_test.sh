#!/usr/bin/env bash
# #672: tools/gate/check.sh enables the GATE_CMD_* overrides only through a marker file in the harness's own temp
# root, in a repo without a remote; an inherited TMPDIR or a root without the marker enables nothing. A fake v2
# gate that records itself shows whether the override was honoured (the real v2 command fails: no firmware/build.sh).
set -uo pipefail
PATH="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fixtures/no-yard:$PATH"; export PATH # #901: a call to the real yard fails the suite (tripwire)
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/../gate" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
mkdir -p "$tmp/parent/repo/tools/gate"
r="$tmp/parent/repo"
git init -q -b main "$r"
cp "$here/check.sh" "$here/select.py" "$r/tools/gate/"
git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm base
# run <root> [env...]: 0 when the fake gate ran
run() { local root=$1; shift; rm -f "$tmp/ran"
  # a new tree each time: an earlier green run would otherwise skip the gate and hide the result
  echo "$RANDOM$RANDOM" > "$r/n" && git -C "$r" add -A && git -C "$r" -c user.email=t@example.invalid -c user.name=t commit -qm n
  (cd "$r" && env "$@" GATE_TEST_ROOT="$root" GATE_CMD_RUST="touch $tmp/ran" tools/gate/check.sh v2 >/dev/null 2>&1); [ -e "$tmp/ran" ]; }

run "$tmp/parent" && fail "an override ran without the marker file"
run "$tmp/parent" TMPDIR="$tmp" && fail "TMPDIR enabled the override without the marker"
touch "$tmp/parent/.gate-test-root"
run "$tmp/parent" || fail "control: a marked root without a remote must honour the override"
git -C "$r" remote add origin https://example.invalid/x.git
run "$tmp/parent" && fail "a repo with a remote enabled the override"
git -C "$r" remote remove origin
run "$tmp" && fail "a root that does not contain the repo's marker enabled the override"
echo "gate_override_test: ok"
