#!/usr/bin/env bash
# Lock-gated badge access for agents (#726): the second badge-facing command a subagent or teammate may run, next to
# tools/v3-load-ram.sh (#614). Owner decision 2026-12-07: agents may flash, wipe and reset the dev badge, one agent
# at a time; eFuses never.
#
#   agent-bench.sh claim <issue> [minutes]     take the badge for a session (default 30, max 120); again to extend
#   agent-bench.sh status                      who holds the badge
#   agent-bench.sh release <issue>             give it back
#   agent-bench.sh <issue> <verb> [args...]    run one lichen-bench badge verb under your claim
#
# Verbs: write-region read-region run load-ram deploy recover loop soak diag set-trial scenario screenshot (`recover --image` only). The literal argument
# PORT stands for the badge's port (first line of ~/.config/why2025-badge/port). Host-only lichen-bench verbs
# (report, perf, check-image, c6img) need no badge: run them from your own build.
#
# The claim IS ~/badge-logs/bench.lock, holding "agent <issue> <expiry-epoch>". lichen-bench and v3-load-ram.sh
# refuse while that file exists, so main's own bench runs honour an agent's claim and two agents never overlap. Each
# verb runs lichen-bench with --i-hold-bench, which flocks the file for the run. An expired claim is taken over only
# while no run holds that flock; main's own bench.lock (any other content) is never taken over or removed.
#
# Trust: the guard hook (.claude/hooks/guard-badge.sh) lets an agent run only the copy of this script in the MAIN
# checkout, with plain arguments. The binary is main's: $HOME/.local/state/lichen-orch/bin/lichen-bench, installed
# from a reviewed origin/v3 build by tools/agent-bench-install.sh (main only), never an agent's slot build: the lock
# and the region checks live in that binary. No esptool, ssh or badge.sh passthrough; any argument naming efuse is
# refused. Every path argument (one holding / or .) must resolve, symlinks followed, inside a slot
# (<main>/.claude/worktrees/) or /tmp: images come from there and outputs (read-region's file, --log, --json,
# --md) go there, never over the bench lock, the installed binary, a hook or config. An existing path must be a regular
# file (`soak --out` is a directory: a stopped run goes on in it, #663); one with several links (a hard link into a slot could
# reach the binary or a hook; cargo links its release
# outputs) reaches the binary as a private copy in the run dir. A copy that the run wrote to replaces the name the caller
# gave, and the file's other names keep what they had (#728). The binary must match
# the sha256 its installer recorded (it is installed 0555). Exit: lichen-bench's own codes; 2 usage, 3 refused.
set -euo pipefail
# yard is found on the caller's PATH, once, before PATH is pinned (it lives outside the pinned dirs); never taken from the environment
YARD_BIN=$(command -v yard 2>/dev/null || true)
PATH=/usr/local/bin:/usr/bin:/bin
export PATH
logs=$HOME/badge-logs
lock=$logs/bench.lock
bin=$HOME/.local/state/lichen-orch/bin/lichen-bench
port_file=${XDG_CONFIG_HOME:-$HOME/.config}/why2025-badge/port
here=$(cd "$(dirname "$0")" && pwd)
common=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
case $common in /*/.git) main_root=${common%/.git} ;; *) main_root=$(cd "$here/.." && pwd) ;; esac
# shellcheck source=tools/yard-lib.sh
. "$here/yard-lib.sh"
verbs=' write-region read-region run load-ram deploy recover loop soak diag set-trial scenario screenshot '
# flags whose value is a CHECK row id (lichen-bench cli.rs: only --require), not a path (#747)
rowflags=' --require '
rowid_re='^[a-z0-9_]+(\.[a-z0-9_-]+)+$'
# the --send words that hold a dot or a slash (#850): a console line, never a file. Only these exact shapes; any other
# value after --send keeps the path rule
send_re='^(setting (get [A-Za-z0-9._-]{1,32}|set [A-Za-z0-9._-]{1,32} [A-Za-z0-9._-]{1,64})( caps=0x[0-9a-fA-F]{1,8})?|(fs (sum|upload|rm)|c6up sd|p4up sd|p4up c6 sd) /[a-z0-9._/-]{1,79})$'
hours_re='^[0-9]{1,3}\.[0-9]{1,3}$'

usage() { sed -n '6,11p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
refuse() { echo "agent-bench: refused: $*" >&2; exit 3; }
issue_ok() { [[ $1 =~ ^[0-9]{1,6}$ ]] || refuse "issue must be a number, got '$1'"; }
now() { date +%s; }

# Prints "who expiry" of the current claim file, or nothing when there is none. A lichen-bench run's own lock
# (MARKER "lichen-bench <pid>") prints "run 0", main's file (anything else) "main 0".
holder() {
    [ -e "$lock" ] || return 0
    local text
    text=$(head -c 200 "$lock" 2>/dev/null || true)
    if [[ $text =~ ^agent\ ([0-9]{1,6})\ ([0-9]{1,12})$'\n'?$ ]]; then
        echo "${BASH_REMATCH[1]} ${BASH_REMATCH[2]}"
    elif [[ $text == "lichen-bench "* ]]; then
        echo "run 0"
    else
        echo "main 0"
    fi
}

# The yard side of a claim (#901): when yard is present and registers this repository, a claim also holds the yard
# lease on `badge` (owner bench-<issue>, the claim's duration) and a release gives it back; the file stays the truth for
# lichen-bench. A lease somebody else holds refuses the claim, a yard that cannot answer refuses it too, and neither
# side is left half done. Without yard (or unregistered) nothing here runs.
yard_on() {
    local rc=0
    yard_managed "$main_root" || rc=$?
    case $rc in 0) return 0 ;; 1) return 1 ;; *) refuse "yard is installed but gave no answer; the badge lease cannot be decided" ;; esac
}
# yard_call <args>: runs yard; stdout in YOUT, stderr in YERR (kept apart so a warning never breaks a JSON answer)
yard_call() {
    local errf rc=0
    errf=$(mktemp) || { YOUT=''; YERR='no temp file'; return 1; }
    YOUT=$("$YARD_BIN" "$@" 2>"$errf") || rc=$?
    YERR=$(head -c 400 "$errf")
    rm -f -- "$errf"
    if [ "$rc" != 0 ]; then
        # with --json yard reports a failure as {"error": ...} on stdout and leaves stderr empty
        local je
        je=$(printf '%s' "$YOUT" | python3 -I -c 'import json, sys; print(str(json.load(sys.stdin)["error"])[:400])' 2>/dev/null) || je=''
        [ -z "$je" ] || YERR=$je
    fi
    return "$rc"
}
# LEASE_ID = the id of the badge lease bench-<issue> holds, empty when it holds none; 1 when yard fails
LEASE_ID=''
LEASE_NEW=''
LEASE_ERR=''
lease_find() { # issue
    LEASE_ID=''
    yard_call lease list --json --as "bench-$1" || { LEASE_ERR="yard lease list: $YERR"; return 1; }
    LEASE_ID=$(printf '%s' "$YOUT" | python3 -I -c '
import json, sys
owner = sys.argv[1]
try:
    for l in json.load(sys.stdin):
        if l.get("owner") == owner and l.get("state") == "held" and any(c.get("resource") == "badge" for c in l.get("claims", [])):
            print(l["id"])
            break
except Exception:
    sys.exit(2)
' "bench-$1") || { LEASE_ERR="yard lease list: unreadable answer"; return 1; }
}
# renew the lease of this issue, or acquire it; LEASE_NEW is the id this call acquired (undone by lease_undo)
lease_take() { # issue minutes
    LEASE_NEW=''
    lease_find "$1" || return 1
    if [ -n "$LEASE_ID" ]; then
        yard_call lease renew "$LEASE_ID" --for "${2}m" --as "bench-$1" || { LEASE_ERR="yard lease renew: $YERR"; return 1; }
        return 0
    fi
    yard_call lease acquire badge --as "bench-$1" --for "${2}m" --purpose "bench claim #$1" --json ||
        { LEASE_ERR="the yard lease on the badge is not available: $YERR"; return 1; }
    LEASE_NEW=$(printf '%s' "$YOUT" | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["id"])') || {
        # granted but unreadable: find it by owner and give it back, and say so if that fails too
        LEASE_NEW=''
        if lease_find "$1" && [ -n "$LEASE_ID" ] && yard_call lease release "$LEASE_ID" --as "bench-$1"; then
            LEASE_ERR="yard lease acquire: unreadable answer (the lease it granted was given back)"
        else
            LEASE_ERR="yard lease acquire: unreadable answer; a lease of bench-$1 on the badge may be leaked: check 'yard lease list'"
        fi
        return 1
    }
}
# a refusal during a claim: a lease this call acquired goes back first (CLAIM_ISSUE)
refuse_undo() { lease_undo "$CLAIM_ISSUE"; refuse "$@"; }
lease_undo() { # issue
    [ -z "$LEASE_NEW" ] || yard_call lease release "$LEASE_NEW" --as "bench-$1" || true
    LEASE_NEW=''
}
lease_give() { # issue: gives the lease back, nothing to do when there is none
    lease_find "$1" || return 1
    [ -z "$LEASE_ID" ] && return 0
    yard_call lease release "$LEASE_ID" --as "bench-$1" || { LEASE_ERR="yard lease release: $YERR"; return 1; }
}

write_claim() { printf 'agent %s %s\n' "$1" "$(( $(now) + $2 * 60 ))" >&"${3:-8}"; }

claim() {
    local issue=$1 mins=${2:-30}
    issue_ok "$issue"
    [[ $mins =~ ^[0-9]{1,3}$ ]] && [ "$mins" -ge 1 ] && [ "$mins" -le 120 ] || refuse "minutes must be 1..120"
    mkdir -p "$logs"
    local yard=''
    yard_on && yard=1
    # the lease first, before anything is created: a hung or killed yard call then never leaves an empty bench.lock (it reads as
    # main's). Every refusal below gives back a lease this call acquired.
    if [ -n "$yard" ] && ! lease_take "$issue" "$mins"; then refuse "$LEASE_ERR"; fi
    CLAIM_ISSUE=$issue
    # a new claim: O_EXCL through noclobber, so two agents never both create it
    if (set -C; exec 8>"$lock") 2>/dev/null; then
        exec 8>"$lock"
        write_claim "$issue" "$mins" || { rm -f -- "$lock"; refuse_undo "cannot write the claim"; }
        echo "agent-bench: #$issue holds the badge for $mins min"
        return
    fi
    # an existing file: decide under its flock, so a running lichen-bench or a second claimer is never raced
    # read-only: an open that could create would leave an empty file (main's form) after a concurrent release
    exec 8<"$lock" || refuse_undo "the bench lock changed while claiming: try again"
    flock -n 8 || refuse_undo "a bench run holds the badge right now ($(holder))"
    # a release may have unlinked the file between the open and the flock: then fd 8 is an orphan, try again
    [ /proc/self/fd/8 -ef "$lock" ] || refuse_undo "the bench lock changed while claiming: try again"
    local who exp
    read -r who exp <<<"$(holder)"
    if [ -z "${who:-}" ]; then
        refuse_undo "the bench lock changed while claiming: try again"
    elif [ "$who" = main ]; then
        refuse_undo "main holds the bench; wait for it"
    elif [ "$who" = run ]; then
        # its flock is ours, so the lichen-bench run that wrote it died without cleaning up (as lock.rs does)
        echo "agent-bench: taking over a stale lichen-bench lock" >&2
    elif [ "$who" != "$issue" ] && [ "$exp" -gt "$(now)" ]; then
        refuse_undo "#$who holds the badge for $(( (exp - $(now) + 59) / 60 )) more min"
    fi
    [ "$who" = "$issue" ] || [ "$who" = run ] || echo "agent-bench: taking over the expired claim of #$who" >&2
    # write through the locked inode itself (/proc/self/fd/8 reaches it even if unlinked meanwhile), never by path
    exec 9>/proc/self/fd/8
    write_claim "$issue" "$mins" 9 || refuse_undo "cannot write the claim"
    echo "agent-bench: #$issue holds the badge for $mins min"
}

release() {
    local issue=$1
    issue_ok "$issue"
    local yard=''
    yard_on && yard=1
    # no file, but a lease of this issue (an expired or half-released claim): the lease goes back too
    if [ ! -e "$lock" ]; then
        if [ -n "$yard" ]; then lease_give "$issue" || refuse "$LEASE_ERR"; fi
        echo "agent-bench: no claim to release"
        return
    fi
    exec 8<"$lock" || { echo "agent-bench: no claim to release"; return; }
    flock -n 8 || refuse "a bench run still holds the badge"
    [ /proc/self/fd/8 -ef "$lock" ] || refuse "the bench lock changed while releasing: try again"
    local who exp
    read -r who exp <<<"$(holder)"
    [ "$who" = "$issue" ] || refuse "the claim is not #$issue's ($who)"
    # the lease first: when yard refuses the claim stays whole and the release can be tried again
    if [ -n "$yard" ]; then lease_give "$issue" || refuse "$LEASE_ERR"; fi
    rm -f -- "$lock"
    echo "agent-bench: #$issue released the badge"
}

status() {
    local who exp
    read -r who exp <<<"$(holder)"
    if [ -z "${who:-}" ]; then echo "free"
    elif [ "$who" = main ]; then echo "main holds the bench"
    elif [ "$who" = run ]; then echo "a lichen-bench run holds it (or left a stale lock: claim takes that over)"
    elif [ "$exp" -le "$(now)" ]; then echo "#$who (expired, can be taken over)"
    else echo "#$who for $(( (exp - $(now) + 59) / 60 )) more min"
    fi
}

run_verb() {
    local issue=$1 verb=$2
    shift 2
    issue_ok "$issue"
    [[ $verbs == *" $verb "* ]] || refuse "verb '$verb' is not one of:$verbs"
    local who exp
    read -r who exp <<<"$(holder)"
    [ -n "${who:-}" ] || refuse "no claim: run 'agent-bench.sh claim $issue' first"
    [ "$who" = "$issue" ] || refuse "the badge is held by $who (not #$issue)"
    [ "$exp" -gt "$(now)" ] || refuse "your claim expired: claim again"
    [ -x "$bin" ] || refuse "main has not installed the agents' lichen-bench (tools/agent-bench-install.sh)"
    local a args=() port='' val real ok root want run rc prev='' rowid outdir f i new
    local -A linked=() sums=()
    # the run dir: bare names land here, never next to the caller's files; hard-linked inputs are copied here
    run=$(mktemp -d /tmp/agent-bench.XXXXXX) && [ -n "$run" ] || refuse "no temp dir"
    # a refusal below exits without reaching the cleanup at the end (#819); a dir the binary left files in is still kept
    local qrun
    qrun=$(printf %q "$run")
    trap "st=\$?; cd / && rm -rf -- $qrun/linked.* $qrun/check.out || :; rmdir -- $qrun 2>/dev/null || :; exit \$st" EXIT
    # a slot whose target is linked into RAM (tools/ram-target.sh, #853) resolves to the second root; fixed, no env override
    local roots=("$main_root/.claude/worktrees/" "/dev/shm/lichen-build-$UID/wt-" /tmp/)
    # never, even inside an allowed root: the lock dir, the installed binary, hooks and config
    local banned=("$logs/" "$HOME/.local/state/lichen-orch/" "$HOME/.claude/" "$HOME/.config/" "$HOME/.ssh/"
        "$main_root/.claude/hooks/" "$main_root/tools/")
    for a in "$@"; do
        shopt -s nocasematch
        [[ $a == *efuse* ]] && refuse "eFuses are never touched (owner rule)"
        shopt -u nocasematch
        case $a in
            --backup|--backup=*) refuse "no whole-flash backup or restore (owner rule: no backups)" ;;
            --i-hold-bench) continue ;;
            PORT)
                port=$(head -n1 "$port_file" 2>/dev/null || true)
                [[ $port =~ ^/dev/(serial/by-id/[A-Za-z0-9_.:-]+|tty(ACM|USB)[0-9]+)$ ]] ||
                    refuse "no valid port in ~/.config/why2025-badge/port"
                a=$port ;;
        esac
        # a path (also as --opt=path) must stay in a slot or a temp dir. A value with / is always a path; one with
        # only a dot is a path unless it holds = (a key=value such as --config build=fw.x passes untouched: with no
        # slash it can only name a file in the fresh run dir below)
        val=${a#--*=}
        # a row id (dotted, no slash, no leading dot) after a row-id flag, split or --flag=id, is no path; any other
        # value, however it looks, keeps the path rule below
        rowid=''
        if [[ $prev == --* && $rowflags == *" $prev "* && $a != -* ]]; then
            [[ $a =~ $rowid_re && $a != .* ]] && rowid=1
        elif [[ $a == --*=* && $rowflags == *" ${a%%=*} "* ]]; then
            [[ $val =~ $rowid_re && $val != .* ]] && rowid=1
        fi
        [[ $prev == --send && $a =~ $send_re ]] && rowid=1
        # a part of an hour (`soak --hours 0.17`) is a number, not a file
        if [ "$verb" = soak ] && [[ $prev == --hours || $a == --hours=* ]] && [[ $val =~ $hours_re ]]; then rowid=1; fi
        outdir=''
        [ "$verb" = soak ] && [[ $prev == --out || $a == --out=* ]] && outdir=1
        prev=$a
        # a bare name for soak's directory too: the run dir is a new one every time, and a stopped run would never go on
        if [ -z "$rowid" ] && [ "$a" != "$port" ] && [[ -n $outdir || $val == */* || ( $val == *.* && $val != *=* ) ]]; then
            real=$(realpath -m -- "$val") ok=''
            for root in "${roots[@]}"; do [[ $real/ == "$root"* ]] && ok=1; done
            for root in "${banned[@]}"; do [[ $real/ == "$root"* ]] && ok=''; done
            # hooks and settings of any checkout (a slot's own copy too), wherever it lives
            [[ $real/ == */.claude/hooks/* || $real == */.claude/settings* ]] && ok=''
            [ -n "$ok" ] || refuse "path '$val' is outside your slot and the temp dirs (outputs never go over bench, hook or config files)"
            # M3/M4: realpath leaves a hard link alone, so the binary never opens a multi-link file itself: it gets
            # a private copy (cargo hard-links release outputs, so inputs are often linked; a write to the copy
            # reaches nothing). Anything existing but not a regular file is refused.
            if [ -n "$outdir" ] && [ -d "$real" ]; then
                # soak writes one file in there: like any other path it must not be a second name of something else
                f=$real/samples.jsonl
                if [ -L "$f" ] || { [ -e "$f" ] && { [ ! -f "$f" ] || [ "$(stat -c %h -- "$f")" != 1 ]; }; }; then
                    refuse "'$f' is not a file of its own"
                fi
            elif [ -e "$real" ] || [ -L "$real" ]; then
                [ -f "$real" ] || refuse "path '$val' is not a regular file"
                if [ "$(stat -c %h -- "$real")" != 1 ]; then
                    mkdir -p "$run/linked.${#args[@]}"
                    cp -- "$real" "$run/linked.${#args[@]}/" || refuse "cannot copy '$val'"
                    linked[${#args[@]}]=$real
                    real=$run/linked.${#args[@]}/${real##*/}
                    sums[${#args[@]}]=$(sha256sum <"$real") || refuse "cannot read the copy of '$val'"
                fi
            fi
            # the checked canonical path is what the binary gets
            if [ "$val" = "$a" ]; then a=$real; else a=${a%%=*}=$real; fi
        fi
        args+=("$a")
    done
    want=$(cut -d' ' -f1 "$bin.source" 2>/dev/null || true)
    [ -n "$want" ] && [ "$(sha256sum <"$bin" | cut -d' ' -f1)" = "$want" ] ||
        refuse "the installed lichen-bench does not match its .source sha256: main reinstalls it (tools/agent-bench-install.sh)"
    # #800: the installed binary's own load-ram window can lag the linker script, so the image goes through the same
    # front door as the other load-ram entry first. Fails closed: a checker that is missing or errors refuses the run.
    if [ "$verb" = load-ram ]; then
        # every existing file after PORT is checked (the image is load-ram's only file-valued argument, so option order
        # and option values cannot hide it); none at all is a refusal, never a skip
        local seen_port='' nimg=0 why
        [ -f "$here/v3_load_ram_check.py" ] || refuse "load-ram: tools/v3_load_ram_check.py is missing"
        for a in "${args[@]}"; do
            if [ -z "$seen_port" ]; then [ "$a" = "$port" ] && seen_port=1; continue; fi
            [ -f "$a" ] || continue
            nimg=$((nimg + 1))
            python3 -I "$here/v3_load_ram_check.py" "$a" >"$run/check.out" 2>&1 ||
                { why=$(head -c 400 "$run/check.out"); rm -rf -- "$run"; refuse "load-ram: $why"; }
        done
        [ "$nimg" -ge 1 ] || { rm -rf -- "$run"; refuse "load-ram: no image file among the arguments"; }
    fi
    # #809: a scenario's load-ram steps take their RAM image as --ram-image: the same #800 check, on that file only
    # (its --image is a slot image, which load-ram's window check does not fit)
    if [ "$verb" = scenario ]; then
        local pa='' f n=${#args[@]} i=0 want_val=''
        for a in "${args[@]}"; do
            i=$((i + 1)) f='' want_val=''
            if [ "$pa" = --ram-image ]; then f=$a want_val=1
            elif [[ $a == --ram-image=* ]]; then f=${a#--ram-image=} want_val=1
            elif [ "$a" = --ram-image ] && [ "$i" -eq "$n" ]; then refuse "scenario: --ram-image needs a file"
            fi
            pa=$a
            [ -n "$want_val" ] || continue
            # fail closed: a value that is empty, no regular file or unchecked never reaches the binary
            [ -f "$here/v3_load_ram_check.py" ] || refuse "scenario: tools/v3_load_ram_check.py is missing"
            # the binary runs in $run: only the absolute path the loop above resolved is the same file for both (a bare
            # name without a dot or slash was left as given: refused)
            [[ $f == /* ]] && [ -f "$f" ] ||
                { rm -rf -- "$run"; refuse "scenario: --ram-image needs an existing image file (a resolved absolute path)"; }
            python3 -I "$here/v3_load_ram_check.py" "$f" >"$run/check.out" 2>&1 ||
                { why=$(head -c 400 "$run/check.out"); rm -rf -- "$run"; refuse "scenario: $why"; }
        done
    fi
    cd "$run" || refuse "no temp dir"
    rc=0
    "$bin" "$verb" --i-hold-bench "${args[@]}" || rc=$?
    # #728: what the run wrote takes the caller's name, so no other name of that file is written. A copy that the run only read
    # stays here: the caller's file may be a newer one by now, or gone. Written beside it first, then one rename: never half a file.
    for i in "${!linked[@]}"; do
        real=${linked[$i]} a=$run/linked.$i/${linked[$i]##*/}
        if [ ! -f "$a" ] || [ "$(sha256sum <"$a")" = "${sums[$i]}" ]; then continue; fi
        new=$(mktemp -- "$real.XXXXXX") && cp --preserve=mode -- "$a" "$new" && mv -fT -- "$new" "$real" && continue
        [ -z "$new" ] || rm -f -- "$new"
        mv -T -- "$run/linked.$i" "$run/unsaved.$i"
        echo "agent-bench: '$real' could not be written; what the run wrote is in $run/unsaved.$i" >&2
        [ "$rc" != 0 ] || rc=1
    done
    cd / && rm -rf -- "$run/linked."* "$run/check.out" && rmdir -- "$run" 2>/dev/null || true # kept when the binary left files there
    return "$rc"
}

[ $# -ge 1 ] || usage
case $1 in
    claim) [ $# -ge 2 ] && [ $# -le 3 ] || usage; claim "$2" "${3:-30}" ;;
    release) [ $# -eq 2 ] || usage; release "$2" ;;
    status) [ $# -eq 1 ] || usage; status ;;
    -h|--help|help) usage ;;
    *) [ $# -ge 2 ] || usage; run_verb "$@" ;;
esac
