#!/usr/bin/env bash
# PreToolUse (Bash) guard for Lichen OS work (#183).
# It never prompts (owner 2026-12-20: nothing already decided waits for a confirmation): a command passes or is
# refused with a reason. Refused for main: a restore of an older image, an eFuse key, and changes to what or where the
# badge transmits (they need Lucas's word in the chat). Refused for agents: the badge outside tools/agent-bench.sh, and
# `git checkout -b/-B`, `git switch`, `git reset` in the MAIN checkout (a resumed agent once turned the ff-merge into
# a silent no-op). Fails open.
set -u
input=$(cat 2>/dev/null || true)
cmd=$(printf '%s' "$input" | jq -r '.tool_input.command // empty' 2>/dev/null || true)
cwd=$(printf '%s' "$input" | jq -r '.cwd // empty' 2>/dev/null || true)
finish() {
  exit 0
}
deny() {
  jq -cn --arg r "$1" '{hookSpecificOutput:{hookEventName:"PreToolUse",permissionDecision:"deny",permissionDecisionReason:$r}}'
  exit 0
}
# The on-air allow list (rule 3) is editable from the main session (#487: one dev badge, the bench adds its test
# nodes); only what it lets on air is judged below.
[ -n "$cmd" ] || finish
# 0. Subagents and teammates (the hook input carries an agent_id) reach the badge only through the MAIN checkout's
#    tools/agent-bench.sh (#726: lichen-bench badge verbs, load-ram included, under the agent's own claim on
#    bench.lock, flash and wipe allowed, never eFuse). tools/v3-load-ram.sh is main's (#807): it runs without a claim,
#    and all physical badge access belongs to the current bench owner. Only as one plain invocation: its absolute path,
#    then arguments of [A-Za-z0-9_./+:=@%,-] separated by spaces. No separator, expansion, redirect, newline, wrapper
#    or variable prefix gets through, and a slot's own (editable) copy is refused. The main checkout is the git common
#    dir's parent (of this hook's checkout, not the
#    agent's cwd), never the agent's slot. Everything else naming badge.sh, ssh, scp or esptool in command position
#    (after a separator, a quote or a wrapper word) is refused, so a grep or a commit message naming them passes.
#    Main has no agent_id and is judged by the rules below only.
agent_id=$(printf '%s' "$input" | jq -r '.agent_id // empty' 2>/dev/null || true)
if [ -n "$agent_id" ]; then
  # Trust is anchored on this hook's own checkout (settings run it from $CLAUDE_PROJECT_DIR, the main checkout),
  # never on the cwd in the hook input: an agent that cd's into a repo of its own must not get that repo's copy trusted
  hook_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  common=$(git -C "$hook_dir" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
  # #726: tools/agent-bench.sh is the one trusted wrapper (lock-gated flash, wipe, load-ram and run under the agent's
  # claim; never eFuse). #807: v3-load-ram.sh is no longer trusted for agents, it needs no claim
  trusted2=''
  case $common in /*/.git) trusted2=${common%/.git}/tools/agent-bench.sh ;; esac
  wrapper_re='^(/[A-Za-z0-9_./-]+)( +[A-Za-z0-9_./+:=@%,-]+)* *$'
  # #732: agent-bench.sh alone may carry quoted c6 bench words, each exactly one of the six (the #818 bench words `c6 rom` and `c6 reset` hold the C6 in ROM and reset the P4 of a c6-dev image, never on air; plus `c6 log <1..120>`, #735;
  # `c6link <verb> <numbers>` and `svckill <n>`, #794) and only as the value
  # of --send; each is swapped for a plain placeholder, so the plain-argument check below still judges the rest.
  # Every swap matches the exact literal with a space on both sides (a trailing space is appended once), so the
  # occurrence found is the one replaced and nothing can be glued onto a word (rev-732-guard L1)
  wcmd=$cmd
  if [ -n "$trusted2" ] && [[ $cmd == "$trusted2 "* ]]; then
    wcmd="$cmd "
    for w in 'c6 status' 'c6 info' 'c6 write c6img' 'c6 sdio' 'c6 rom' 'c6 reset'; do
      lit=" --send \"$w\" "
      while [[ $wcmd == *"$lit"* ]]; do wcmd=${wcmd/"$lit"/" --send c6word "}; done
    done
    # #735 (owner 12-08): the read-only `c6 log <n>` with n exactly 1..120 (no sign, no leading zero), swapped the
    # same way: the match is the whole quoted value with a space on both sides, so nothing can be glued on
    logre=' --send "c6 log (120|1[01][0-9]|[1-9][0-9]?)" '
    while [[ $wcmd =~ $logre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #794 (owner 12-09): the c6-link-bench `c6link` verbs with numeric arguments only (they go over SDIO to the C6,
    # never on air), and `svckill <n>` of the dev images (#797); swapped the same way, whole quoted value only
    linkre=' --send "c6link (start|reset|status|burst [0-9]{1,5}|echo( [0-9]{1,5}){1,4}|diag [0-9]{1,3}( [0-9]{1,5}){0,4}|bl get|bl set [0-9]{1,3} [0-9]{1,3})" '
    while [[ $wcmd =~ $linkre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    killre=' --send "svckill [0-9]{1,5}" '
    while [[ $wcmd =~ $killre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #822/#631 (main 12-10): the sys-dev dev words `setting get <key>`, `setting set <key> <value>` (one plain token
    # each, optional caps=<hex>) and `power off|reboot`; never on air, compiled out of prod. Whole quoted value only
    setre=' --send "setting (get [A-Za-z0-9._-]{1,32}|set [A-Za-z0-9._-]{1,32} [A-Za-z0-9._-]{1,64})( caps=0x[0-9a-fA-F]{1,8})?" '
    while [[ $wcmd =~ $setre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    powre=' --send "power (off|reboot)" '
    while [[ $wcmd =~ $powre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #764 (main 12-11): the sys-dev clock words `time get` and `time set <unix> manual|net|netauth` (optional caps=<hex>);
    # 12-20: `time lp` and `time lp arm` read and arm four LP SRAM words and the LP timer (the retention evidence);
    # never on air, compiled out of prod. Whole quoted value only
    timere=' --send "time (get|lp|lp arm|set [0-9]{1,10} (manual|net|netauth))( caps=(0x)?[0-9a-fA-F]{1,8})?" '
    while [[ $wcmd =~ $timere ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #836 (owner 12-11: the bench owner may format the development badge's card and remove files on it, #634): the sys-dev storage words; never on
    # air, compiled out of prod. Whole quoted value only; capture.py and remote.rs own the path rules
    fsre=' --send "fs (check( deep)?|abort|(format|wipe) (blank|foreign|corrupt)|format ok|(sum|upload|rm) (/[a-z0-9._-]+)+)" '
    while [[ $wcmd =~ $fsre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #734 (owner 12-11, P0): the C6 install words of the sys-dev images; they write the C6's inactive slot, never on air.
    # `c6up usb <len>` is the capture helper's own line, never a --send word. Whole quoted value only
    c6upre=' --send "c6up (status|abort|upload|sd (/[a-z0-9._-]+)+)" '
    while [[ $wcmd =~ $c6upre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #861 (#640, #866): the P4 slot update words of the sys-dev-prod image; they write the inactive P4 slot and the C6
    # slot behind a verified signature, never on air. `p4up usb` and `p4up c6 usb` are the capture helper's own lines.
    # Whole quoted value only; capture.py and remote.rs own the grammar
    p4upre=' --send "p4up (put ([0-9a-f]{2}){1,40}|verify|clear|abort|status|upload [1-9][0-9]{0,6}|c6 upload [1-9][0-9]{0,6}|(c6 )?sd (/[a-z0-9._-]+)+)" '
    while [[ $wcmd =~ $p4upre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #640: the app publisher trust words of the sys-dev images (a public key or an id as lowercase hex; never on air)
    pkgre=' --send "pkg (list|clear|add [0-9a-f]{64}|remove [0-9a-f]{16})" '
    while [[ $wcmd =~ $pkgre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #871 (Lucas 12-19): the sys-dev-net Wi-Fi words, argument-free only; `join` uses the image's built-in network, no
    # word takes or prints a secret. `wifi list` names neighbouring networks: its output stays in local logs. Never on air
    wifire=' --send "wifi (scan|list|status|join|leave)" '
    while [[ $wcmd =~ $wifire ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #917 (Lucas 12-20): the PSRAM flip scan of the sys-dev diagnostic image, `psram flips <kib> <fill> <wait ms>` in
    # lowercase hex; it fills, holds and scans a kernel PSRAM block, touches no storage and never goes on air
    psramre=' --send "psram flips [0-9a-f]{1,8} [0-9a-f]{1,8} [0-9a-f]{1,8}" '
    while [[ $wcmd =~ $psramre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
    # #844 (main 12-10): the sys-dev key injection into the input service, `key <key> [down|up|tap]` and `keys <key>...`
    # (up to 8); a key is a name, one [a-z0-9] character or k<1..80>. Whole quoted value only, never on air
    kk='(esc|square|triangle|cross|circle|cloud|diamond|backspace|tab|fn|shift|left|down|right|up|enter|space|[a-z0-9]|k([1-9]|[1-7][0-9]|80))'
    keyre=" --send \"(key $kk( (down|up|tap))?|keys $kk( $kk){0,7})\" "
    while [[ $wcmd =~ $keyre ]]; do wcmd=${wcmd/"${BASH_REMATCH[0]}"/" --send c6word "}; done
  fi
  if [ -n "$trusted2" ] && [[ $wcmd =~ $wrapper_re ]] && [ "${BASH_REMATCH[1]}" = "$trusted2" ]; then
    finish
  fi
  # the bench lock is main's: an agent that removed it could load-ram during main's flash or soak. The whole
  # badge-logs dir is off limits (agents get their output on stdout), so a glob like bench.l* is caught too. A text
  # match is a guard against mistakes, not against a hostile agent writing a script.
  if printf '%s' "$cmd" | grep -qE 'badge-logs|bench\.lock|bench\.l[*?[]'; then
    deny "the bench lock (badge-logs/bench.lock) is main's bench claim; agents never create, remove or touch it (#614)"
  fi
  # the review records the pre-push gate trusts (#690, L3): an implementer agent never writes one, whatever reviewer name it
  # types. Only a reviewer agent type (`*-reviewer`) runs review.py verdict, resolve, extend, normalize or also; main has no
  # agent_id and is not judged here. A text match like the rules around it: a guard against mistakes.
  agent_type=$(printf '%s' "$input" | jq -r '.agent_type // empty' 2>/dev/null || true)
  if printf '%s' "$cmd" | grep -qE '(^|[^[:alnum:]_-])review\.py[[:space:]]+(verdict|resolve|extend|normalize|also)([^[:alnum:]_-]|$)'; then
    case $agent_type in
      *-reviewer) ;;
      *) deny "review records are written by reviewers and main only (review.py verdict, resolve, extend, normalize, also); an implementer reports a finding instead (#690)" ;;
    esac
  fi
  cw="(^|[;&|(\`'\"{]|\\b(then|do|else|exec|command|env|sudo|time|xargs|nohup|bash|sh|source|timeout[[:space:]]+[0-9.]+[smh]?))[[:space:]]*([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*([^[:space:];&|'\"]*/)?"
  # the agents' lichen-bench is main's install (#726): agents never run the installer or write into its bin dir (a
  # grep or a commit message naming them passes)
  if printf '%s\n' "$cmd" | grep -qE "${cw}agent-bench-install\.sh|(^|[^[:alnum:]_-])(cp|mv|install|ln|rsync|tee|dd|truncate|chmod)[[:space:]][^;&|]*lichen-orch/bin|>[[:space:]]*[^[:space:];&|]*lichen-orch/bin"; then
    deny "the agents' lichen-bench binary is installed by main only (tools/agent-bench-install.sh, #726)"
  fi
  # a slot's own lichen-bench build toward the badge (its badge verbs, also through cargo run with or without -- or with a quote after
  # the name) goes through agent-bench.sh instead (#726); its host-only verbs (report, perf, check-image, c6img) pass.
  # A renamed copy is not caught: a guard against mistakes, as above
  bv='write-region|read-region|run|load-ram|deploy|recover|loop|soak|diag|set-trial|scenario|screenshot'
  if printf '%s\n' "$cmd" | grep -qE "${cw}(lichen-bench|agent-bench\.sh)[\"']?[[:space:]]+[\"']?(${bv}|claim|release|status|[0-9]+)([\"'[:space:]]|\$)" ||
    printf '%s\n' "$cmd" | grep -qE "${cw}cargo[[:space:]]+(\+[^[:space:]]+[[:space:]]+)?(run|r)([[:space:]][^;&|]*)?[[:space:]](--[[:space:]]+)?[\"']?(${bv})([\"'[:space:]]|\$)"; then
    deny "agents reach the badge with lichen-bench only through the main checkout's tools/agent-bench.sh, as one plain command (claim <issue>, then <issue> <verb> ...; #726)"
  fi
  if printf '%s\n' "$cmd" | grep -qE "${cw}(badge\.sh|v3-load-ram\.sh|ssh|scp|esptool(\.py)?)([[:space:]]|\$)"; then
    deny "agents reach the badge only through the main checkout's tools/agent-bench.sh under their bench claim (claim <issue>, then <issue> load-ram|<verb> ...; #726, #807), as one plain command (no ; & | \$ \` ( ) { } < > or newline, no wrapper or variable prefix, not a slot copy) toward the badge; every other badge.sh verb, ssh and esptool is main's (#614)"
  fi
