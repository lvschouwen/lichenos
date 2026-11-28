#!/bin/bash
# usage: publish-review.sh <review record> [--post]
# Prints the gh command that posts a review record to its issue; main runs it (agents cannot write to
# GitHub). With --post it runs the command. The record is the comment body as it is.
set -eu
F="${1:?usage: publish-review.sh <review record> [--post]}"
[ -f "$F" ] || { echo "no such file: $F" >&2; exit 1; }
N="$(sed -n 's/^issue:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$F" | head -1)"
[ -n "$N" ] || { echo "no issue: header in $F" >&2; exit 1; }
CMD=(gh issue comment "$N" -R lvschouwen/lichenos-why2025-badge --body-file "$F")
if [ "${2:-}" = "--post" ]; then
  exec "${CMD[@]}"
fi
printf '%q ' "${CMD[@]}"
echo
