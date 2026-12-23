#!/usr/bin/env bash
# Host-wide heavy-build lock and resource preflight (#887). Sourced by build.sh and check.sh:
#
#   . tools/heavy-lock.sh; heavy_guard <label>
#
# One heavy build at a time across main, every worktree and every session: an flock on one file under
# ~/.local/state/lichen-orch (LICHEN_LOCK_DIR). The holder writes heavy.info next to it (pid, start time, tree, command,
# epoch). A waiter prints who holds the lock and how long, and gives up after LICHEN_LOCK_WAIT_S (default 5400 s). A
# nested call (check.sh -> build.sh) sees LICHEN_HEAVY_TOKEN, which names the holder, and passes without waiting.
# The kernel flock alone decides: there is no stale takeover. When the recorded holder is dead (an orphaned child still
# has the lock file open) or heavy.info does not describe the holder, the wait message names the processes that hold the
# file open and the wait goes on until LICHEN_LOCK_WAIT_S. A build coordinator may hold the lock SHARED for as long as
# its managed builds run (heavy.info names its own long-lived process); a hand-started build takes it EXCLUSIVE, so
# hand-started and managed builds wait for each other. The lock file's descriptor is closed for children that can
# outlive the build (sccache server), see heavy_fd.
#
# Preflight (after the lock is taken, a failed one builds nothing): free disk on the target filesystem
# (LICHEN_MIN_DISK_MB, default 20480) and available memory (LICHEN_MIN_MEM_MB, default 6144). LICHEN_PREFLIGHT=off skips it.
# Tests: LICHEN_MEMINFO and LICHEN_DF_MB replace the readings; LICHEN_LOCK_POLL_S (default 5) is the retry interval.

_hl_dir() { printf '%s' "${LICHEN_LOCK_DIR:-$HOME/.local/state/lichen-orch}"; }

# start time of a pid from /proc (field 22 of stat); empty when the pid is gone
_hl_start() {
  local s
  s=$(cat "/proc/$1/stat" 2>/dev/null) || return 0
  s=${s##*) }
  set -- $s
  printf '%s' "${20}"
}

_hl_info() { cat "$(_hl_dir)/heavy.info" 2>/dev/null || true; }

# the holder as one line, "" when the recorded holder is gone
_hl_holder_alive() {
  local pid st
  pid=$(sed -n 's/^pid=//p' <<<"$1")
  st=$(sed -n 's/^start=//p' <<<"$1")
  [ -n "$pid" ] && [ -n "$st" ] && [ "$(_hl_start "$pid")" = "$st" ]
}

_hl_describe() { # info text
  local pid tree cmd at now
  pid=$(sed -n 's/^pid=//p' <<<"$1"); tree=$(sed -n 's/^tree=//p' <<<"$1")
  cmd=$(sed -n 's/^cmd=//p' <<<"$1"); at=$(sed -n 's/^epoch=//p' <<<"$1")
  now=$(date +%s)
  printf 'pid %s, tree %s, command "%s", running %s s' "${pid:-?}" "${tree:-?}" "${cmd:-?}" "$((now - ${at:-$now}))"
}

heavy_preflight() {
  [ "${LICHEN_PREFLIGHT:-}" = off ] && return 0
  local min_disk=${LICHEN_MIN_DISK_MB:-20480} min_mem=${LICHEN_MIN_MEM_MB:-6144} disk mem
  disk=${LICHEN_DF_MB:-$(df -Pm . 2>/dev/null | awk 'NR == 2 { print $4 }')}
  mem=$(awk '$1 == "MemAvailable:" { kb = $2 } END { print int(kb / 1024) }' "${LICHEN_MEMINFO:-/proc/meminfo}")
  case $disk in '' | *[!0-9]*) echo "preflight: cannot read free disk space; build refused" >&2; return 1 ;; esac
  if [ "$disk" -lt "$min_disk" ]; then
    echo "preflight: only $disk MB free on the build filesystem (need $min_disk MB, LICHEN_MIN_DISK_MB); nothing was built" >&2
    return 1
  fi
  if [ "${mem:-0}" -lt "$min_mem" ]; then
    echo "preflight: only ${mem:-0} MB memory available (need $min_mem MB, LICHEN_MIN_MEM_MB); nothing was built" >&2
    return 1
  fi
}

