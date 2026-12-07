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

## Live (2026-12-07 ~14:00, continuous orchestration; plan on #724)
- **v3 never edits v2/v1 paths** (owner 12-07): firmware/, c6/, shared/, host_tests/, sdapps/, third_party/, meshcore/, esp_hosted/; put it in every brief.
- Owner directive 12-07 (14:00 prompt): finish wave (#740 -> #628 -> #625a -> #720 drill), then #625b full IPC contract (#752 option A), #748-#750/#744, C6 Rust #734-#736, #700 then #632/#629/#633/#635. Core apps = separate binaries in internal flash, loaded into PSRAM, no SD needed.
- Lanes (slot, branch, owner):
  - wt-6 claimed 746: `bench` (Opus) the only badge holder; builds bench-only images there. Batch now: #628 check-a (4f255dd2), #740 c2+d1-d6, RWDT row (health-bench hang at ee5b86bc). Logs in the session scratchpad, evidence posted on the issue.
  - wt-5 `feat/740-load-window` ee5b86bc FROZEN until d6 (bench reads its images). Then impl-740: L1-L3 of rev-740-r2, rebase, gate, rev-740 delta, merge with main's M2 fd07c381 + docs commits, reinstall lichen-bench from origin/v3.
  - wt-2 `feat/628-irq-routing` 4f255dd2: after check-a, rev-628 delta d152e397..4f255dd2, rebase, merge.
  - wt-3 `feat/625-handles-ipc-timers` 7298eb82 (group a): after #740: rebase, check-b, bench iso.30, merge.
  - wt-4 `feat/625-ipc-svc-groupb` stacked on 7298eb82: impl-625 (Opus), group (b) + #752 option A; rebase --onto after group a merges.
  - wt-7 `fix/700-glyph-blit`: impl-700 (Sonnet), CPU drawing to 30 fps.
  - wt-1 `fix/747-require-row-ids` (main base): impl-747 (Sonnet), then a reviewer (guard change).
- Held: #735 until the #720 write row passes (drill = first bench job after the #740 merge, kernel-c6-dev rebuilt post-#740); #748 until #740 merges; #744 docs lane when a slot frees.
- `agent-wt done` only knows main (.claude#59): release a v3 slot by hand (detach at origin/v3, `git branch -d`, `agent-wt release`); `reset --force` is safe on a clean slot sitting on a v3 commit.
- A rebase changes SHAs: a commit that is new or changed needs a fresh record (`review.py add`); a commit naming two issues needs `review.py also` on its record. `extend` refuses a rebase.
- #648 experiment parked on origin/exp/648-prefetch, not for merge.
- Graph: `--graph graphify-v3/src/graphify-out/graph.json`; refresh after each v3 merge. A long gate drops SSH: verify the origin ref and retry.
