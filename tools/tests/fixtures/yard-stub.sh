#!/usr/bin/env bash
# A stand-in for the `yard` CLI (#901), copied as `yard` into a test's own bin dir. State lives in $YARD_STUB_DIR:
#   calls          one line per call: its arguments
#   unregistered   (file) `project list` answers with no project; list_fail: it fails
#   run_rc         exit code of `run` (default 0)
#   lease_deny     (file) `lease acquire` refuses, as if somebody else held the badge
#   renew_fail, release_fail, list_fail_lease   (files) the matching lease call fails
#   acquire_garbage  (file) `lease acquire` grants the lease but prints an unreadable answer
#   leases         one line per lease: "<id> <owner> <state>"
# The repository it registers is $YARD_STUB_REPO. Nothing here reaches a real coordinator.
set -u
d=${YARD_STUB_DIR:?}
printf '%s\n' "$*" >>"$d/calls"
# a call made while bench.lock exists ($YARD_STUB_LOCK), for the test that no yard call sits in the create-to-write window
[ -n "${YARD_STUB_LOCK:-}" ] && [ -e "$YARD_STUB_LOCK" ] && printf '%s\n' "$*" >>"$d/calls_with_file"
# a failure as real yard prints it: with --json {"error": ...} on stdout and nothing on stderr, else a line on stderr; exit 2
die() { case " $* " in *" --json "*) printf '{"error":"%s"}\n' "$MSG" ;; *) echo "yard: $MSG" >&2 ;; esac; exit 2; }
leases="$d/leases"
touch "$leases"

as_of() { # the value after --as
  local prev=''
  for a in "$@"; do [ "$prev" = --as ] && { printf '%s' "$a"; return; }; prev=$a; done
}
json_leases() {
  local first=1 id owner state
  printf '['
  while read -r id owner state; do
    [ -n "$id" ] || continue
    [ $first = 1 ] || printf ','
    first=0
    printf '{"id":%s,"owner":"%s","purpose":"","claims":[{"resource":"badge","mode":"exclusive","units":1}],"state":"%s","note":"","ttl_s":60}' "$id" "$owner" "$state"
  done <"$leases"
  printf ']\n'
}
set_state() { # id state
  local tmp="$leases.new" id owner state
  : >"$tmp"
  while read -r id owner state; do
    [ -n "$id" ] || continue
    [ "$id" = "$1" ] && state=$2
    echo "$id $owner $state" >>"$tmp"
  done <"$leases"
  mv "$tmp" "$leases"
}
held_by_other() { # owner: someone else holds the badge
  local id owner state
  while read -r id owner state; do [ "$state" = held ] && [ "$owner" != "$1" ] && return 0; done <"$leases"
  return 1
}

case "${1:-} ${2:-}" in
  "project list")
    [ -e "$d/list_fail" ] && { echo "stub: project list failed" >&2; exit 1; }
    if [ -e "$d/unregistered" ]; then echo '[]'; else printf '[{"name":"lichenos","repo":"%s"}]\n' "${YARD_STUB_REPO:?}"; fi ;;
  "lease acquire")
    me=$(as_of "$@")
    if [ -e "$d/lease_deny" ] || held_by_other "$me"; then MSG="not available: badge is held by someone else" die "$@"; fi
    id=$(( $(wc -l <"$leases") + 41 ))
    echo "$id $me held" >>"$leases"
    [ -e "$d/acquire_garbage" ] && { echo "granted, but not json"; exit 0; }
    printf '{"id":%s,"owner":"%s","state":"held"}\n' "$id" "$me" ;;
  "lease renew")
    [ -e "$d/renew_fail" ] && { echo "stub: renew failed" >&2; exit 2; }
    printf '{"id":%s}\n' "$3" ;;
  "lease release")
    [ -e "$d/release_fail" ] && { echo "stub: release failed" >&2; exit 2; }
    set_state "$3" released
    echo "lease $3 given back" ;;
  "lease list")
    [ -e "$d/list_fail_lease" ] && { echo "stub: lease list failed" >&2; exit 1; }
    json_leases ;;
  "run "*)
    echo "stub: yard $*"
    exit "$(cat "$d/run_rc" 2>/dev/null || echo 0)" ;;
  *) echo "stub: unsupported: $*" >&2; exit 64 ;;
esac
