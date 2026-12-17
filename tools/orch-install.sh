#!/usr/bin/env bash
# Main only (#900): build and install the lichen-orch binary that build.sh, check.sh and every agent call run.
#
#   tools/orch-install.sh
#
# Builds orch/ in release mode from a clean checkout of the CURRENT COMMIT (git archive: uncommitted edits and untracked
# files never reach the binary), copies it to $HOME/.local/state/lichen-orch/bin/lichen-orch (0555, atomic rename) with a
# .source line (sha256, commit, time) next to it, then asks a running daemon to quit so the next call starts the new
# one. Jobs that run go on (they are systemd units). The guard hook refuses this script to agents.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
state=$HOME/.local/state/lichen-orch
dir=$state/bin
commit=$(git -C "$repo" rev-parse --short=8 HEAD)
src=$(mktemp -d "${TMPDIR:-/tmp}/orch-install.XXXXXX")
trap 'rm -rf -- "$src"' EXIT
git -C "$repo" archive HEAD orch | tar -x -C "$src"
cargo build -q --locked --release --manifest-path "$src/orch/Cargo.toml" --target-dir "$src/target"
bin=$src/target/release/lichen-orch
[ -x "$bin" ] || { echo "orch-install: no binary built" >&2; exit 1; }
"$bin" --help 2>/dev/null | grep -q 'host-side coordinator' || { echo "orch-install: $bin is not lichen-orch" >&2; exit 1; }
mkdir -p "$dir"
install -m 0555 "$bin" "$dir/lichen-orch.new"
mv -f "$dir/lichen-orch.new" "$dir/lichen-orch"
printf '%s %s %s\n' "$(sha256sum "$dir/lichen-orch" | cut -d' ' -f1)" "$commit" "$(date -u +%FT%TZ)" >"$dir/lichen-orch.source.new"
mv -f "$dir/lichen-orch.source.new" "$dir/lichen-orch.source"
# a daemon that is up runs the old binary: ask it to leave (never start one just to stop it)
if systemctl --user -q is-active lichen-orchd.service; then "$dir/lichen-orch" quit || echo "orch-install: the old daemon did not take quit; see lichen-orch doctor" >&2; fi
echo "installed lichen-orch from $commit"
