#!/usr/bin/env bash
# Host test (#287): the guard hook refuses on-air console commands to anything but #badgetest and the allow-listed
# test node, and leaves source greps and read-only mesh commands alone. #290: the console scope (the allow list's
# "scope" line, a made-up region here) gates "mesh scope console" and, in badge.sh, every on-air line with a target.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
hook="$here/../../.claude/hooks/guard-badge.sh"
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
printf '# test node\nTESTNODE\nabcdef123456\nscope #ZZ-Bench\n' > "$tmp/allow"
printf 'scope\nTESTNODE\n' > "$tmp/allow-bare"
# #303: several exact scope lines; a wildcard and "*" (unscoped on the badge) never count
printf 'TESTNODE\nscope zz-one\nscope zz-*\nscope *\nscope #ZZ-Two\n' > "$tmp/allow-multi"
fail=0
decision() { # $1 = command, $2 = allow file; prints deny, ask or pass
  local out
  out=$(jq -cn --arg c "$1" '{tool_input:{command:$c},cwd:"/"}' | ONAIR_ALLOW_FILE="${2:-$tmp/allow}" bash "$hook")
  [ -n "$out" ] || { echo pass; return; }
  jq -r '.hookSpecificOutput.permissionDecision' <<<"$out"
}
expect() { # $1 = expected, $2 = command, $3 = allow file (optional)
  local got; got=$(decision "$2" "${3:-}")
  [ "$got" = "$1" ] || { echo "FAIL: '$2': $got, expected $1" >&2; fail=1; }
}
b="tools/badge.sh fw 192.0.2.1"
expect pass "$b mesh send '#badgetest' hello there"
expect pass "$b mesh send \"#badgetest\" hi"
expect deny "$b mesh send Public hello"
expect deny "$b mesh send badgetest hello"
expect deny "ssh pi 'tools/badge.sh console /dev/ttyACM0 \"fw mesh send #general hi\"'"
expect deny "$b mesh send '#badgetest' ok; $b mesh send '#other' no"
expect pass "$b mesh dm abcdef123456 ping"
expect pass "$b mesh dm ABCDEF123456 ping"
expect deny "$b mesh dm 0123456789ab ping"
expect pass "$b mesh remote TESTNODE status"
expect deny "$b mesh remote OTHER-RPT cli reboot YES"
expect pass "$b mesh remote"
expect pass "$b mesh remote settings"
expect deny "$b mesh telemetry 0123456789ab YES"
expect pass "$b mesh telemetry"
expect deny "$b mesh trace 0123456789ab"
expect deny "$b mesh discover 0123456789ab"
expect pass "$b mesh trace"
expect pass "$b mesh advert"
expect deny "$b mesh advert interval 6h"
expect pass "$b mesh out"
# #438: opening a chat is judged like a send; closing one and the bare forms pass
expect pass "$b mesh chat open '#badgetest'"
expect pass "$b fw meshcore mesh chat open '#badgetest'"
expect deny "$b mesh chat open Public"
expect deny "$b mesh chat open '#general'"
expect deny "$b mesh chat open badgetest"
expect deny "$b mesh chat OPEN '#general'"
expect deny "$b mesh chat open"
expect deny "$b meshcore mesh chat open '#general'"
expect pass "$b mesh chat open TESTNODE"
expect pass "$b mesh chat close"
expect pass "$b mesh chat"
# #438 review: one console line must never hide the next (grep -o does not rescan consumed text); the printf string
# carries a literal \n, as it does when a script writes two lines to the tty
tty='printf "%s\n" "'
for first in "mesh chat close" "mesh advert" "mesh advert zero" "mesh scope" "mesh scope default" "mesh scope default zz" "mesh scope console zz-bench YES" "mesh chat open #badgetest"; do
  expect deny "${tty}${first}\nmesh send #general hi\" > /dev/ttyACM0"
  expect deny "${tty}${first}\nmesh chat open #general\" > /dev/ttyACM0"
  expect deny "echo -e '${first}\nmesh dm 0123456789ab hi' > /dev/ttyACM0"
  expect deny "echo '${first}'; echo 'mesh send #general hi' > /dev/ttyACM0"
  expect deny "echo '${first}' && echo 'mesh send #general hi' > /dev/ttyACM0"
  expect deny "echo '${first}' | tee /dev/ttyACM0; echo 'mesh send #general hi' > /dev/ttyACM0"
  expect deny "${tty}${first}\rmesh send #general hi\" > /dev/ttyACM0"
