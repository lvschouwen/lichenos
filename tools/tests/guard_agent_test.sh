#!/usr/bin/env bash
# Host test (#614, #726, #807): the guard hook lets a subagent or teammate (hook input with an agent_id) run ONLY the
# main checkout's tools/agent-bench.sh toward the badge (under its bench claim), as one plain command. Every other badge.sh verb, ssh, scp, esptool,
# a slot's own copy of the wrapper and any injection around the wrapper are denied. The main session (no agent_id) is
# judged exactly as before: badge.sh verbs pass there.
set -uo pipefail
# shellcheck disable=SC2046
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT $(compgen -e | grep -E '^GIT_CONFIG_(KEY|VALUE)_[0-9]+$') # a hook exports these; -C does not override them (#671)
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d) && trap 'rm -rf "$tmp"' EXIT
printf '# test node\nTESTNODE\nscope #ZZ-Bench\n' > "$tmp/allow"
# A main checkout and a slot (a git worktree of it), as the agents see them
main=$tmp/main slot=$tmp/main/.claude/worktrees/wt-1
git init -q "$main" && git -C "$main" -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m init
git -C "$main" worktree add -q "$slot" -b slotbranch
# the hook anchors trust on its own checkout, so it runs from a copy inside the fake main checkout
mkdir -p "$main/.claude/hooks" "$main/tools"
cp "$here/../../.claude/hooks/guard-badge.sh" "$main/.claude/hooks/"
cp "$here/../onair_guard.sh" "$main/tools/"
hook=$main/.claude/hooks/guard-badge.sh
# an agent's own repo with its own wrapper copy
evil=$tmp/evil
git init -q "$evil" && mkdir -p "$evil/tools"
W=$main/tools/v3-load-ram.sh
B=$main/tools/agent-bench.sh
fail=0
decision() { # $1 = command, $2 = agent id (empty for main), $3 = cwd, $AT = the agent type (optional); prints deny, ask or pass
  local out
  out=$(jq -cn --arg c "$1" --arg a "$2" --arg d "$3" --arg t "${AT:-}" \
    '{tool_input:{command:$c},cwd:$d} + (if $a == "" then {} else {agent_id:$a} end) + (if $t == "" then {} else {agent_type:$t} end)' |
    ONAIR_ALLOW_FILE="$tmp/allow" bash "$hook")
  [ -n "$out" ] || { echo pass; return; }
  jq -r '.hookSpecificOutput.permissionDecision' <<<"$out"
}
expect() { # $1 = expected, $2 = command, $3 = agent id (default: an agent), $4 = cwd (default: the slot)
  local got
  got=$(decision "$2" "${3-agent-1}" "${4-$slot}")
  [ "$got" = "$1" ] || { echo "FAIL: '$2' (agent '${3-agent-1}'): $got, expected $1" >&2; fail=1; }
}
# #690 L3: review records are not an implementer's to write
R=$main/orchestration/tools/review.py
for v in verdict resolve extend normalize also; do
  expect deny "python3 $R $v 690 ok"
  expect deny "cd x && python3 $R $v 690"
  AT=lichen-implementer expect deny "python3 $R $v 690"
  AT=code-reviewer expect pass "python3 $R $v 690 ok"
  expect pass "python3 $R $v 690 ok" ""
