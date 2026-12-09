#!/usr/bin/env bash
# Main only (#726): install the lichen-bench binary that tools/agent-bench.sh runs for agents.
#
#   tools/agent-bench-install.sh <path/to/lichen-bench>
#   tools/agent-bench-install.sh --origin
#
# Build it from a reviewed origin/main checkout (`cargo build --release` in bench/), never from an agent's
# unreviewed slot: the bench lock and the region checks agents rely on live in that binary. The guard hook refuses
# this script to agents. Writes $HOME/.local/state/lichen-orch/bin/lichen-bench (0555) and a .source line (sha256, commit) that
# agent-bench.sh checks before every run.
#
# --origin: fetch origin, put a private detached checkout ($HOME/.local/state/lichen-orch/bench-src, not a pool slot)
# on origin/main, and rebuild and install only when bench/ or boot/ (its path dependency) differ from the installed
# commit's. Main runs it after every push to main; with no bench change it is a no-op.
set -euo pipefail
[ $# -eq 1 ] || { echo "usage: agent-bench-install.sh <path/to/lichen-bench> | --origin" >&2; exit 2; }
dir=$HOME/.local/state/lichen-orch/bin

if [ "$1" = --origin ]; then
  repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
  srcdir=$HOME/.local/state/lichen-orch/bench-src
  git -C "$repo" fetch -q origin main
  tip=$(git -C "$repo" rev-parse origin/main)
  have=$(cut -d' ' -f2 "$dir/lichen-bench.source" 2>/dev/null || true)
  if [ -n "$have" ] && git -C "$repo" cat-file -e "$have^{commit}" 2>/dev/null &&
    git -C "$repo" diff --quiet "$have" "$tip" -- bench boot; then
    echo "lichen-bench current: installed $have, bench/ and boot/ unchanged up to origin/main ${tip:0:8}"
    exit 0
  fi
  if [ ! -e "$srcdir/.git" ]; then
    git -C "$repo" worktree add -q --detach "$srcdir" "$tip"
  else
    git -C "$srcdir" checkout -q --detach "$tip"
  fi
  [ -z "$(git -C "$srcdir" status --porcelain)" ] || { echo "refusing: $srcdir has local changes" >&2; exit 1; }
  cargo build -q --locked --release --manifest-path "$srcdir/bench/Cargo.toml" --target-dir "$srcdir/bench/target"
  set -- "$srcdir/bench/target/release/lichen-bench"
fi

src=$1
[ -x "$src" ] || { echo "refusing: $src is not an executable" >&2; exit 1; }
"$src" --help 2>/dev/null | grep -q 'Lichen v3 bench' || { echo "refusing: $src is not lichen-bench" >&2; exit 1; }
mkdir -p "$dir"
commit=$(git -C "$(dirname "$src")" rev-parse --short=8 HEAD 2>/dev/null || echo unknown)
install -m 0555 "$src" "$dir/lichen-bench.new"  # read-only: no open for write, also through a hard link
mv -f "$dir/lichen-bench.new" "$dir/lichen-bench"
printf '%s %s %s\n' "$(sha256sum "$dir/lichen-bench" | cut -d' ' -f1)" "$commit" "$(date -u +%FT%TZ)" > "$dir/lichen-bench.source"
echo "installed lichen-bench from $commit"