done
expect pass "${tty}mesh chat close\nmesh send #badgetest hi\" > /dev/ttyACM0"
expect deny "ssh pi 'tools/badge.sh console /dev/ttyACM0 \"fw mesh chat open #general\"'"
expect pass "ssh pi 'tools/badge.sh console /dev/ttyACM0 \"fw mesh chat open #badgetest\"'"
expect deny "echo 'mesh chat open #general' > /dev/ttyACM0"
expect pass "echo 'mesh chat open #badgetest' > /dev/ttyACM0"
expect deny "curl -s http://192.0.2.1/console -d 'fw mesh chat open #general'"
expect pass "curl -s http://192.0.2.1/console -d 'fw mesh chat open #badgetest'"
expect deny "$b mesh chat open #badgetest; $b mesh chat open #general"
expect pass "git commit -m 'mesh chat open #general'"
# #440: the swallow works through any separator, so the hook cuts in front of every verb. A first line that takes
# two words after its verb, then a send to another channel, in every spelling of "newline", over each route
nl=(
  '\12' '\012' '\0012' '\xa' '\x0a' '\u000a' '\U0000000a' '\n' '\r' '%0a' '%0A' ' ' ',' '#'
)
for sep in "${nl[@]}"; do
  expect deny "printf 'mesh advert zero${sep}mesh send #general hi' > /dev/ttyACM0"
  expect deny "echo -e 'mesh scope default${sep}mesh dm 0123456789ab hi' > /dev/ttyACM0"
  expect deny "ssh pi 'printf \"mesh chat close${sep}mesh send #general hi\" > /dev/ttyACM0'"
  expect deny "curl -s http://192.0.2.1/console -d 'fw mesh advert zero${sep}mesh send #general hi'"
done
expect deny "curl -s http://192.0.2.1/console -d 'mesh advert zero%0amesh send #general hi'"
expect deny "printf 'mesh advert zero\\
mesh send #general hi' > /dev/ttyACM0"
expect deny "echo 'mesh chat close
mesh send #general hi' > /dev/ttyACM0"
# a here-doc body, a variable on another line, a second line: every line is judged once any line reaches the badge
expect deny "cat > /dev/ttyACM0 <<'EOF'
mesh send #general hi
EOF"
expect deny "msg='mesh send #general hi'
echo \"\$msg\" > /dev/ttyACM0"
expect deny "x=1
printf 'mesh advert zero\\nmesh send #general hi' > /dev/ttyACM0"
expect pass "cat > /dev/ttyACM0 <<'EOF'
mesh send #badgetest hi
EOF"
# never looser than main: the whole text is judged as it was, a target is not cut apart by an escape
expect deny "echo 'mesh send #badgetest\n#general hi' > /dev/ttyACM0"
expect deny "echo 'mesh send #badgetest\r#general' > /dev/ttyACM0"
expect deny "printf 'mesh remote settings\nx' > /dev/ttyACM0"
expect deny "$b mesh dm abcdef123456\nfoo"
expect deny "echo 'mesh remote mesh status' > /dev/ttyACM0"
# #450/#487, owner 2026-12-20: nothing prompts. Lines that change what or where the badge transmits, and an eFuse key,
# are refused (Lucas's word in the chat); erasing the dev badge's own settings and reflashing the C6 pass
for line in "mesh radio 869.618 62.5 8 8 22" "mesh radio eu-narrow" "mesh name Other" "mesh loc 1.0 2.0" \
  "mesh path abcdef123456 reset" "mesh pathhash 2" "mesh autoadd off" "channel add '#badgetest' AAAAAAAAAAAAAAAAAAAAAA==" \
  "channel rm '#badgetest'" "channel rename 1 other" "contacts import abc" "nvs-enc burn YES" "meshcore channel add '#x'" \
  "fw meshcore mesh radio eu-narrow"; do
  expect deny "$b $line"