fi
# 1. Nothing here asks (owner 2026-12-20: no confirmation prompt for what is already decided). Wiping or replacing the
#    flash drive is approved on the development badge (owner 2026-12-11), so --wipe-storage and --storage-image pass;
#    agents never reach badge.sh (rule 0). Restoring an older image is refused (owner 2026-12-07: no backups, no restore).
# 1b. `badge.sh flash-fw ... --storage-image <bin>` (#300) replaces the whole flash drive with <bin> the same way.
# Quotes and backslashes go first, as the shell drops them: 'restore' or re\store is the same verb
if printf '%s' "$cmd" | tr -d "'\"\\\\" | grep -qE 'badge\.sh[^|;&]*[[:space:]]restore([[:space:]]|$)'; then
  deny "badge.sh restore writes an older image over the badge's flash drive; the owner ruled out restores (2026-12-07). Ask Lucas in the chat if one is really needed."
fi
# 3. On air only #badgetest and the test node (#287), rules in tools/onair_guard.sh (badge.sh applies the same ones
#    to every line it sends). Here only lines that reach the badge (badge.sh fw|console, ssh, a tty, curl .../console)
#    are looked at, so a source grep or a commit message describing such a command passes.
#    ONAIR_ALLOW_FILE is for the host test: the hook's environment is Claude Code's, not the command's.
onair_allow_override=${ONAIR_ALLOW_FILE:-}
# shellcheck source=tools/onair_guard.sh
#    #776: without the rule library the verdicts below would all come back empty and every line would pass, so a
#    missing tools/onair_guard.sh refuses whatever reaches the badge (other commands, such as the git that restores
#    the file, still run).
onair_lib="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/tools/onair_guard.sh"
onair_lib_loaded=
if [ -r "$onair_lib" ]; then
  . "$onair_lib"
  onair_lib_loaded=1
