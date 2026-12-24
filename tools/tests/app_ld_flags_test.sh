#!/usr/bin/env bash
# Host test for tools/app_ld_flags.sh (#826): a changed link script forces a relink, an unchanged one does not.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=tools/app_ld_flags.sh
. "$here/../app_ld_flags.sh"
WORDS='' # the test builds for this computer, and that feature is the P4's
tmp=$(mktemp -d); trap 'rm -r "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
mkdir -p "$tmp/c/src"
printf '[package]\nname = "ldfix"\nversion = "0.0.0"\nedition = "2021"\n' > "$tmp/c/Cargo.toml"
echo 'fn main() {}' > "$tmp/c/src/main.rs"
ld=$tmp/app.ld
build() { (cd "$tmp/c" && RUSTFLAGS="$(app_ld_flags "$ld")" cargo build --offline --target-dir "$tmp/t" 2>&1); }

echo 'TEXT = 0x48100000;' > "$ld"
build | grep -q Compiling || fail "first build did not compile"
build | grep -q Compiling && fail "an unchanged link script recompiled"
echo 'TEXT = 0x48200000;' > "$ld"
build | grep -q Compiling || fail "a moved link address reused the stale build"
build | grep -q Compiling && fail "rebuild after the change is not stable"
echo "ok"
