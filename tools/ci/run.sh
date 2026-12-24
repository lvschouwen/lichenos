#!/usr/bin/env bash
# The independent host-side runner (#861 WP5; no GitHub Actions, owner rule): runs the host tiers of a checkout and prints
# one result line, and with --post puts that line as a comment on a standing GitHub issue through `gh` (the issue number
# is a parameter; no token, secret or path is read, written or sent: the line holds the short sha, the branch, the verdict
# and the names of the failed tiers). The gate (./check.sh) stays the merge gate; this is the cheap, repeatable look
# between merges that a cron entry or a person starts.
#
#   tools/ci/run.sh [--issue N] [--post] [--tiers LIST] [--fuzz SECS] [--dir PATH] [--log-dir PATH]
#
# Tiers (default: all): kcore abi boot-core fs gfx audio ui link bt rng meshcore net linkhost littlefs platform (cargo test per crate,
# never --workspace), sdk bench (their own workspaces), py (tools unit tests), gate (the gate selector and shell tests),
# guards (agent and bench guard shell tests). `--tiers kcore,py` picks some. Exit 0 when every tier passed, 1 when one
# failed, 2 for a usage error, 3 when only the post failed. `--fuzz SECS` adds the nightly fuzz entry, but only when the
# machine is free (load below half the cores, no cargo or rustc running); otherwise it is skipped and the line says
# "fuzz skipped (busy)". Agents never use --post: writing to an issue is the main session's (or a cron entry's).
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
dir=$(cd "$here/../.." && pwd)
issue=${CI_ISSUE:-}
post=
tiers=
fuzz=
logdir=${CI_LOG_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/lichen-ci}
while [ $# -gt 0 ]; do
  case $1 in
    --issue) issue=${2:-}; shift 2 ;;
    --post) post=1; shift ;;
    --tiers) tiers=${2:-}; shift 2 ;;
    --fuzz) fuzz=${2:-}; shift 2 ;;
    --dir) dir=$(cd "${2:-}" && pwd) || exit 2; shift 2 ;;
    --log-dir) logdir=${2:-}; shift 2 ;;
    -h|--help) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "ci: unknown argument '$1'" >&2; exit 2 ;;
  esac
done
if [ -n "$post" ]; then
  [[ $issue =~ ^[0-9]{1,6}$ ]] || { echo "ci: --post needs --issue <number> (or CI_ISSUE)" >&2; exit 2; }
fi
[ -z "$fuzz" ] || [[ $fuzz =~ ^[0-9]{1,5}$ ]] || { echo "ci: --fuzz takes seconds" >&2; exit 2; }
cd "$dir" || exit 2
mkdir -p "$logdir" || exit 2
sha=$(git rev-parse --short=8 HEAD 2>/dev/null || echo unknown)
branch=$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)
dirty=
[ -z "$(git status --porcelain 2>/dev/null)" ] || dirty=-dirty
log="$logdir/ci-$sha-$(date +%Y%m%d-%H%M%S).log"
export CARGO_TERM_COLOR=never
HOST=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')