fi
#    #450: also wget, python's urlopen and serial.Serial, the by-id serial names and the logger's console device and socket.
reach='(^|[^[:alnum:]_-])badge\.sh[[:space:]]+(fw|console)[[:space:]]|(^|[^[:alnum:]_-])ssh[[:space:]]|/dev/tty|/dev/serial/|/dev/badge-console|badge-console\.sock|curl[^|;&]*/console|(^|[^[:alnum:]_-])wget[[:space:]]|urlopen|serial\.Serial'
# #450: a body read from a file toward the badge's port never shows its console line to this hook (badge.sh's own
# sends are judged inside badge.sh): refused, whichever side of the URL the file stands on
# Fails closed: any '@', an upload or a config file in a curl toward the port, any file body in a wget toward it
# (curl's "--config -" with the token on stdin stays: badge.sh's own form)
while IFS= read -r seg; do
  case "$seg" in *:8080*) ;; *) continue ;; esac
  if printf '%s' "$seg" | grep -qE -- "^curl.*(@|[[:space:]]-[[:alnum:]]*T|--upload-file|[[:space:]]-[[:alnum:]]*K[[:space:]=]*[^-[:space:]]|--config[[:space:]=]+[^-[:space:]])|^wget.*--(post|body)-file"; then
    deny "a body or config from a file toward the badge's port: the console line in it cannot be judged. Use tools/badge.sh fw (#450)"
  fi
