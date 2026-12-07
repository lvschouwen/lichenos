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
- **One badge holder (owner 12-07, #746):** the teammate `bench` (Opus) is the only claimant (claim 746). Lanes never claim: they send `bench` a request (issue, image paths, steps with expected PASS lines, stop conditions, dependencies). It batches load-ram first, then flash/deploy together; unmerged-branch deploys need main's go. Put this in every brief that has bench steps.
- Agents' badge route (#726): `tools/agent-bench.sh claim|<issue> <verb>|release` on the main install `~/.local/state/lichen-orch/bin/lichen-bench` (refresh with `tools/agent-bench-install.sh <origin/v3 build>` after a bench-tool merge). Main checks `tools/agent-bench.sh status` before touching bench.lock.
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

## Worktree pool (owner, 2026-12-07, #729)
- Main owns the slots (`agent-wt`). At most 2 idle warm slots; add a slot only for a parallel lane. One owner per slot; `agent-wt done` right after the merge, then reuse the slot with `agent-wt reset`.
- Keep the build caches: no routine `cargo clean`, no shared CARGO_TARGET_DIR and no sccache server across slots (contention, one slot's output served to another). ccache stays shared.
- Audit after every /clear (with recover.sh) and at merge checkpoints: `agent-wt list`, `du -sh .claude/worktrees/*`. Slots run ~7.5 GB; v2 build dirs (`firmware/build`, `firmware/build-release`, `c6/build`, ~2.1 GB) come back in slots whose lane ran the v2 gate (`c6/`, `firmware/` paths): the owner deletes them once that lane is merged (`rm -rf` is denied to Claude), never while a v2 gate runs there.
- Never discard dirty or unmerged work in a slot without assessing it first.

## Live (2026-12-07 ~10:00, continuous orchestration resumed)
- **v3 never edits v2/v1 paths** (owner 12-07): firmware/, c6/, shared/, host_tests/, sdapps/, third_party/, meshcore/, esp_hosted/; put it in every brief.
- Plan and open state: the latest comments on #724 and #642. Owner C6 directive 2026-12-07 (on #642): single C6 slot, P4-owned install (#734), Rust stage and kernel (#735), Rust SDIO slave (#736), #723 cancelled. Lane records are in `~/.local/state/lichen-orch/lanes`.
  - wt-1 `test/720-combined-bench`: impl-720, combined bench. Phase 1 done (#711 #703 #623/#624 #695/#696 pass, #700 FAIL at 25.8 fps). Phase 2: the 10:13 write never ran (bad --timeout); retry with --timeout 900 approved 10:40, fallback bundle on #720. No further C6 write without main's go. probe-psram stale path: #737. Then wt-1 → #735 (Opus).
  - wt-2 `feat/628-irq-routing`: impl-628 (Opus). Wake-and-poll delivery on core 0, check-a rows, #731 folded in.
  - wt-3 `feat/625-handles-ipc-timers`: impl-625 (Opus). Group (a) time/handles/notify/timer, plus the rev-627-abi fixes; group (b) IPC + SVC through core 0 (decision 7 kept).
  - wt-4 `feat/636-link-deltas`: impl-636 (Sonnet, then an Opus review). v3/link plus vectors only; merges first as the agreed interface.
  - wt-5 `feat/740-load-window`: impl-740 (Opus, Opus review). Owner 12-07: window to 0x4FF01000 (236,496 B), BootInfo migration safe; low-SRAM load-ram probe first; merges before #625 group (b), then the kernel-c6-dev limit is lifted.
- Badge order (owner 12-07, C6 critical path first): #720 C6 write → #740 probe → #628 check-a irq rows. Main hands the claim over.
- **State at the 11:10 stop (context full, owner paused the #741 O1 question):**
  - #740 bench-gate commit 2139415d is on origin/v3 and lichen-bench is installed from it (11:20). Give impl-740 the badge after #720 releases (arm, verify, load; run --reset-only --prod; release). impl-740 is coding step 2 (design approved). The temp worktree /tmp/claude-1000/s/263457962990/scratchpad/v3merge can go (`git worktree remove`).
  - #628 d152e397 (wt-2): reviews ok (rev-628d, L1 fixed), ready-to-merge after its check-a irq bench, which comes after #740's probe. Main follow-up: HALF_REQUIRED on main (see #628).
  - #636 58a4afa7 (wt-4): rev-636 delta ok-to-merge. L4 needs a follow-up issue number (records forbid deferring to the epic); send L5 (cap heartbeat_ms at 1000, refuse 0<loss_ms<2000) and L6 (test) to impl-636 or the same issue. Then merge (first, as the interface).
  - #720: C6 write ok 10:42 (ref_slave de735c3a, C6 clean, SDIO 50 MHz). Closed #711 #703 #623 #624 #695 #696 #718 #719 #722. #700 FAIL 25.8 fps (posted, fix lane queued). edc438bd (#711 fixture) in delta review by rev-720, then rebase + merge, close #720. Bench papercuts #745.
  - #625: impl-625's group (a) gate is running; after its commit, review and merge alone. Group (b) waits for #740 and a rebase after #628.
  - #741: the plan is on #741, sub-issues #742 #743 #744 (wave 1) filed but NOT dispatched. O1 decided 11:15 (on #741): hybrid map, kernel region first with two 1 MiB framebuffers (at least 2.25 MiB), hole and data arena unchanged. Next: dispatch #742 and #743 (layout-independent parts); an Opus layout review of the static-first map (exec-arena alignment, app link addresses, NAPOT, MMU, FB DMA, isolation rows) before #744 or any relocation; coordinate double buffering with #632.
- **11:35 parallel lanes:** wt-6 `feat/742-palloc-kernel-owner` impl-742 (Sonnet, Opus review next); wt-7 `feat/743-pma-kcold-entry` impl-743 (Sonnet). rev-740 (Opus) reviewing #740 2139415d..14b83162 (tree = gate-green a587d498; badge probe pending, merge also updates main's tools/v3_load_ram_check.py floor 0x4FF10000 → 0x4FF01000). rev-741-layout (Opus, read-only) on the #741 static-first map; post its result on #741. impl-636 fixing L5+L6 (L4 → #736). impl-625 resumed group (a). Badge with `bench` (#746): queue #740 probe + arm/verify + check-a/b, then #628 check-a irq rows; impl-740 does L1-L3 meanwhile. M2 = main 324a4d03 (local), push after rev-740 verifies it.
- Queued: #734 after #625 merges; a #700 fix lane (from the bench breakdown); #626 after #625; #630 kernel integration (with #727) after #628.
- `agent-wt done` only knows main (.claude#59): release a v3 slot by hand (detach at origin/v3, `git branch -d`, `agent-wt release`); `reset --force` is safe on a clean slot sitting on origin/v3.
- A rebase changes SHAs: a commit that is new or changed needs a fresh record (`review.py add`); a commit naming two issues needs `review.py also` on its record. `extend` refuses a rebase.
- #648 experiment parked on origin/exp/648-prefetch, not for merge.
- Graph: `--graph graphify-v3/src/graphify-out/graph.json`; refreshed at de735c3a; refresh after each v3 merge. A long gate drops SSH: verify the origin ref and retry.