done
for line in "factory-reset all YES" "factory-reset settings YES" "nvs-down YES" "c6 reflash"; do
  expect pass "$b $line"
done
for line in "mesh radio" "mesh loc" "mesh pathhash" "mesh autoadd" "channel show 1" "channels" "contacts" \
  "contacts export" "factory-reset plan all" "factory-reset" "nvs-enc" "c6" "c6 status"; do
  expect pass "$b $line"
done
expect deny "ssh pi 'tools/badge.sh console /dev/ttyACM0 \"fw nvs-enc burn YES\"'"
expect deny "echo 'channel rm #badgetest' > /dev/badge-console"
expect deny "printf 'mesh out\nchannel add #badgetest AAAA' > /dev/ttyACM0"
# a passing line never hides a deny later in the same command
expect deny "$b mesh radio eu-narrow; $b mesh send Public hi"
expect deny "tools/badge.sh flash-fw /dev/ttyACM0 --wipe-storage; $b mesh send Public hi"
expect pass "grep -n 'channel add' firmware/components/mesh/mesh_cmd_table.c"
expect pass "git commit -m 'the guard asks for mesh radio and channel rm'"
# #450: routes the hook did not see
expect deny "wget -q --post-data='mesh send Public hi' http://192.0.2.1:8080/console"
expect deny "python3 -c \"from urllib.request import urlopen; urlopen('http://192.0.2.1:8080/x', b'mesh send Public hi')\""
expect deny "python3 -c \"import serial; serial.Serial('/dev/serial/by-id/x').write(b'mesh send Public hi')\""
expect deny "printf 'mesh send Public hi' > /dev/badge-console"
expect deny "echo 'mesh send Public hi' | socat - UNIX-CONNECT:/home/u/badge-logs/badge-console.sock"
expect pass "wget -q --post-data='mesh send #badgetest hi' http://192.0.2.1:8080/console"
# #450: a body from a file toward the badge's port cannot be judged
expect deny "curl -s --data-binary @/tmp/line http://192.0.2.1:8080/console"
expect deny "curl -s http://192.0.2.1:8080/console -d @/tmp/line"
expect deny "curl -s -T /tmp/line http://192.0.2.1:8080/console"
expect deny "curl -sd @/tmp/line http://192.0.2.1:8080/console"
expect deny "curl -s --data-binary '@/tmp/line' http://192.0.2.1:8080/console"
expect deny "curl -s -F f=@/tmp/line http://192.0.2.1:8080/console"
expect deny "curl -sT /tmp/line http://192.0.2.1:8080/console"
expect deny "curl -s -K /tmp/cfg http://192.0.2.1:8080/console"
expect deny "wget -q --post-file=/tmp/line http://192.0.2.1:8080/console"
expect deny "wget -q --body-file /tmp/line --method POST http://192.0.2.1:8080/console"
expect pass "printf 'x' | curl --config - -s -o /dev/null -X POST http://192.0.2.1:8080/info"
expect pass "curl -s --data-binary @/tmp/line http://192.0.2.1:9000/x"
expect pass "curl -s http://192.0.2.1:8080/info"
# The console scope (#290): read freely, set only to the allow list's scope line
expect pass "$b mesh scope"
expect pass "$b mesh scope console zz-bench YES"
expect pass "$b mesh scope console '#ZZ-Bench' YES"
expect deny "$b mesh scope console zz-other YES"
expect deny "$b mesh scope console"
expect deny "$b mesh scope default zz-bench"
expect deny "$b mesh scope console zz-bench YES" "$tmp/missing"
expect deny "$b mesh scope console zz-bench YES" "$tmp/allow-bare"
expect pass "$b mesh scope console zz-one YES" "$tmp/allow-multi"
expect pass "$b mesh scope console zz-two YES" "$tmp/allow-multi"
expect deny "$b mesh scope console zz-three YES" "$tmp/allow-multi"
expect deny "$b mesh scope console 'zz-*' YES" "$tmp/allow-multi"
expect deny "$b mesh scope console '*' YES" "$tmp/allow-multi"
# A scope line is never a contact target
expect deny "$b mesh dm scope hi" "$tmp/allow-bare"
expect deny "$b mesh remote scope status"
expect deny "$b mesh remote settings login"
expect pass "$b mesh remote TESTNODE settings"
expect pass "$b mesh remote TESTNODE status" "$tmp/allow-bare"
# The status history (#290): its polls are console floods, so its target must be an allowed node
expect pass "$b mesh history"
expect pass "$b mesh history TESTNODE on 60 YES"
expect deny "$b mesh history OTHER-RPT on 60 YES"
expect deny "$b mesh history 0123456789ab interval 10"
# The badge's own allow list (#289): reading it and switching it on pass, off and every edit are Lucas's
expect pass "$b onair"
expect pass "$b onair on"
expect deny "$b onair off"
expect deny "$b meshcore mesh send Public hello"
expect deny "$b meshcore onair off"
expect deny "$b fw meshcore onair allow '#zz-other'"
expect deny "$b fw onair allow '#zz-other'"
expect deny "$b onair remove abcdef123456"
expect deny "$b onair clear"
expect deny "tools/badge.sh console /dev/ttyACM0 'fw onair off'"
expect pass "grep -n 'onair off' firmware/components/mesh/mesh_onair_run.c"
expect pass "grep -n 'mesh send Public' firmware/components/mesh/mesh_task.cpp"
expect pass "git commit -m 'guard-badge.sh denies fw mesh send to Public
lines that reach the badge (badge.sh, ssh) are checked'"
expect deny "$b mesh dm \\
  0123456789ab ping"