done < <(printf '%s\n' "$cmd" | grep -oE '(curl|wget)[^|;&]*' || true)
# Backslash-newline continuations join first, so a target on the next line is still seen
cmd_joined=$(printf '%s\n' "$cmd" | sed -e ':a' -e '/\\$/N' -e 's/\\\n/ /' -e 'ta')
# Never looser than main, and one console line must never hide the next. grep -o does not rescan text it consumed, so
# a verb's match (up to two words after it) could swallow the next verb whatever stands between them (a newline in
# any escape form: \n, \12, \xa, \u000a, %0a, a here-doc or a second line). So the text is judged twice and any one
# refusal refuses the whole command: (A) whole, as main did, so a target is never cut apart; (B) cut in front of every
# console verb, so no match can consume a later verb. The text is the command as written and with its
# backslash-newlines joined, from every line once any line reaches the badge. Limit: a payload encoded (base64, xxd)
# or built from pieces (echo -n) never shows its verb to a text hook (#440).
onair_alt='mesh[[:space:]]+(send|dm|remote|telemetry|trace|discover|history|advert|scope|radio|name|loc|path|pathhash|autoadd)([[:space:]]+[^[:space:];&|)]+){0,2}|(onair|channel|contacts|factory-reset|nvs-down|nvs-enc|c6)([[:space:]]+[^[:space:];&|)]+){0,2}'
onair_chat='mesh[[:space:]]+chat([[:space:]]+[^[:space:];&|)]+){0,2}' # #438: its own pass
onair_grep_both() {
  local line
  line=$(cat)
  printf '%s\n' "$line" | grep -oE "$onair_alt" || true
  printf '%s\n' "$line" | grep -oE "$onair_chat" || true
}
onair_hits() {
  local text=$1 piece
  printf '%s\n' "$text" | onair_grep_both
  while IFS= read -r piece; do
    printf '%s\n' "$piece" | onair_grep_both
  done < <(printf '%s\n' "$text" | sed -E 's/(mesh|onair|channel|contacts|factory-reset|nvs-down|nvs-enc|c6)[[:space:]]/\n&/g')
}
if printf '%s\n%s' "$cmd_joined" "$cmd" | grep -qE "$reach"; then
  [ -n "$onair_lib_loaded" ] || deny "tools/onair_guard.sh is missing, so the on-air rules cannot be applied; refusing every command that reaches the badge (#776). Restore the file."
  while IFS= read -r hit; do
    [ -n "$hit" ] || continue
    verdict=$(onair_verdict "$hit")
    case "$verdict" in
      deny\ *) deny "${verdict#deny }" ;;
      # erasing the badge's own settings, booting without them and reflashing the C6 are approved on the development
      # badge (owner 2026-12-07, 2026-12-11); an eFuse key and every change to what or where the badge transmits need
      # Lucas's word for that change, asked in the chat, never a prompt (owner 2026-12-20)
      ask\ \'factory-reset*|ask\ \'nvs-down\'*|ask\ \'c6\ reflash\'*) ;;
      ask\ *) deny "${verdict#ask }: needs Lucas's word for this change (#450); ask him in the chat, he runs it with !" ;;
    esac
  done < <(onair_hits "$cmd_joined"; onair_hits "$cmd")
fi
main_dir=$(git -C "${cwd:-.}" rev-parse --show-toplevel 2>/dev/null || true)
main_checkout=${CLAUDE_PROJECT_DIR:-/home/lucas/coding/why2025-badge}
if [ "$main_dir" = "$main_checkout" ] && printf '%s' "$cmd" | grep -qE '(^|[;&|]\s*)git\s+(-C\s+\S+\s+)?(checkout\s+-[bB]\b|switch\b|reset\b)'; then
  case "$cmd" in *"/.claude/worktrees/"*) finish ;; esac
  # main's own branch moves need no prompt (owner 2026-12-20); an agent's are refused, it works in its slot
  [ -z "$agent_id" ] || deny "git checkout -b/-B, switch or reset in the MAIN checkout: agents work in .claude/worktrees/*; main only merges ff-only."
fi
finish
