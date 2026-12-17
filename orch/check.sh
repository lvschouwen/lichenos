#!/usr/bin/env bash
# The lichen-orch gate (#900): fmt, host tests (the integration tests run the real binary against a temp
# LICHEN_ORCH_DIR), clippy -D warnings, the licence check. Its own workspace; run by ./check.sh. Host code only: always
# --target $HOST (the root toolchain file lists the riscv target).
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
step() { printf '\n== %s\n' "$*"; }
export CARGO_TERM_COLOR=never
# the tests start a daemon of their own (its own state dir, its own unit) and never read the real limits
export LICHEN_ORCH_LIMITS=${LICHEN_ORCH_LIMITS:-disk=100,tmp=100}

step "rustfmt"
cargo fmt --all -- --check

step "host tests (lichen-orch; real binary, temp state dir)"
cargo test --locked -q --target $HOST

step "clippy -D warnings"
cargo clippy --locked -q --all-targets --target $HOST --target-dir target/clippy -- -D warnings

step "licences (MIT, Apache-2.0, Unicode-3.0, ISC or 0BSD)"
cargo metadata --locked --format-version 1 | python3 -I ../tools/check_licences.py --stdin

printf '\norch/check.sh: OK\n'