# one function per tier: a name outside the list can never reach a shell
t_kcore() { cargo test --locked -q -p lichen-kcore --target "$HOST"; }
t_abi() { cargo test --locked -q -p lichen-abi --target "$HOST"; }
t_boot_core() { (cd boot && cargo test --locked -q -p boot-core --features writer,c6img --target "$HOST"); }
t_fs() { cargo test --locked -q -p lichen-fs --target "$HOST"; }
t_gfx() { cargo test --locked -q -p lichen-gfx --target "$HOST"; }
t_audio() { cargo test --locked -q -p lichen-audio --target "$HOST"; }
t_ui() { cargo test --locked -q -p lichen-ui --target "$HOST"; }
t_link() { cargo test --locked -q -p lichen-link --target "$HOST"; }
t_bt() { cargo test --locked -q -p lichen-bt --target "$HOST"; }
t_rng() { cargo test --locked -q -p lichen-rng --target "$HOST"; }
t_meshcore() { cargo test --locked -q -p meshcore-proto --target "$HOST"; }
t_net() { cargo test --locked -q -p lichen-net --target "$HOST"; }
t_linkhost() { cargo test --locked -q -p lichen-link-host --target "$HOST"; }
t_littlefs() { cargo test --locked -q --manifest-path third_party/littlefs/Cargo.toml --target "$HOST" --target-dir target/littlefs; }
t_platform() { cargo test --locked -q -p lichen-platform-esp32p4 --target "$HOST"; }
t_sdk() { (cd sdk && cargo test --locked -q --target "$HOST"); }
t_bench() { (cd bench && cargo test --locked -q --target "$HOST"); }
t_py() { python3 -I -m unittest discover -s tools -p 'test_*.py'; }
t_gate() {
  python3 -I tools/gate/test_select.py || return 1
  local t
  for t in gate_prepush_test gate_legacy_stamp_test gate_override_test gate_dirty_test gate_review_test; do
    bash "tools/tests/$t.sh" || return 1
  done
}
t_guards() {
  local t
  for t in guard_agent_test guard_onair_test agent_bench_test; do
    bash "tools/tests/$t.sh" || return 1
  done
}
ALL=(kcore abi boot-core fs gfx audio ui link bt rng meshcore net linkhost littlefs platform sdk bench py gate guards)
if [ -n "$tiers" ]; then IFS=, read -r -a want <<<"$tiers"; else want=("${ALL[@]}"); fi
for w in "${want[@]}"; do
  case " ${ALL[*]} " in *" $w "*) ;; *) echo "ci: unknown tier '$w' (${ALL[*]})" >&2; exit 2 ;; esac
done

start=$SECONDS
{
  echo "ci $sha$dirty on $branch, $(date -u +%FT%TZ)"
  for w in "${want[@]}"; do
    echo "== tier $w"
    t0=$SECONDS
    if "t_${w//-/_}" 2>&1; then echo "== tier $w: pass ($((SECONDS - t0)) s)"; else echo "== tier $w: FAIL ($((SECONDS - t0)) s)"; fi
  done
} >"$log" 2>&1
# the verdicts come from the log, not from a variable a subshell could lose
mapfile -t failed < <(sed -n 's/^== tier \(.*\): FAIL.*/\1/p' "$log")

fuzz_note=
if [ -n "$fuzz" ]; then
  cores=$(nproc 2>/dev/null || echo 1)
  load=$(cut -d' ' -f1 /proc/loadavg 2>/dev/null || echo 99)
  running=$(( $(pgrep -x -c cargo 2>/dev/null || echo 0) + $(pgrep -x -c rustc 2>/dev/null || echo 0) ))
  if awk -v l="$load" -v c="$cores" 'BEGIN{exit !(l < c/2)}' && [ "$running" -eq 0 ]; then
    if [ -x tools/fuzz.sh ]; then
      if tools/fuzz.sh all "$fuzz" >>"$log" 2>&1; then fuzz_note=" fuzz ${fuzz}s ok"; else fuzz_note=" fuzz FAIL"; failed+=(fuzz); fi
    else
      fuzz_note=" fuzz skipped (no tools/fuzz.sh)"
    fi
  else
    fuzz_note=" fuzz skipped (busy)"
  fi
fi

secs=$((SECONDS - start))
if [ ${#failed[@]} -eq 0 ]; then verdict=PASS; else verdict="FAIL (${failed[*]})"; fi
line="ci $sha$dirty $branch: $verdict, ${#want[@]} tiers, ${secs}s$fuzz_note"
echo "$line"
echo "log: $log" >&2
if [ -n "$post" ]; then
  # one comment, the line only; a failed post is a failure of the reporting, not of the tiers (exit 3)
  if ! gh issue comment "$issue" --body "$line" >/dev/null; then
    echo "ci: could not post to issue #$issue" >&2
    [ ${#failed[@]} -eq 0 ] && exit 3
  fi
fi
[ ${#failed[@]} -eq 0 ]
