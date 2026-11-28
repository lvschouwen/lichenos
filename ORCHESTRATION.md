# Orchestration: standing notes

A pointer, not a log. Open work, decisions and evidence of finished work live on the GitHub issues
(`gh issue list`, `--label now`, `--label needs-lucas`). Never record done work here (#483). Write a line
here only for live state that exists nowhere else (a running soak or agent and its run dir), and remove it
when the run ends. The old wave logs are in git history (before #483).

## Process (owner, 2026-11-13)
- A wave = a batch of reviewed merges. Merge one branch at a time (rebase, ff-only, full check), push, relabel
  build, ONE flash, then a brief remote bench run from a script main writes. A wave closes only after its bench.
- Flash over Wi-Fi without asking (P4 and C6, C6 bundle first). Ask the owner only when the permission check refuses.
- Bench scripts: remote only, every allowed command listed, on-air sends only to `#badgetest`. Bench debt is
  folded into wave benches; a read-only prep agent compiles the steps from the issues first.
- When the owner is at the badge, announce each visible step and wait. Destructive steps and injected Enter
  presses need his word. Steps that would put a secret through main's context go into an owner-run `!` script
  (`~/.config/why2025-badge/owner-onair.sh`, `owner-token.sh`).
- Security checklist for briefs and reviews: `orchestration/plans/epic-395.md` section 6.

## Merging
- `orchestration/tools/merge-one.sh <slot> <branch> <tag>` merges one reviewed branch: records the branch's
  non-size baseline removals, rebases (main's size lines win; source and test lists union-merged by `union.py`),
  re-applies the removals, fast-forwards, runs the full check, commits the size lines. It stops on any other
  conflict: resolve it in the slot, `git rebase --continue`, run it again. `SOAK_SCRATCH` = a dir for its logs.
- `tools/standard-baseline.txt` conflicts: keep the branch's non-size changes, take main's file, let the check
  rewrite the size lines. `host_tests/CMakeLists.txt` and component source lists: union-merge.
- `tools/gate_manifest.txt` is generated: on a conflict take the branch's side and run
  `tools/check_layers.sh --gen-manifest`. A new gate or console function needs a `cap-func` line in `tools/layers.conf`.
- A branch whose own commits add then remove a source-list entry gets it back from the union merge (commit-by-commit rebase): the check fails with "Cannot find source file"; drop the line on main and re-run (#558).
- After a submodule pointer moves on main, a rebased slot shows `meshcore` dirty:
  `git -C <slot> submodule update meshcore`, then `agent-wt done`.
- After `cd` into a slot, prefix main's commands with `cd /home/lucas/coding/why2025-badge &&`.

## Guards
- `.claude/hooks/guard-badge.sh` judges a command whole and cut before every console verb. Text that names a
  gated console command next to a line that reaches the badge is refused, even inside an issue body or a commit
  message: write such text with Write and pass `--body-file`.
- A mesh send line to any channel but `#badgetest` in a Bash command is refused, also as issue text.
- With the badge's allow list ON, Wi-Fi updates, C6 pushes and `fw slot other` are refused (#420).

## Bench
- Helper: a scratchpad `fw.sh` (ten lines around `tools/badge.sh fw <ip>`, redacts addresses) and a 0600
  `badge-ip` file; a copy of the IP file is kept at `~/.config/why2025-badge/badge-ip`. Never print the address.
- Developer mode stays on. Never confirm Settings > Display > Reset order. Never copy the owner's saved position.
- DMA gate: free >= 89981, min >= 80650 (current images read about 145 KB free, 139 KB min).
- Status-history polling is off on the badge, so it does not transmit by itself after a MeshCore start.
- `fw storage` listings during a soak skew the timing figures: note them when you run one.
- Soak tooling: `tools/soak_driver.py`, `tools/soak_report.py` (trend, expected, census, air); config in
  `~/.config/why2025-badge/soak-driver.conf` (never print it). The census needs the serial log cut to the soak's boot.

## Recovery after a /clear
Records and format: `orchestration/records.md`. Nothing below deletes, resets or cleans a slot.
1. Agents: `ListAgents`; note who is still running and who finished but shows running.
2. `orchestration/tools/recover.sh`: worktrees, lane and review records reconciled against git, the next actions.
3. Reconcile every FLAG it prints (checkpoint not on branch, branch missing, slot dirty but ready, stale record): fix the record with `lane.py set`, or message the owner.
4. Reviews (v3 reviews use `lichen-reviewer`, which also covers Rust and asm and writes its own record): resume each pending one as a delta (the printed range); post finished ones with `orchestration/tools/publish-review.sh <file>` (prints the command, main runs it).
5. Merge-ready: lanes listed under READY TO MERGE (ready-to-merge, no wip commits, ok review): rebase, gate, merge one at a time.
6. Resume: for each PRESERVE slot or interrupted lane, restart the owner from its wip checkpoint and `next:` line in the same slot; never reset a slot with unfinished work.
7. Bench jobs: the BENCH section (lock, `lichen-bench job list`); wait for the holder before any badge work.
8. Critical path: `gh issue list --label now` and `--label needs-lucas` (the latest comment is the state), then pick the next wave.

## Live (2026-11-28 21:00, v3 Foundation; owner away until ~22:00, autonomous block plan on #642 ~17:00: queue, stop line, never-block rule)
- Start with `orchestration/tools/recover.sh`, then the latest #642 comments (state 21:00 has the final lane table and owner sequence). Live records: `~/.local/state/lichen-orch/`.
- main ed8c4f2b (#675, #667, #677). v3 9c775641 (#666, W2 B and C, #665, #676, #677; benches PASS incl. health-bench panic/hang). Since #677 a dirty tree always runs the gate. After every push check `.git/config` core.bare, local user.*, `git reflog show main`.
- v3 push: in the slot run `bash tools/gate/check.sh v3` first (it stamps; a long unstamped hook lost the SSH connection once), then `git -C <slot> push origin HEAD:v3`.
- **W3 is STACKED on unmerged A. Never `push origin HEAD:v3` from wt-1, wt-5, wt-6, wt-7, wt-8 or wt-9.** A, D, F, G review-ok; E ok-after M1 (607d96c0 delta in review). Benched: A, E, F (at 22115ce2); D only console at dfd8116e; G host-only. wt-6 = local integration branch chore/642-w3-integration (impl-659-2e). SHAs in the #642 21:00 table: A c8dab55c (wt-7), D 34418572 (wt-1), E 607d96c0 (wt-8), F 308c4fe7 (wt-9), G b540413e (wt-5, on D).
  - A is HELD for the owner serve.rs hook (needs-lucas, #659; placement note there). Never make the hook for an agent.
  - Owner sequence: hook in wt-7, a prod --follow run shows the reap, regen the prod fixture, merge A; then rebase, gate, bench and merge D, F, E, G one at a time.
- Health-bench modes: `LICHEN_HEALTH_BENCH=<panic|hang|wdt|budget> ./build.sh esp32p4 health-bench` in a slot's v3/. Check images: profile `check` builds check-a and check-b.
- Bench (RAM only): `tools/v3-load-ram.sh <slot>/v3/target/lichen/esp32p4/kernel-check-{a,b}.bin --timeout 60`; prod `kernel.bin --follow --timeout 60`; judge with `<slot>/tools/v3_bench_report.py [--prod]`. Console: build `<v3 slot>/v3/bench` (`cargo build -q --release --target x86_64-unknown-linux-gnu --manifest-path <slot>/v3/bench/Cargo.toml`), then `lichen-bench load-ram "$(cat ~/.config/why2025-badge/port)" <img> --follow --timeout 60 --send <cmd>...`.
- Badge: v3 stage 7f80953e at 0x2000, ota_1 = c9f54fee kernel, v2 table. Back to v2: `~/badge-backups/stock-bootloader-0x2000-0x7fff.bin` at 0x2000; full images `badge-esp32p4-ttyUSB1-20261127-190658.bin` (sha OK). No flash writes in this block (stop line).
- v3 slots are released by hand: detach at origin/v3, rm the claim file (no branch deletion in this block). `agent-wt reset --force` is refused: use `git -C <slot> switch -c <branch> <base>` + `agent-wt claim`. Free for reuse: wt-6 (677 merged), wt-10 (671), wt-4 (667, main tree).
- Kept: branches `docs/595-pending-bit-keep`, `chore/keep-wt1-bb169b1c`, stray `side` (owner decides).
- v3 graph: graphify-v3/ (refresh after v3 merges, .claude/docs/graphify.md).
