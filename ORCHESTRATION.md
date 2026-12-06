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

## Live (2026-12-06 ~19:05, Core Release wave 1)
- Objective: the Core Release (owner directive 2026-12-06), checklist #724, milestone "Core Release"; backlog triaged (#724 comment). plan-c6 approved; Q3-Q5 answered with defaults (to confirm with the owner before the combined session).
- v3 = 74c6edff (merged today: #623 f9c86839, #700 74c6edff; both open until the combined bench). Hold: no flash/deploy/OTA until C1 works (load-ram allowed for C0/C1 dev); then ONE combined P4+C6 session (order on #642).
- In flight: impl-624 wt-2 (ABI contract 3c254f48; rev-624 Opus reviewing; decisions for wave 2 on #624), impl-718 wt-4 (c275c667; rev-718 delta), impl-719 wt-5 (c6img + ROM loader), impl-721 wt-6 (lichen-link; holds v3/Cargo.toml + check.sh), impl-711 wt-7 (prod without test apps).
- Wave 2: one Opus lane lands a table-driven dispatch skeleton (#624 kernel side), then #625 and #626 (+#708 CPU budget) behind it; #722 after #718; #720 after #718+#719; #723 after #721; FAT service crate after #721 (workspace members); #627 SDK after the contract.
- Graph: v3 graph default (`--graph graphify-v3/src/graphify-out/graph.json`); refresh after each v3 merge (.claude/docs/graphify.md).
- v3 merges: `git -C <slot> push origin HEAD:refs/heads/v3` from the reviewed slot (pre-push gate runs there), then detach + `agent-wt release`; the owner deletes merged branches (feat/623-hostile-suite, fix/700-gfx-text-render).
