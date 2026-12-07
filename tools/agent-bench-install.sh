#!/usr/bin/env bash
# Main only (#726): install the lichen-bench binary that tools/agent-bench.sh runs for agents.
#
#   tools/agent-bench-install.sh <path/to/lichen-bench>
#
# Build it from a reviewed origin/v3 checkout (`cargo build --release` in v3/bench), never from an agent's
# unreviewed slot: the bench lock and the region checks agents rely on live in that binary. The guard hook refuses
# this script to agents. Writes $HOME/.local/state/lichen-orch/bin/lichen-bench (0555) and a .source line (sha256, commit) that
# agent-bench.sh checks before every run.
set -euo pipefail
[ $# -eq 1 ] || { echo "usage: agent-bench-install.sh <path/to/lichen-bench>" >&2; exit 2; }
src=$1
[ -x "$src" ] || { echo "refusing: $src is not an executable" >&2; exit 1; }
"$src" --help 2>/dev/null | grep -q 'Lichen v3 bench' || { echo "refusing: $src is not lichen-bench" >&2; exit 1; }
dir=$HOME/.local/state/lichen-orch/bin
mkdir -p "$dir"
commit=$(git -C "$(dirname "$src")" rev-parse --short=8 HEAD 2>/dev/null || echo unknown)
install -m 0555 "$src" "$dir/lichen-bench.new"  # read-only: no open for write, also through a hard link
mv -f "$dir/lichen-bench.new" "$dir/lichen-bench"
printf '%s %s %s\n' "$(sha256sum "$dir/lichen-bench" | cut -d' ' -f1)" "$commit" "$(date -u +%FT%TZ)" > "$dir/lichen-bench.source"
echo "installed lichen-bench from $commit"