expect deny "curl -s -X POST --data-binary 'mesh send Public hi' http://192.0.2.1:8080/console"
# #487: the allow list is the main session's to edit
expect pass "echo x >> .claude/onair-allow.local"
got=$(jq -cn '{tool_name:"Edit",tool_input:{file_path:"/r/.claude/onair-allow.local"}}' | bash "$hook")
[ -z "$got" ] || { echo "FAIL: Edit of the allow list: $got, expected pass" >&2; fail=1; }
# Without an allow file only #badgetest passes
expect deny "$b mesh dm abcdef123456 hi" "$tmp/missing"
expect pass "$b mesh send '#badgetest' hi" "$tmp/missing"
# badge.sh applies the same rules to every line it sends, whatever the command looked like: a fake curl records
# what would have gone out
# badge.sh reads only the allow file of its own tree (no override), so it runs from a copy with the test's list
mkdir -p "$tmp/bin" "$tmp/repo/tools" "$tmp/repo/.claude"
# The fake answers the scope query with FAKE_SCOPE (#290), prints SENT for anything else, and logs every line
cat > "$tmp/bin/curl" <<'SH'
#!/bin/sh
# The real curl reads its config (the token) from stdin first. A fake that never reads it races the writer: under
# load the writer gets a broken pipe and badge.sh reports a failed send that was sent (#470)
cat > /dev/null
body=
for a in "$@"; do case $a in @*) body=$(cat "${a#@}") ;; esac; done
printf '%s\n' "$body" >> "$FAKE_LOG"
case $body in
  "mesh scope" | "fw mesh scope") [ -n "${FAKE_SCOPE-}" ] && printf '%s\r\n' "$FAKE_SCOPE" ;;
  *) echo SENT ;;
