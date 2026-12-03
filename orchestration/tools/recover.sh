#!/bin/bash
# Read-only startup report after a /clear or a lost session (orchestration/records.md).
# Never deletes, resets or cleans anything. Run from any checkout; --repo overrides the repo.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
exec python3 -I "$HERE/recover.py" "$@"
