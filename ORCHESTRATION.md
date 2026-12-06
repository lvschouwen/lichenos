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

## Live (2026-12-06 ~18:15, stop point)
- Start with `orchestration/tools/recover.sh`, then `ListAgents`. Live records: `~/.local/state/lichen-orch/`.
- v3 = **b8cb44c6** (merged today: #699 5f5899d5 closed; #695 45f1b88d, #703 cc7f1b2d, #696 6474caee and #663 b8cb44c6 open until the bench). The badge runs 704c66df (#616 layout, deploy-701 manifest); nothing flashed today.
- **No badge flash, deploy or OTA until C1 works (load-ram allowed for C0/C1 dev)** (owner, #642). Then ONE combined P4 + C6 session, in order:
  1. The P4 deploy: the stage plus BOTH kernel slots (rule on #696), with #695, #696, #703, #663, #623.
  2. C0: back up the C6 flash, then a restore drill.
  3. The reference slave onto the C6 through C0.
  4. The C1 link tests.
  Bench checks per issue are on #695, #696, #703, #663 and #623. load-ram IS allowed for C0/C1 development (owner, #642).
- **C6 design approved** (doc status updated). plan-c6 (Plan, Opus) returns the C0/C1 wave table, issue texts (new issues plus rewrites of #636/#638) and the bench script. Main posts them on #642 and waits for the owner's go.
- **Storage policy** (#642, #711): flash holds only the OS and core apps (home, settings, status, updater); everything else comes from SD.
- **Agents in flight:** (plan-c6 still running; its result goes on #642 for the owner's go)
  - impl-623 (wt-3): fixing rev-623-d1 L1-L3 (flood-row flake + 'w' noise, TO_C1/CTL_C0 rows, long comment) in one commit, then rebase onto origin/v3. Then rev-623 delta review, then merge. Old record 623-rev-623: rev-623 marks M1, L1-L8 fixed:38283e1c (verify 0 open).
- Slots free: wt-1 (holds the lichen-bench build at 5f5899d5), wt-2, wt-4, wt-5, wt-6, wt-7, wt-8.
- Filed today: #706 #707 #708 #709 #710 #711.
- v3 merges: `git -C <slot> push origin HEAD:refs/heads/v3` from the reviewed slot (pre-push gate runs there), then detach + `agent-wt release` (agent-wt done only knows main); branch deletion is denied to Claude, so the owner runs `git branch -D <branch>`.
- Owner deletes merged local branches: feat/663-perf-emitters (merged at b8cb44c6).