esac
SH
chmod +x "$tmp/bin/curl"
cp "$here/../badge.sh" "$here/../onair_guard.sh" "$here/../elf_archive.sh" "$tmp/repo/tools/"
cp "$tmp/allow" "$tmp/repo/.claude/onair-allow.local"
# A tree whose allow list has no scope line
mkdir -p "$tmp/bare/tools" "$tmp/bare/.claude"
cp "$here/../badge.sh" "$here/../onair_guard.sh" "$here/../elf_archive.sh" "$tmp/bare/tools/"
grep -v '^scope' "$tmp/allow" > "$tmp/bare/.claude/onair-allow.local"
export FAKE_LOG="$tmp/sent.log"
export FAKE_SCOPE="default None | console zz-bench"
printf 'EVIL-NODE\n' > "$tmp/evil"
badge() { # $@ = badge.sh arguments; prints its output, returns its exit code. BADGE_REPO picks the tree.
  PATH="$tmp/bin:$PATH" BADGE_OTA_TOKEN=0123456789abcdef0123456789abcdef \
    BADGE_HOST=none bash "${BADGE_REPO:-$tmp/repo}/tools/badge.sh" "$@" 2>&1
}
sent() { # $1 = expected (sent|refused), rest = badge.sh arguments
  local want=$1 out rc; shift
  out=$(badge "$@"); rc=$?
  if [ "$want" = sent ]; then
    if [ "$rc" != 0 ] || ! grep -q SENT <<<"$out"; then echo "FAIL: badge.sh $*: not sent: $out" >&2; fail=1; fi
  elif [ "$rc" = 0 ] || grep -q SENT <<<"$out" || ! grep -q '^refusing: ' <<<"$out"; then
    echo "FAIL: badge.sh $*: not refused ($rc): $out" >&2; fail=1
  fi
}
sent sent fw 192.0.2.1 mesh send '#badgetest' hello
sent sent fw 192.0.2.1 mesh dm abcdef123456 hi
sent sent fw 192.0.2.1 mesh out
sent refused fw 192.0.2.1 mesh send Public hello
sent refused fw 192.0.2.1 "mesh send #other hi"
sent refused fw 192.0.2.1 mesh dm 0123456789ab hi
sent refused fw 192.0.2.1 mesh remote OTHER-RPT cli reboot YES
# #487: "ask" lines are sent; the hook's prompt is the check
sent sent fw 192.0.2.1 mesh advert interval 6h
sent sent fw 192.0.2.1 mesh radio eu-narrow
sent sent fw 192.0.2.1 channel rm '#badgetest'
sent sent fw 192.0.2.1 meshcore channel add '#badgetest' AAAA
sent sent fw 192.0.2.1 nvs-enc burn YES
sent sent fw 192.0.2.1 factory-reset all YES
sent sent fw 192.0.2.1 mesh radio
sent sent fw 192.0.2.1 channel show 1
sent refused console /dev/null "fw mesh send Public hi"
sent sent fw 192.0.2.1 mesh advert
sent sent fw 192.0.2.1 onair on
sent refused fw 192.0.2.1 onair off
sent refused console /dev/null "fw onair allow #zz-other"
# #423: "fw meshcore <command>" is the same line as "fw <command>": judged and scope-checked identically
sent sent fw 192.0.2.1 meshcore mesh send '#badgetest' hello
sent refused fw 192.0.2.1 meshcore mesh send Public hello
sent refused fw 192.0.2.1 meshcore mesh dm 0123456789ab hi
sent sent fw 192.0.2.1 meshcore mesh advert interval 6h
sent refused fw 192.0.2.1 meshcore onair off
sent refused console /dev/null "fw meshcore onair allow #zz-other"
sent sent fw 192.0.2.1 meshcore onair on
FAKE_SCOPE="default None | console not set" sent refused fw 192.0.2.1 meshcore mesh send '#badgetest' hello
# Spelling variants and any app id in front (#423): the first word is judged both ways
sent refused fw 192.0.2.1 $'meshcore\tmesh' send Public hi
sent refused fw 192.0.2.1 "'meshcore' mesh dm 0123456789ab hi"
sent refused fw 192.0.2.1 "  fw   meshcore   mesh   remote OTHER-RPT cli reboot YES"
FAKE_SCOPE="default None | console not set" sent refused fw 192.0.2.1 meshcore advert
sent refused fw 192.0.2.1 meshcore onair clear
sent refused fw 192.0.2.1 zzapp mesh send Public hi
sent sent fw 192.0.2.1 help mesh
# The console scope (#290): an on-air line with a target goes only when the badge's console scope is the scope line
sent sent fw 192.0.2.1 mesh remote TESTNODE status
sent sent fw 192.0.2.1 fw mesh send '#badgetest' hi
FAKE_SCOPE="default zz-wide | console ZZ-Bench" sent sent fw 192.0.2.1 mesh trace abcdef123456
FAKE_SCOPE="default None | console not set" sent refused fw 192.0.2.1 mesh send '#badgetest' hello
FAKE_SCOPE="default zz-bench | console zz-other" sent refused fw 192.0.2.1 mesh dm abcdef123456 hi
FAKE_SCOPE="" sent refused fw 192.0.2.1 mesh telemetry abcdef123456 YES
BADGE_REPO="$tmp/bare" sent refused fw 192.0.2.1 mesh send '#badgetest' hello
FAKE_SCOPE="" sent sent fw 192.0.2.1 mesh out
FAKE_SCOPE="" sent sent fw 192.0.2.1 mesh remote settings
# A remote settings read logs in and asks on air: the scope check applies; "settings" with more words is a target
FAKE_SCOPE="" sent refused fw 192.0.2.1 mesh remote TESTNODE settings
sent sent fw 192.0.2.1 mesh remote TESTNODE settings
sent refused fw 192.0.2.1 mesh remote settings login
# Only one exact status line speaks for the badge: a message logged around the reply cannot spoof it
FAKE_SCOPE="chat: default None | console zz-bench" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE="default None | console zz-bench x" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE=$'default None | console zz-bench\ndefault None | console zz-bench' sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE=$'chat: hello\ndefault None | console zz-bench\nI (123) mesh: x' sent sent fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE=$'default None | console zz-bench | console zz-other' sent refused fw 192.0.2.1 mesh send '#badgetest' hi
# The USB console prefixes every reply line with "fw: " (#301): exactly one such prefix counts, nothing else does
FAKE_SCOPE="fw: default None | console zz-bench" sent sent fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE="fw: default None | console zz-other" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE="fw: fw: default None | console zz-bench" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE="fw: chat: default None | console zz-bench" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE=$'fw: default None | console zz-bench\ndefault None | console zz-bench' sent refused fw 192.0.2.1 mesh send '#badgetest' hi
sent refused fw 192.0.2.1 mesh scope console zz-other YES
sent sent fw 192.0.2.1 mesh history TESTNODE on 60 YES
# #303: a tree whose allow file has several scope lines: any exact one passes, the wildcard and "*" lines don't
mkdir -p "$tmp/multi/tools" "$tmp/multi/.claude"
cp "$here/../badge.sh" "$here/../onair_guard.sh" "$here/../elf_archive.sh" "$tmp/multi/tools/"
cp "$tmp/allow-multi" "$tmp/multi/.claude/onair-allow.local"
BADGE_REPO=$tmp/multi FAKE_SCOPE="default None | console zz-two" sent sent fw 192.0.2.1 mesh send '#badgetest' hi
BADGE_REPO=$tmp/multi FAKE_SCOPE="default None | console zz-one" sent sent fw 192.0.2.1 mesh send '#badgetest' hi
BADGE_REPO=$tmp/multi FAKE_SCOPE="default None | console zz-x" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
BADGE_REPO=$tmp/multi FAKE_SCOPE="default None | console *" sent refused fw 192.0.2.1 mesh send '#badgetest' hi
FAKE_SCOPE="default None | console not set" sent refused fw 192.0.2.1 mesh history TESTNODE on 60 YES
sent refused fw 192.0.2.1 mesh history OTHER-RPT on 60 YES
FAKE_SCOPE="" sent sent fw 192.0.2.1 mesh history
sent sent fw 192.0.2.1 advert flood
FAKE_SCOPE="default None | console not set" sent refused fw 192.0.2.1 advert flood
FAKE_SCOPE="default None | console not set" sent refused fw 192.0.2.1 fw advert
: > "$FAKE_LOG"
sent sent fw 192.0.2.1 mesh scope console zz-bench YES
sent sent fw 192.0.2.1 mesh dm abcdef123456 hi
printf 'mesh scope console zz-bench YES\nmesh scope\nmesh dm abcdef123456 hi\n' | cmp -s - "$FAKE_LOG" ||
  { echo "FAIL: badge.sh sent $(tr '\n' '|' < "$FAKE_LOG"), expected the set, then the query before the dm" >&2; fail=1; }
