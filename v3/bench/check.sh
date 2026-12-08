#!/usr/bin/env bash
# The lichen-bench gate (#661): fmt, clippy -D warnings, host tests (Rust and the flash-host helper's Python tests),
# the licence check. Its own workspace; run by v3/check.sh. Host code only: always --target $HOST (v3's toolchain file
# lists the riscv target).
set -euo pipefail
cd "$(dirname "$0")"
HOST=x86_64-unknown-linux-gnu
step() { printf '\n== %s\n' "$*"; }
export CARGO_TERM_COLOR=never

step "rustfmt"
cargo fmt --all -- --check

step "host tests (lichen-bench; proptest; fake badge)"
cargo test --locked -q --target $HOST

step "flash-host helper tests (remote/capture.py)"
python3 -I -m unittest discover -s remote -p 'test_*.py'

step "clippy -D warnings"
cargo clippy --locked -q --all-targets --target $HOST --target-dir target/clippy -- -D warnings

step "licences (MIT, Apache-2.0, Unicode-3.0 or ISC)"
cargo metadata --locked --format-version 1 | python3 -I ../tools/check_licences.py --stdin

printf '\nv3/bench/check.sh: OK\n'
