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
# Verbs: write-region read-region run load-ram deploy recover loop diag set-trial scenario (`recover --image` only). The literal argument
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
# file; one with several links (a hard link into a slot could reach the binary or a hook; cargo links its release
# outputs) reaches the binary as a private copy in the run dir. The binary must match
# the sha256 its installer recorded (it is installed 0555). Exit: lichen-bench's own codes; 2 usage, 3 refused.
set -euo pipefail
PATH=/usr/local/bin:/usr/bin:/bin
export PATH
logs=$HOME/badge-logs
lock=$logs/bench.lock
bin=$HOME/.local/state/lichen-orch/bin/lichen-bench
orch=$HOME/.local/state/lichen-orch/bin/lichen-orch
port_file=${XDG_CONFIG_HOME:-$HOME/.config}/why2025-badge/port
here=$(cd "$(dirname "$0")" && pwd)
common=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
case $common in /*/.git) main_root=${common%/.git} ;; *) main_root=$(cd "$here/.." && pwd) ;; esac
verbs=' write-region read-region run load-ram deploy recover loop diag set-trial scenario '
# flags whose value is a CHECK row id (lichen-bench cli.rs: only --require), not a path (#747)
rowflags=' --require '
rowid_re='^[a-z0-9_]+(\.[a-z0-9_-]+)+$'
# the --send words that hold a dot or a slash (#850): a console line, never a file. Only these exact shapes; any other
# value after --send keeps the path rule
send_re='^(setting (get [A-Za-z0-9._-]{1,32}|set [A-Za-z0-9._-]{1,32} [A-Za-z0-9._-]{1,64})( caps=0x[0-9a-fA-F]{1,8})?|(fs (sum|upload|rm)|c6up sd|p4up sd|p4up c6 sd) /[a-z0-9._/-]{1,79})$'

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

# #900: with lichen-orch installed the lease words go through it (the coordinator records the badge's state, and never
# grants a lapsed lease of another owner because time passed: only a takeover with a check frees it). The verb checks
# above and below stay this script's. Its own sha256 must match the one its installer recorded, as lichen-bench's does.
orch_installed() { [ -x "$orch" ]; }
via_orch() { # lichen-orch bench words...: its answer, or a refusal with its reason
    local want out
    want=$(cut -d' ' -f1 "$orch.source" 2>/dev/null || true)
    [ -n "$want" ] && [ "$(sha256sum <"$orch" | cut -d' ' -f1)" = "$want" ] ||
        refuse "the installed lichen-orch does not match its .source sha256: main reinstalls it (tools/orch-install.sh)"
    if out=$("$orch" bench "$@" 2>&1); then
        echo "agent-bench: $out"
    else
        refuse "${out#lichen-orch: }"
    fi
}

write_claim() { printf 'agent %s %s\n' "$1" "$(( $(now) + $2 * 60 ))" >&"${3:-8}"; }

claim() {
    local issue=$1 mins=${2:-30}
    issue_ok "$issue"
    [[ $mins =~ ^[0-9]{1,3}$ ]] && [ "$mins" -ge 1 ] && [ "$mins" -le 120 ] || refuse "minutes must be 1..120"
    if orch_installed; then via_orch claim "$issue" "$mins"; return; fi
    mkdir -p "$logs"
    # a new claim: O_EXCL through noclobber, so two agents never both create it
    if (set -C; exec 8>"$lock") 2>/dev/null; then
        exec 8>"$lock"
        write_claim "$issue" "$mins"
        echo "agent-bench: #$issue holds the badge for $mins min"
        return
    fi
    # an existing file: decide under its flock, so a running lichen-bench or a second claimer is never raced
    # read-only: an open that could create would leave an empty file (main's form) after a concurrent release
    exec 8<"$lock" || refuse "the bench lock changed while claiming: try again"
    flock -n 8 || refuse "a bench run holds the badge right now ($(holder))"
    # a release may have unlinked the file between the open and the flock: then fd 8 is an orphan, try again
    [ /proc/self/fd/8 -ef "$lock" ] || refuse "the bench lock changed while claiming: try again"
    local who exp
    read -r who exp <<<"$(holder)"
    if [ -z "${who:-}" ]; then
        refuse "the bench lock changed while claiming: try again"
    elif [ "$who" = main ]; then
        refuse "main holds the bench; wait for it"
    elif [ "$who" = run ]; then
        # its flock is ours, so the lichen-bench run that wrote it died without cleaning up (as lock.rs does)
        echo "agent-bench: taking over a stale lichen-bench lock" >&2
    elif [ "$who" != "$issue" ] && [ "$exp" -gt "$(now)" ]; then
        refuse "#$who holds the badge for $(( (exp - $(now) + 59) / 60 )) more min"
    fi
    [ "$who" = "$issue" ] || [ "$who" = run ] || echo "agent-bench: taking over the expired claim of #$who" >&2
    # write through the locked inode itself (/proc/self/fd/8 reaches it even if unlinked meanwhile), never by path
    exec 9>/proc/self/fd/8
    write_claim "$issue" "$mins" 9
    echo "agent-bench: #$issue holds the badge for $mins min"
}

release() {
    local issue=$1
    issue_ok "$issue"
    if orch_installed; then via_orch release "$issue" --state unknown --note "released through agent-bench.sh"; return; fi
    [ -e "$lock" ] || { echo "agent-bench: no claim to release"; return; }
    exec 8<"$lock" || { echo "agent-bench: no claim to release"; return; }
    flock -n 8 || refuse "a bench run still holds the badge"
    [ /proc/self/fd/8 -ef "$lock" ] || refuse "the bench lock changed while releasing: try again"
    local who exp
    read -r who exp <<<"$(holder)"
    [ "$who" = "$issue" ] || refuse "the claim is not #$issue's ($who)"
    rm -f -- "$lock"
    echo "agent-bench: #$issue released the badge"
}

status() {
    if orch_installed; then via_orch show; return; fi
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
    local a args=() port='' val real ok root want run rc prev='' rowid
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
        prev=$a
        if [ -z "$rowid" ] && [ "$a" != "$port" ] && [[ $val == */* || ( $val == *.* && $val != *=* ) ]]; then
            real=$(realpath -m -- "$val") ok=''
            for root in "${roots[@]}"; do [[ $real/ == "$root"* ]] && ok=1; done
            for root in "${banned[@]}"; do [[ $real/ == "$root"* ]] && ok=''; done
            # hooks and settings of any checkout (a slot's own copy too), wherever it lives
            [[ $real/ == */.claude/hooks/* || $real == */.claude/settings* ]] && ok=''
            [ -n "$ok" ] || refuse "path '$val' is outside your slot and the temp dirs (outputs never go over bench, hook or config files)"
            # M3/M4: realpath leaves a hard link alone, so the binary never opens a multi-link file itself: it gets
            # a private copy (cargo hard-links release outputs, so inputs are often linked; a write to the copy
            # reaches nothing). Anything existing but not a regular file is refused.
            if [ -e "$real" ] || [ -L "$real" ]; then
                [ -f "$real" ] || refuse "path '$val' is not a regular file"
                if [ "$(stat -c %h -- "$real")" != 1 ]; then
                    mkdir -p "$run/linked.${#args[@]}"
                    cp -- "$real" "$run/linked.${#args[@]}/" || refuse "cannot copy '$val'"
                    real=$run/linked.${#args[@]}/${real##*/}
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
