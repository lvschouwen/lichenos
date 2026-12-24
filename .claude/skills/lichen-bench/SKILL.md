---
name: lichen-bench
description: "Main-session bench procedure for the WHY2025 badge running the Lichen kernel: RAM loads, flashing, console. Agents use tools/agent-bench.sh (#726) or the bench teammate instead."
---

# Lichen bench (main session only)

Subagents never run any of this; their badge route is the bench teammate (`orchestration/bench/firmware-bench.md`) or `tools/agent-bench.sh` under a claim (#726). Before main benches: `tools/agent-bench.sh status` must say free (an agent's claim lives in `~/badge-logs/bench.lock` as `agent <issue> <expiry>`; never `touch` over it). Build the image at the exact commit under test (`./build.sh esp32p4 [profile]`; the banner shows the build id, `fw-<sha>`), and pin `LICHEN_PIN_BUILD_ID` when comparing images byte for byte.

## Tools

- `lichen-bench` (the `bench/` workspace, main's installed binary `~/.local/state/lichen-orch/bin/lichen-bench`, installed by `tools/agent-bench-install.sh`): `load-ram`, `run`, `deploy`, `recover`, `write-region`, `read-region`, `loop`, `diag`, `set-trial`, `scenario`, `soak`, and the host-only `report`, `perf`, `check-image`, `c6img`. Every badge verb holds `~/badge-logs/bench.lock`.
- `tools/v3-load-ram.sh <image.elf|image.bin> [--timeout N] [--follow]` (#614): RAM-only run through the ROM download mode, nothing written to flash, ends in a hard reset back to the flash image. Bench owner only, like every badge command.
- `tools/badge.sh` is the flash-host helper (serial port, serial logger socket, the legacy v2 OTA verbs). Its flash and OTA verbs belong to the legacy v2 firmware (`legacy/v2`); only the console, `load-ram` and log verbs matter for the Rust line.
- The serial logger keeps the USB port: `~/badge-logs/badge-serial.log` has each session between `--- v3 <mode>` markers. Wait at least 75 s after any reboot before sending console commands.
- Host name and port come from `~/.config/why2025-badge/host` and `.../port`; never put them in issues or commits.

## Scenarios (#809)

`lichen-bench scenario <name> <port> [--image <slot image> --slot kernel_a|kernel_b] [--ram-image <elf|bin>] [--log F]` runs a hardware row from `bench/scenarios/<name>.toml` as ONE job under the usual lock (agents: `tools/agent-bench.sh <issue> scenario <name> PORT ...` under the claim). The built-in names are in `scenario::BUILTIN` (`bench/src/scenario.rs`). Each file names its image profile (build that image first) and steps (`flash`, `set-trial`, `reset`, `load-ram`); a capture step has `secs` (the regex wait's timeout), `send` words (written at `kernel ready`, one after the other's reply, the run then ends at the last reply unless `linger = N` keeps it going to ready + N s; only the guard's allowlist: `c6link <verb> <numbers>`, `svckill <n>`, `c6 status|info|log <n>`, read-only console words), and `expect.NN` / `absent.NN` regexes (a small subset: literals, `. \d \s \w`, classes, `* + ?`, `^ $`, `|`; no groups) plus `perf.NN = "<metric> <key> <op> <number>"`. It stops at the first failing step, keeps the full log (`scenario-<name>.log`, or `--log`), runs `decode-crash` on an unexpected crash line, and prints ONE JSON line `{scenario, build, pass, failures, secs, log}`; exit 1 on a failed assertion. A new scenario is a new file plus one line in `scenario::BUILTIN`; main reinstalls the bench binary for agents.

A `screen` word in a step is repaired like `screenshot` and written next to the log as `<log>-<step>-<n>.png`; a picture that stays incomplete fails the run and is named in the JSON line (#972).

## Endurance run (#663)

`lichen-bench soak <port> --hours N [--every 60] --out <dir> (--app <name> | --no-app) [--report <file>]` takes one sample per interval over the diag console (`up`, `boot`, `mem`, `ps`, `faults`, `wdt`, `ipc`) and reads what the serial log gained since the last one, appended to `<dir>/samples.jsonl`. `--app` is started and stopped once an hour (the image must have it; prod has no test apps). The limits are in `perf/soak.toml`. The same command again goes on with the run, after a killed process or a dropped link; a badge reset in between ends it as failed. Three missed samples in a row stop it. It never resets or writes the badge unless `--recover <known-good slot image> --slot <slot>` is given and the badge answered none of those three. `--report` writes the page for `perf/results/`. Exit 0 pass, 1 fail, 4 incomplete (not all of it was seen). The bench lock is held for as long as the process runs. The bench teammate runs it as `tools/agent-bench.sh <issue> soak PORT ...` with `--out` and `--limits` in a slot or under /tmp; its claim lasts two hours at most, so later `yard` shows the badge as free while the run still has it: the lock counts.

## The flash host's job session

Each job holds the flash host through one session. `lichen-bench` sends it a line every 15 s; after 60 s without one (a dropped network) the session gives the badge up, after a port command that still runs (#971). The refusal of a held badge names the command and since when.

## Procedure

1. Host first: `./check.sh` (the full gate) green at the commit, image check passed.
2. RAM-only before flash: `lichen-bench load-ram` / `tools/v3-load-ram.sh` with the check images (`kernel-check-a`, `kernel-check-b`); `tools/v3_bench_report.py <log>` judges each log. One persistent profile is the prod kernel, flashed as its slot image `kernel.slot.bin` (the ESP image plus the KCOLD blob at slot offset 0x040000, #793): `deploy` and `recover` refuse the bare `kernel.bin` of a kcold profile (prod, sys-dev, sys-bench), whose descriptor names a blob it does not carry; load-ram takes `kernel.bin`.
3. Flash only for persistence tests (`deploy`; layout in `docs/v3-memory-map.md`). The P4 and the C6 both keep A/B slots, P4 slot i pairs with C6 slot i, and the P4 owns the C6's install and recovery (`docs/c6-boot.md`). No backups, no routine restores (owner 12-07).
4. Report only the deciding lines; the full log stays on disk.

## On air and eFuses

- MeshCore on air: only `#badgetest` and the agreed test targets. `tools/onair_guard.sh` and the guard hook (`.claude/hooks/guard-badge.sh`) enforce it for console lines; a refusal is the rule working, never route around it. The allow list is the gitignored `.claude/onair-allow.local`. <!-- gate-ok: a file name, not a host -->
- Never write or burn eFuses; reading a summary is fine. The C6 QIO status-register write needs main's explicit go (#735).
- Never press anything that changes what the badge transmits unless Lucas asks.

## Never

- Touch other serial adapters or the docker services on the flash host.
- Put IPs, host names, SSIDs or tokens in issues or commits.
- Route around a hook or permission block: stop and ask.