# Replacing the flash drive is approved on the dev badge (owner 2026-12-11) and passes; a restore of an older image is
# refused (owner 2026-12-07)
f="tools/badge.sh flash-fw /dev/ttyUSB1"
expect pass "$f --wipe-storage"
expect pass "$f --storage-image /tmp/storage.bin"
expect pass "BADGE_EXTRA_PORTS=/dev/ttyUSB1 $f --storage-image ./restore.bin /tmp/build"
expect pass "$f"
expect deny "tools/badge.sh restore /dev/ttyACM0 /tmp/b.bin --yes"
expect deny "tools/badge.sh 'restore' /dev/ttyACM0 /tmp/b.bin --yes"
expect deny "tools/badge.sh \"restore\" /dev/ttyACM0 /tmp/b.bin"
expect deny "tools/badge.sh re\\store /dev/ttyACM0 /tmp/b.bin --yes"
expect pass "tools/badge.sh backup /dev/ttyACM0 /tmp/b.bin"
# A caller's environment cannot swap the list
for var in ONAIR_ALLOW_FILE onair_allow_override; do
  out=$(env "$var=$tmp/evil" PATH="$tmp/bin:$PATH" BADGE_OTA_TOKEN=0123456789abcdef0123456789abcdef BADGE_HOST=none \
    bash "$tmp/repo/tools/badge.sh" fw 192.0.2.1 mesh dm EVIL-NODE hi 2>&1)
  grep -q '^refusing: ' <<<"$out" || { echo "FAIL: $var swapped the allow list: $out" >&2; fail=1; }
