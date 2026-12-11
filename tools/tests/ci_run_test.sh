#!/usr/bin/env bash
# tools/ci/run.sh (#861 WP5): the argument checks, and the verdict line for a passing and a failing tier in a temp repo
# (the `py` tier runs the repo's tools unit tests). Never posts. Standalone: bash tools/tests/ci_run_test.sh
set -uo pipefail
src=$(cd "$(dirname "$0")/../.." && pwd)
tmp=$(mktemp -d)
trap 'find "$tmp" -delete' EXIT
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1" >&2; fails=$((fails + 1)); }
run() { out=$(bash "$tmp/r/tools/ci/run.sh" --log-dir "$tmp/logs" "$@" 2>/dev/null); rc=$?; }

mkdir -p "$tmp/r/tools/ci" "$tmp/logs" && cp "$src/tools/ci/run.sh" "$tmp/r/tools/ci/" && cd "$tmp/r" || exit 1
git init -q -b main . && git config user.email t@example.invalid && git config user.name t
cat > tools/test_good.py <<'PY'
import unittest
class T(unittest.TestCase):
    def test_ok(self):
        self.assertTrue(True)
PY
git add -A && git commit -qm base

run --tiers py
[ "$rc" = 0 ] && grep -qE '^ci [0-9a-f]{8} main: PASS, 1 tiers, [0-9]+s$' <<<"$out" && ok "a passing tier gives one PASS line" || bad "pass: rc=$rc $out"
ls "$tmp/logs"/ci-*.log >/dev/null 2>&1 && ok "the log is kept" || bad "no log"

cat > tools/test_bad.py <<'PY'
import unittest
class T(unittest.TestCase):
    def test_bad(self):
        self.fail("on purpose")
PY
run --tiers py
[ "$rc" = 1 ] && grep -q 'FAIL (py)' <<<"$out" && grep -q -- '-dirty' <<<"$out" && ok "a failing tier names itself, and the dirty tree shows" || bad "fail: rc=$rc $out"

run --tiers nonsense; [ "$rc" = 2 ] && ok "an unknown tier is a usage error" || bad "unknown tier rc=$rc"
run --post --tiers py; [ "$rc" = 2 ] && ok "--post without an issue is refused before anything runs" || bad "post without issue rc=$rc"
run --post --issue '1;ls' --tiers py; [ "$rc" = 2 ] && ok "the issue is a number only" || bad "issue injection rc=$rc"
run --fuzz abc --tiers py; [ "$rc" = 2 ] && ok "--fuzz takes seconds" || bad "fuzz arg rc=$rc"
run --bogus; [ "$rc" = 2 ] && ok "an unknown argument is refused" || bad "bogus rc=$rc"

[ "$fails" = 0 ] && echo "ci_run_test: all passed" || { echo "ci_run_test: $fails failed" >&2; exit 1; }