# "pid name" of the processes (other than this one) that have the lock file open, at most five; "unknown" when none is readable
_hl_openers() { # lockfile
  local key p pids out=""
  key=$(stat -Lc '%d:%i' "$1" 2>/dev/null) || { printf unknown; return 0; }
  # one stat for all descriptors: a stat and a grep per process took minutes on a busy host (#887). A descriptor that
  # closes meanwhile fails stat, not the search.
  pids=$(printf '%s\0' /proc/[0-9]*/fd/* | xargs -0 stat -Lc '%d:%i %n' 2>/dev/null |
    awk -F'[ /]' -v key="$key" -v me="$$" '$1 == key && $4 != me && !seen[$4]++ && ++n <= 5 { print $4 }') || true
  for p in $pids; do
    out+="${out:+, }$p $(cat /proc/"$p"/comm 2>/dev/null || echo '?')"
  done
  printf '%s' "${out:-unknown}"
}

_hl_wait_msg() { # info lockfile label
  if _hl_holder_alive "$1"; then
    printf 'heavy lock: waiting for %s (this run: %s in %s)' "$(_hl_describe "$1")" "$3" "$PWD"
    case $(sed -n 's/^cmd=//p' <<<"$1") in # the cmd line only: a tree path with the word is no coordinator
      *switchyard* | *coordinator*) printf '. A build coordinator holds the lock for its managed builds: run this build through the coordinator instead' ;;
    esac
  else
    printf 'heavy lock: held by %s; heavy.info does not name a live holder (%s) (this run: %s in %s)' \
      "$(_hl_openers "$2")" "$([ -n "$1" ] && echo "last recorded: $(_hl_describe "$1")" || echo "none recorded")" "$3" "$PWD"
  fi
}

# take the lock for this process (and everything it runs, through the token)
_hl_take() { # label
  local dir lock fd i=0 waited=0 wait_s=${LICHEN_LOCK_WAIT_S:-5400} info
  dir=$(_hl_dir); mkdir -p "$dir" || return 1
  lock=$dir/heavy.lock
  while :; do
    exec {fd}>>"$lock" || return 1
    if flock -n "$fd"; then
      # an older script may have replaced the file between open and lock: the lock counts on the current inode only
      if [ "$(stat -Lc %i "/proc/self/fd/$fd")" = "$(stat -c %i "$lock" 2>/dev/null)" ]; then break; fi
      exec {fd}>&-; continue
    fi
    exec {fd}>&- # before any $(...): a subshell would inherit the descriptor and show up as a holder
    info=$(_hl_info)
    [ $((i % 12)) = 0 ] && echo "$(_hl_wait_msg "$info" "$lock" "$1")" >&2
    if [ "$waited" -ge "$wait_s" ]; then
      echo "heavy lock: gave up after $waited s; $(_hl_wait_msg "$info" "$lock" "$1" | sed 's/^heavy lock: //'). Retry later or set LICHEN_LOCK_WAIT_S" >&2
      return 1
    fi
    sleep "${LICHEN_LOCK_POLL_S:-5}"; waited=$((waited + ${LICHEN_LOCK_POLL_S:-5})); i=$((i + 1))
  done
  HEAVY_FD=$fd
  LICHEN_HEAVY_TOKEN="$$-$(date +%s%N)"
  printf 'pid=%s\nstart=%s\ntree=%s\ncmd=%s\nepoch=%s\ntoken=%s\n' "$$" "$(_hl_start $$)" "$PWD" "$1" "$(date +%s)" \
    "$LICHEN_HEAVY_TOKEN" >"$dir/heavy.info.$$" && mv -f "$dir/heavy.info.$$" "$dir/heavy.info"
  export LICHEN_HEAVY_TOKEN
}

# Re-entrant: a process under a live holder with the matching token passes. Anything else takes the lock.
heavy_lock() { # label
  local info
  if [ -n "${LICHEN_HEAVY_TOKEN:-}" ]; then
    info=$(_hl_info)
    if [ "$(sed -n 's/^token=//p' <<<"$info")" = "$LICHEN_HEAVY_TOKEN" ] && _hl_holder_alive "$info"; then return 0; fi
    unset LICHEN_HEAVY_TOKEN # a token of a finished run: nothing to inherit
  fi
  _hl_take "$1"
}

# The guard of a heavy entry point: preflight first (a refused build never waits for the lock), then the lock.
heavy_guard() { # label
  local before=${LICHEN_HEAVY_TOKEN:-}
  heavy_lock "$1" || exit 1
  [ -n "$before" ] && [ "$before" = "${LICHEN_HEAVY_TOKEN:-}" ] && return 0 # nested under the holder: already checked
  heavy_preflight || exit 1
}

# for a daemon a build starts (sccache --start-server): run it without the lock descriptor so it cannot outlive the
# build holding the lock
heavy_fd() { if [ -n "${HEAVY_FD:-}" ]; then eval "\"\$@\" ${HEAVY_FD}>&-"; else "$@"; fi; }