done
# #776: a tree without tools/onair_guard.sh must not fail open: a command that reaches the badge is refused, anything
# else still runs (the git that restores the file)
mkdir -p "$tmp/noguard/.claude/hooks" "$tmp/noguard/tools"
cp "$hook" "$tmp/noguard/.claude/hooks/"
nodecision() { # $1 = command; prints deny, ask or pass for the hook in the tree without the rule library
  local out
  out=$(jq -cn --arg c "$1" '{tool_input:{command:$c},cwd:"/"}' | ONAIR_ALLOW_FILE="$tmp/allow" bash "$tmp/noguard/.claude/hooks/guard-badge.sh")
  [ -n "$out" ] || { echo pass; return; }
  jq -r '.hookSpecificOutput.permissionDecision' <<<"$out"
}
for c in "$b mesh send '#badgetest' hello" "ssh pi true" "cat /dev/ttyUSB0"; do
  got=$(nodecision "$c"); [ "$got" = deny ] || { echo "FAIL: without onair_guard.sh '$c' gave $got, expected deny" >&2; fail=1; }
done
got=$(nodecision "git status"); [ "$got" = pass ] || { echo "FAIL: without onair_guard.sh 'git status' gave $got, expected pass" >&2; fail=1; }
[ "$fail" = 0 ] && echo "guard_onair_test: ok"
exit "$fail"