done
expect pass "python3 $R show 690"
expect pass "python3 $R coverage 690"
expect pass "grep -n verdict orchestration/tools/review.py"
# Agents (#807): v3-load-ram.sh is main's; an agent's RAM load goes through agent-bench.sh <issue> load-ram under its
# claim, so every physical badge access holds the bench ownership
expect deny "$W $slot/kernel.elf"
expect deny "$W $slot/kernel.elf --timeout 30 --follow"
expect deny "$W kernel.bin"
expect deny "$W $slot/a-b_c.d/k.bin   --timeout   5 "
expect deny "$W kernel.bin" agent-1 "$main"
# Agents: a slot's own copy, a relative path or any wrapping of the wrapper is denied
expect deny "$slot/tools/v3-load-ram.sh k.bin"
expect deny "tools/v3-load-ram.sh k.bin"
expect deny "./tools/v3-load-ram.sh k.bin"
expect deny "bash tools/v3-load-ram.sh k.bin"
expect deny "bash $W k.bin"
expect deny "env $W k.bin"
expect deny "timeout 20 $W k.bin"
expect deny "xargs $W k.bin"
expect deny "BADGE_PORT=/dev/ttyACM0 $W k.bin"
expect deny "cd /x && $W k.bin"
expect deny "bash -c '$W k.bin'"
expect deny "$W k.bin" agent-1 "$tmp"
expect deny "$evil/tools/v3-load-ram.sh k.bin" agent-1 "$evil"   # a repo the agent cd'd into is not trusted
expect deny "rm -f ~/badge-logs/bench.lock"
expect deny "touch /home/x/badge-logs/bench.lock"
expect deny "rm -f ~/badge-logs/bench.l*"
expect deny "cd ~/badge-logs && rm -f bench.l?ck"
expect deny "rm -f ~/badge-logs/*"
expect pass "rm -f ~/badge-logs/bench.lock" ""   # main owns it
# Agents: injections after or around the wrapper are denied
expect deny "$B 726 load-ram PORT k.bin; ls"
expect deny "$B 726 load-ram PORT k.bin && ls"
expect deny "$B 726 load-ram PORT k.bin | tail -n 5"
expect deny "$B 726 load-ram PORT k.bin 2>&1"
expect deny "$B 726 load-ram PORT k.bin > /tmp/x"
expect deny "$B 726 load-ram PORT k.bin < /dev/null"
expect deny "$B 726 load-ram PORT \$(id)"
expect deny "$B 726 load-ram PORT \`id\`"
expect deny "$B 726 load-ram PORT 'k.bin'"
expect deny "$B 726 load-ram PORT (k.bin)"
expect deny "$B 726 load-ram PORT {a,b}"
expect deny "$B 726 load-ram PORT k.bin &"
expect deny "$B 726 load-ram PORT k.bin"$'\n'"ls"
expect deny "$B 726 load-ram PORT k.bin"$'\n'"$B 726 load-ram PORT k.bin"
expect deny "$B 726 load-ram PORT k.bin"$'\t'"--follow"
expect deny "ls"$'\n'"$B 726 load-ram PORT k.bin"
# Agents: everything else toward the badge is denied
for verb in "load-ram /dev/ttyACM0 k.bin" "flash-fw /dev/ttyACM0" "ota-firmware 192.0.2.1" "console /dev/ttyACM0 x" \
  "restore /dev/ttyACM0 f.bin --yes" "backup /dev/ttyACM0" "ports" "monitor /dev/ttyACM0" "crash /dev/ttyACM0" \
  "fw 192.0.2.1 meshcore mesh out" "logger install"; do
  expect deny "tools/badge.sh $verb"
  expect deny "bash tools/badge.sh $verb"
  expect deny "cd /x; ./tools/badge.sh $verb"
  expect deny "$main/tools/badge.sh $verb"
