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

## Live (2026-12-05, after #701: badge ON the flash host)
- Start with `orchestration/tools/recover.sh` (no flags 12-05), then the latest comments on #663. Live records: `~/.local/state/lichen-orch/`.
- v3 = **704c66df** (pushed; local `v3` fast-forwarded). All work merged: no open PRs, every slot clean and detached at origin/v3 (wt-1..5) or origin/main (wt-6..8).
- The badge runs the #616 layout from `~/badge-backups/deploy-701/deploy.manifest`: stage d5b208f8, table 759ea743, prod 704c66df (128 B L2)
  in kernel_a and kernel_b, bootstate seq 1 GOOD (12-05 09:40). No bench.lock.
- Backups: v2 restore `recover --backup …20261127-190658.bin --force-data` (proven 12-04); First Light
  `~/badge-backups/badge-esp32p4-first-light-09a7c007-20261204-113017.bin`; #616 manifests `~/badge-backups/cutover-616/`.
- Bench tool: `v3/bench/target/release/lichen-bench` built in wt-1 (copy in wt-2); rebuild it there if the slot was rebuilt.
  `agent-wt done` checks against main only: for v3 slots detach + `agent-wt release`; branch deletion is the owner's (`git branch -D` is denied).
- **Badge free** (12-06 ~17:30). #663 run 1 PASS 100/100; run 2 stopped at 106/107 on a bench kill race (#704, fix then re-run).
- **Agents running (Foundation plan on #610, owner go 12-06):** wt-5 #703 impl-703; W1: wt-2 #663 perf emitters (impl-663, may
  touch sched.rs on_trap only, rebases after #703), wt-3 #623 (impl-623, check-b, decisions on #623), wt-4 #696 (impl-696,
  stage owns the mark, decisions on #696), wt-6 #695 (impl-695), wt-7 #699 (impl-699). Merge order: #703, #695, then #696.
  #695 + #696 = ONE stage+kernel deploy, owner go before the write. Review: lichen-reviewer (Opus) for #623/#695/#696/#703.
- **Old v2 issues (#11-#582, 127):** owner approved carry-over then close. Agent carry-v2 drafts to scratchpad `carry/`
  (per-v3-issue comments, backlog.md, close-map.tsv); main posts them, creates the backlog issue, closes all 127 not planned.
  Triage table: scratchpad `v2-triage.md`.
- **C6 Rust kernel:** design `docs/superpowers/specs/2026-12-06-c6-rust-kernel-design.md` (approach 1 thin C6, owner
  decisions 1-3 + builder calls 4-7 in it). Waits for owner approval of the doc; then: epic, rewrite #636-#638, override note
  on #606, superpowers:writing-plans.
- Next, in order:
  1. #703: core 0 idle accounting (split from #659, not a blocker).
  2. #696 deferred.