done
expect deny "tools/badge.sh"
expect deny "FOO=1 /abs/badge.sh ports"
expect deny "$B 726 load-ram PORT k.bin; tools/badge.sh flash-fw /dev/ttyACM0"
expect deny "$B 726 load-ram PORT k.bin && ssh host ls"
expect deny "ssh host 'ls'"
expect deny "scp k.bin host:/tmp"
expect deny "esptool --port /dev/ttyACM0 chip-id"
expect deny "esptool.py write-flash 0 x.bin"
expect deny "echo hi | env ssh host"
# Agents: text that only names these stays fine (grep, git, reading)
expect pass "grep -n load-ram tools/badge.sh"
expect pass "cat tools/badge.sh"
expect pass "cat tools/v3-load-ram.sh"
expect pass "git commit -m 'feat(tools): badge.sh load-ram takes --baud (#614)'"
expect pass "ls tools"
# Agents (#726): the main checkout's agent-bench.sh, plain arguments only; slot builds of lichen-bench and the
# installer are main's
expect pass "$B claim 726"
expect pass "$B claim 726 60"
expect pass "$B 726 deploy PORT layout.txt"
expect pass "$B 726 set-trial PORT --slot kernel_b --sha 0123abcd --image k.bin"
expect pass "$B 726 load-ram PORT $slot/k.elf --timeout 30"
expect pass "$B status"
expect pass "$B release 726"
expect deny "$slot/tools/agent-bench.sh 726 deploy PORT l.txt"
expect deny "tools/agent-bench.sh claim 726"
expect deny "bash $B claim 726"
expect deny "$B claim 726; tools/badge.sh flash-fw /dev/ttyACM0"
expect deny "$B 726 run PORT \$(cat x)"
expect deny "$evil/tools/agent-bench.sh claim 726" agent-1 "$evil"
expect deny "$slot/bench/target/release/lichen-bench deploy /dev/ttyACM0 l.txt"
expect deny "./target/release/lichen-bench write-region /dev/ttyACM0 0x10000 a.bin"
expect deny "cd bench && cargo run --release -q -- x; lichen-bench diag /dev/ttyACM0 mem"
expect deny "$main/tools/agent-bench-install.sh target/release/lichen-bench"
expect deny "cp target/release/lichen-bench ~/.local/state/lichen-orch/bin/lichen-bench"
expect deny "cd bench && cargo run --release -- deploy /dev/ttyACM0 l.txt"
expect deny "cargo r -q -- write-region /dev/ttyACM0 0x10000 a.bin"
expect deny "cargo +nightly run -- diag /dev/ttyACM0 mem"
expect deny "cd bench && cargo run --release deploy /dev/ttyACM0 l.txt"
expect deny "cargo r -q write-region /dev/ttyACM0 0x10000 a.bin"
expect deny "\"./target/release/lichen-bench\" deploy /dev/ttyACM0 l.txt"
expect deny "./target/release/lichen-bench 'run' /dev/ttyACM0 k.bin"
expect deny "ln -sf x ~/.local/state/lichen-orch/bin/lichen-bench"
expect deny "echo x > ~/.local/state/lichen-orch/bin/lichen-bench"
# #900: the coordinator's host-wide decisions and its installer are main's; its other words, and text that only names
# them, pass
expect deny "$main/tools/orch-install.sh"
expect deny "cd $main && tools/orch-install.sh"
expect deny "cp orch/target/release/lichen-orch ~/.local/state/lichen-orch/bin/lichen-orch"
expect deny "lichen-orch integrate land 900"
expect deny "lichen-orch --json integrate land 900"
expect deny "~/.local/state/lichen-orch/bin/lichen-orch integrate land"
expect deny "cd x; lichen-orch bench takeover --checked 'looked at it'"
expect deny "lichen-orch bench takeover --checked ok"
expect deny "lichen-orch lanes retire 900"
expect deny "lichen-orch retire 900"
expect deny "lichen-orch quit"
expect deny "lichen-orch --json quit"
expect deny "echo go && lichen-orch quit"
expect deny "env LICHEN_ORCH_DIR=/x lichen-orch quit"
expect pass "lichen-orch status"
expect pass "lichen-orch bench claim 900 30"
expect pass "lichen-orch bench request 900 --title 'quit the daemon after retire'"
expect pass "lichen-orch integrate queue 900"
expect pass "lichen-orch integrate"
expect pass "lichen-orch run check -- --affected"
expect pass "lichen-orch lanes"
expect pass "grep -rn 'integrate land' docs"
expect pass "git commit -m 'feat: lichen-orch quit stops the daemon, bench takeover is main only (#900)'"
expect pass "grep -rn orch-install tools"
expect pass "$main/tools/orch-install.sh" "" /
expect pass "lichen-orch integrate land 900" "" /
expect pass "cargo run --release -- report run.log"
expect pass "cargo run -p lichen-bench -- c6img pack build -o b.bin"
expect pass "grep -rn agent-bench-install tools"
expect pass "cat ~/.local/state/lichen-orch/bin/lichen-bench.source"
expect pass "git commit -m 'docs: main installs via tools/agent-bench-install.sh (#726)'"
expect pass "./target/release/lichen-bench report run.log"
expect pass "./target/release/lichen-bench check-image k.elf k.bin"
expect pass "cargo test -p lichen-bench"
expect pass "grep -n claim tools/agent-bench.sh"
# Agents (#732): agent-bench.sh may carry the four quoted c6 bench words, each only as the value of --send
expect pass "$B 720 load-ram PORT $slot/k.bin --timeout 120 --send \"c6 status\" --send \"c6 info\" --send \"c6 write c6img\" --send \"c6 sdio\" --reply-timeout 10 --log $slot/l.txt"
expect pass "$B 720 load-ram PORT $slot/k.bin --send \"c6 status\""
expect pass "$B 720 load-ram PORT $slot/k.bin --send ver --send \"c6 info\" --send mem"
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 reflash\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 write other\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 status; ls\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 status\"; ls"
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 status\"x"
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 status\"x --send \"c6 status\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 info\"/x --send \"c6 info\""
expect pass "$B 720 load-ram PORT $slot/k.bin --send \"c6 info\" --send \"c6 info\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6  status\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send 'c6 status'"
expect deny "$B 720 load-ram PORT $slot/k.bin \"c6 status\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"c6 status
\""
expect deny "$B 720 load-ram PORT $slot/k.bin --send \"\$(c6 status)\""
expect deny "$W $slot/k.bin --send \"c6 status\""
expect deny "$slot/tools/agent-bench.sh 720 load-ram PORT k.bin --send \"c6 status\""
expect deny "bash $B 720 load-ram PORT $slot/k.bin --send \"c6 status\""
# #735 (owner 12-08): the read-only `c6 log <n>`, n exactly 1..120, quoted, only as the value of --send
expect pass "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 1\""
expect pass "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 9\" --send \"c6 log 99\" --send \"c6 log 120\""
expect pass "$B 735 load-ram PORT $slot/k.bin --send \"c6 status\" --send \"c6 log 110\" --send \"c6 info\""
expect pass "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 42\" --send \"c6 log 42\""
# #818: the bench words `c6 rom` and `c6 reset`, exact and quoted only
expect pass "$B 818 load-ram PORT $slot/k.bin --send \"c6 rom\" --send \"c6 status\" --send \"c6 reset\""
expect deny "$B 818 load-ram PORT $slot/k.bin --send \"c6 rom now\""
expect deny "$B 818 load-ram PORT $slot/k.bin --send \"c6 reset; ls\""
expect deny "$B 818 load-ram PORT $slot/k.bin --send \"c6 resetx\""
expect deny "$B 818 load-ram PORT $slot/k.bin --send \"c6 rom\"x"
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 0\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 121\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 1200\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 007\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log -1\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 5 x\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 5; ls\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 5\"; ls"
# #809: `scenario` is a badge verb: only through the wrapper; the name is a plain argument
expect pass "$B 809 scenario c6-link PORT --image $slot/k.bin --slot kernel_b --ram-image $slot/r.elf --log $slot/s.log"
expect deny "$slot/bench/target/release/lichen-bench scenario c6-link /dev/ttyACM0"
expect deny "lichen-bench scenario c6-link /dev/ttyACM0"
expect deny "cargo run --release -- scenario c6-link /dev/ttyACM0"
# #794 (owner 12-09): c6-link-bench `c6link <verb> <numbers>` and dev-image `svckill <n>`, quoted, only as --send values
expect pass "$B 794 load-ram PORT $slot/k.bin --send \"c6link start\" --send \"c6link status\" --send \"c6link reset\""
expect pass "$B 794 load-ram PORT $slot/k.bin --send \"c6link burst 10\" --send \"c6link diag 2 12345\" --send \"c6link diag 200\""
expect pass "$B 794 load-ram PORT $slot/k.bin --send \"c6link bl set 50 0\" --send \"c6link bl get\" --send \"c6link echo 7 8\""
expect pass "$B 797 load-ram PORT $slot/k.bin --send \"svckill 4\" --send \"c6 status\" --send ver"
# #797: --send on the flashed-kernel verbs (run, loop) is judged by the same quoted-value rule
expect pass "$B 797 run PORT $slot/k.bin --slot ota_0 --prod --for 35 --send \"svckill 4\" --reply-timeout 10"
expect pass "$B 797 run PORT --reset-only --send \"svckill 4\" --send ver"
expect pass "$B 797 loop PORT --cycles 2 --send \"svckill 4\""
expect deny "$B 797 run PORT --reset-only --send \"svckill all\""
expect deny "$B 797 run PORT --reset-only --send \"c6 reflash\""
expect deny "$B 797 run PORT --reset-only --send \"svckill 4\"; ls"
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link flash\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link echo hello\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link diag 2 abc\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link burst -1\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link burst 123456\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link bl set 50\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link status; ls\""
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link status\"; ls"
expect deny "$B 794 load-ram PORT $slot/k.bin --send \"c6link status\"x"
expect deny "$B 794 load-ram PORT $slot/k.bin --send 'c6link status'"
expect deny "$B 797 load-ram PORT $slot/k.bin --send \"svckill\""
expect deny "$B 797 load-ram PORT $slot/k.bin --send \"svckill all\""
expect deny "$B 797 load-ram PORT $slot/k.bin --send \"svckill 4 5\""
expect deny "$B 797 load-ram PORT $slot/k.bin --send \"svckill \$(id)\""
expect deny "$W $slot/k.bin --send \"svckill 4\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6 log 5\"x"
# #822/#631 (main 12-10): the sys-dev words `setting get|set` (plain tokens, optional caps=<hex>) and `power off|reboot`
expect pass "$B 822 load-ram PORT $slot/k.bin --send \"setting set ui.theme dark\" --send \"setting get ui.theme\""
expect pass "$B 822 run PORT --reset-only --send \"setting set ui.theme dark caps=0x40\" --send \"setting get ui.theme caps=0x0\""
expect pass "$B 631 load-ram PORT $slot/k.bin --send \"power off\""
expect pass "$B 631 load-ram PORT $slot/k.bin --send \"power reboot\" --send ver"
expect deny "$B 822 load-ram PORT $slot/k.bin --send \"setting set ui.theme \$(id)\""
expect deny "$B 822 load-ram PORT $slot/k.bin --send \"setting set ui.theme dark\"; ls"
expect deny "$B 822 load-ram PORT $slot/k.bin --send \"setting set ui.theme dark;ls\""
expect deny "$B 822 load-ram PORT $slot/k.bin --send \"setting set ui.theme dark\"x"
expect deny "$B 822 load-ram PORT $slot/k.bin --send \"setting erase ui.theme\""
expect deny "$B 822 load-ram PORT $slot/k.bin --send \"setting set a b c d\""
expect deny "$B 631 load-ram PORT $slot/k.bin --send \"power sleep\""
expect deny "$B 631 load-ram PORT $slot/k.bin --send \"power off now\""
expect deny "$W $slot/k.bin --send \"power off\""
# #764 (main 12-11): the sys-dev clock words, whole quoted value only
expect pass "$B 764 load-ram PORT $slot/k.bin --send \"time get\" --send \"time set 1797000000 manual\""
expect pass "$B 764 load-ram PORT $slot/k.bin --send \"time set 1797000000 netauth caps=200\""
expect deny "$B 764 load-ram PORT $slot/k.bin --send \"time set now manual\""
expect deny "$B 764 load-ram PORT $slot/k.bin --send \"time get; ver\""
expect deny "$W $slot/k.bin --send \"time get\""
# #836: the sys-dev storage words, whole quoted value only
expect pass "$B 836 load-ram PORT $slot/k.bin --send \"fs check deep\" --send \"fs format foreign\" --send \"fs abort\""
expect pass "$B 836 load-ram PORT $slot/k.bin --send \"fs sum /apps/hello/app.elf\" --send \"fs upload /data/x/f_1\""
expect pass "$B 836 load-ram PORT $slot/k.bin --send \"fs wipe foreign\" --send \"fs format ok\""
expect pass "$B 836 load-ram PORT $slot/k.bin --send \"fs rm /apps/hello/app.elf\" --send \"fs rm /apps/hello\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs rm /\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs rm /a;ver\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs rm /a /b\""
expect deny "$W $slot/k.bin --send \"fs rm /apps/hello/app.elf\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs wipe ok\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs format all\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs sum /a;ver\""
expect deny "$B 836 load-ram PORT $slot/k.bin --send \"fs check; ver\""
expect deny "$W $slot/k.bin --send \"fs check\""
# #734: the sys-dev C6 install words, whole quoted value only; `c6up usb` and `fs append` are the helper's own lines
expect pass "$B 734 run PORT --reset-only --send \"c6up status\" --send \"c6up abort\" --send \"c6up sd /c6/fw.c6img\""
expect pass "$B 734 run PORT $slot/k.bin --slot kernel_a --prod --upload $slot/c6.bin --send \"c6up upload\" --reply-timeout 30"
expect pass "$B 734 run PORT --reset-only --upload $slot/c6.bin --send \"fs upload /c6/fw.c6img\""
expect deny "$B 734 run PORT --reset-only --send \"c6up usb 9\""
expect deny "$B 734 run PORT --reset-only --send \"c6up sd c6\""
expect deny "$B 734 run PORT --reset-only --send \"c6up status now\""
expect deny "$B 734 run PORT --reset-only --send \"c6up upload /c6/x\""
expect deny "$B 734 run PORT --reset-only --send \"c6up sd /a;ver\""
expect deny "$B 734 run PORT --reset-only --send \"fs append 4 /a\""
# #640: the app publisher words
expect pass "$B 640 run PORT --reset-only --send \"pkg list\" --send \"pkg add 00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\" --send \"pkg remove 0011223344556677\" --send \"pkg clear\""
expect deny "$B 640 run PORT --reset-only --send \"pkg add 00\""
expect deny "$B 640 run PORT --reset-only --send \"pkg add 00112233445566778899AABBCCDDEEFF00112233445566778899aabbccddeeff\""
expect deny "$B 640 run PORT --reset-only --send \"pkg list; ls\""
# #861: the P4 slot update words; `p4up usb` and `p4up c6 usb` are the helper's own lines
expect pass "$B 861 run PORT --reset-only --send \"p4up put 4c53554d0101040003000000\" --send \"p4up verify\" --send \"p4up status\" --send \"p4up sd /up/kernel.slot.bin\" --send \"p4up c6 sd /up/fw.c6img\""
expect pass "$B 861 run PORT --reset-only --upload $slot/c6.bin --send \"p4up upload 1869380\" --send \"p4up c6 upload 1869380\""
expect deny "$B 861 run PORT --reset-only --send \"p4up usb\""
expect deny "$B 861 run PORT --reset-only --send \"p4up c6 usb 9\""
expect deny "$B 861 run PORT --reset-only --send \"p4up put zz\""
expect deny "$B 861 run PORT --reset-only --send \"p4up put 4C\""
expect deny "$B 861 run PORT --reset-only --send \"p4up sd up/k\""
expect deny "$B 861 run PORT --reset-only --send \"p4up upload 0\""
expect deny "$B 861 run PORT --reset-only --send \"p4up verify; ls\""
expect deny "$B 861 run PORT --reset-only --send \"p4up expect 1 00\""
expect deny "$B 734 run PORT --reset-only --send \"c6up status\"; ls"
expect deny "$W $slot/k.bin --send \"c6up status\""
# #844: the sys-dev key injection words
expect pass "$B 844 load-ram PORT $slot/k.bin --send \"key enter\" --send \"key esc down\" --send \"key k61 up\""
expect pass "$B 844 run PORT --reset-only --send \"keys left left enter\" --send \"keys a b c d e f g h\""
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"keys a b c d e f g h i\""
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"key enter hold\""
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"key k0\""
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"key k81\""
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"key enter\"; ls"
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"key \$(id)\""
expect deny "$B 844 load-ram PORT $slot/k.bin --send \"key enter\"x"
expect deny "$W $slot/k.bin --send \"key enter\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"c6  log 5\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send 'c6 log 5'"
expect deny "$B 735 load-ram PORT $slot/k.bin \"c6 log 5\""
expect deny "$B 735 load-ram PORT $slot/k.bin --send \"\$(c6 log 5)\""
expect deny "$W $slot/k.bin --send \"c6 log 5\""
# Main: no agent_id, unchanged
expect pass "tools/badge.sh load-ram /dev/ttyACM0 k.bin" "" /
expect pass "tools/badge.sh flash-fw /dev/ttyACM0" "" /
expect pass "ssh host ls" "" /
expect pass "tools/v3-load-ram.sh k.bin" "" /
expect pass "tools/agent-bench-install.sh bench/target/release/lichen-bench" "" /
expect pass "bench/target/release/lichen-bench deploy /dev/ttyACM0 l.txt" "" /
expect pass "bash tools/v3-load-ram.sh k.bin; ls" "" /
expect ask "tools/badge.sh flash-fw /dev/ttyACM0 --wipe-storage" "" /
expect ask "tools/badge.sh restore /dev/ttyACM0 f.bin --yes" "" /
expect deny "tools/badge.sh fw 192.0.2.1 mesh send Public hi" "" /
[ "$fail" = 0 ] && echo "guard_agent_test: ok"
exit "$fail"
