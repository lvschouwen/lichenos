# Orchestration: standing notes

A pointer, not a log. Open work, decisions and evidence of finished work live on the GitHub issues
(`gh issue list`, `--label now`, `--label needs-lucas`). Never record done work here (#483). Write a line
here only for live state that exists nowhere else (a running soak or agent and its run dir), and remove it
when the run ends. The old wave logs are in git history (before #483).

## Process (owner 2026-11-13, lean since 12-09, #807)
- Merge at natural pauses, one branch at a time (rebase, ff-only, full check), push; then one flash and a short bench
  run by the bench owner. Targeted checks while developing, the full gate at integration only.
- When the owner is at the badge, announce each visible step and wait. Destructive steps and injected Enter
  presses need his word. Steps that would put a secret through main's context go into an owner-run `!` script
  (`~/.config/why2025-badge/owner-onair.sh`, `owner-token.sh`).
- Security checklist for briefs and risk reviews: `orchestration/plans/epic-395.md` section 6.

## Merging
- `orchestration/tools/merge-one.sh <slot> <branch> <tag>` merges one branch: rebases it onto main (a conflict in
  the workspace `Cargo.toml` member list is union-merged by `union.py`), fast-forwards, runs the full check (`./check.sh`).
  It stops on any other conflict: resolve it in the slot, `git rebase --continue`, run it again. `SOAK_SCRATCH` = a dir for its logs.
- Conflict files: `Cargo.toml` (workspace members), `Cargo.lock`, `check.sh` (the per-profile build and guard lists), `THIRD_PARTY_NOTICES.txt` (regenerate with `tools/gen_notices.py`), `tools/gate/*`.
- After `cd` into a slot, prefix main's commands with `cd /home/lucas/coding/why2025-badge &&`.

## Guards
- `.claude/hooks/guard-badge.sh` judges a command whole and cut before every console verb. Text that names a
  gated console command next to a line that reaches the badge is refused, even inside an issue body or a commit
  message: write such text with Write and pass `--body-file`.
- A mesh send line to any channel but `#badgetest` in a Bash command is refused, also as issue text.
- **One badge holder (owner 12-07, #746; Sonnet since 12-08):** the persistent teammate `firmware-bench-2` (Sonnet; the old Opus `firmware-bench` is retired, never message it) is the only claimant (claim 746). Role, request format and rules: `orchestration/bench/firmware-bench.md`; badge state + queue: `~/.local/state/lichen-orch/bench-state.md` (it owns the file). Lanes never claim: they SendMessage firmware-bench a request with an exact SHA. Main sets the queue priority. Put this in every brief that has bench steps. After a /clear, if the holder is gone from ListAgents, spawn one Sonnet `lichen-implementer` from that file (do not recreate other teammates).
- Agents' badge route (#726): `tools/agent-bench.sh claim|<issue> <verb>|release` on the main install `~/.local/state/lichen-orch/bin/lichen-bench` (main runs `tools/agent-bench-install.sh --origin` after every push to main: it rebuilds from origin/main only when bench/ or boot/ changed). Main checks `tools/agent-bench.sh status` before touching bench.lock.
- With the badge's allow list ON, Wi-Fi updates, C6 pushes and `fw slot other` are refused (#420).

## Bench
- Helper: a scratchpad `fw.sh` (ten lines around `tools/badge.sh fw <ip>`, redacts addresses) and a 0600
  `badge-ip` file; a copy of the IP file is kept at `~/.config/why2025-badge/badge-ip`. Never print the address.
- Developer mode stays on. Never confirm Settings > Display > Reset order. Never copy the owner's saved position.
- DMA gate: free >= 89981, min >= 80650 (current images read about 145 KB free, 139 KB min).
- Status-history polling is off on the badge, so it does not transmit by itself after a MeshCore start.
- `fw storage` listings during a soak skew the timing figures: note them when you run one.
- Soak tooling (`soak_driver.py`, `soak_report.py`) was v2-only and lives on `legacy/v2`; the Rust line has no soak driver yet.

## Economy (owner 12-08, 12-09)
Goal: finished Core Release work per token. Measure with `orchestration/tools/usage.py [--since D] [--by model]`; report at
checkpoints (a #724 comment), not continuously.
- At most 6 agents including main; aim for main, 2-3 implementers and the bench owner. No nested teams.
- Cheapest capable model and effort per task, passed on dispatch (CLAUDE.md "Agents"). Never a long-lived Opus implementer
  (audit 12-08: 89 % of the cost was their cache reads).
- Reuse an implementer for a related next issue while its context is relevant; otherwise a fresh Sonnet one or a short
  subagent. Don't message idle teammates.
- Briefs: issue, slot and branch, files, acceptance criteria, the decisions that apply. Messages under ~150 words, one
  recipient, no polling; logs stay on disk.
- Trust teammates: no re-reading their diffs or rerunning their tests; the full gate at merge is the completion check.
  Independent review only on a concrete risk to a product invariant (CLAUDE.md), one pass, fixes in one commit.
  Non-blocking findings go to the backlog.
- Bench: a lane sends one complete request (SHA, profile, commands, expected lines, pass/fail); the holder batches,
  reuses matching artefacts, keeps logs on disk and replies with a short structured result.

## Recovery after a /clear
Records and format: `orchestration/records.md`. Nothing below deletes, resets or cleans a slot.
1. Agents: `ListAgents`; note who is still running and who finished but shows running.
2. `orchestration/tools/recover.sh`: worktrees, lane and review records reconciled against git, the next actions.
3. Reconcile every FLAG it prints (checkpoint not on branch, branch missing, slot dirty but ready, stale record): fix the record with `lane.py set`, or message the owner.
4. Reviews, if any ran: a pending record blocks its issue at push; finish it as a delta or close it; post finished ones with `orchestration/tools/publish-review.sh <file>` (main runs the printed command).
5. Merge-ready: lanes listed under READY TO MERGE (no wip commits, no open review): rebase, gate, merge one at a time.
6. Resume: for each PRESERVE slot or interrupted lane, restart the owner from its wip checkpoint and `next:` line in the same slot; never reset a slot with unfinished work.
7. Bench jobs: the BENCH section (lock, `lichen-bench job list`); wait for the holder before any badge work.
8. Critical path: `gh issue list --label now` and `--label needs-lucas` (the latest comment is the state), then pick the next wave.

## Worktree pool (owner, 2026-12-07, #729)
- Main owns the slots (`agent-wt`). At most 2 idle warm slots; add a slot only for a parallel lane. One owner per slot; `agent-wt done` right after the merge, then reuse the slot with `agent-wt reset`.
- Keep the build caches: no routine `cargo clean`, no shared CARGO_TARGET_DIR. One sccache is shared by all slots (owner 12-09, #808); ccache stays shared.
- Audit after every /clear (with recover.sh) and at merge checkpoints: `agent-wt list`, `du -sh .claude/worktrees/*`. Slots run ~7.5 GB; legacy v2 build dirs (`firmware/build`, `firmware/build-release`, `c6/build`, ~2.1 GB; ignored on purpose, #776) stay in slots that ran the v2 gate: the owner deletes them once that lane is merged (`rm -rf` is denied to Claude), never while a v2 gate runs there.
- Never discard dirty or unmerged work in a slot without assessing it first.

## Live (2026-12-08 resumed; lane state in the latest #724 comment)
- **Mode (owner 12-08):** continuous autonomous work toward the Core Release (#724) under the Economy rules above; no pause at
  milestones. The owner is needed only for physical action, a scope or architecture change, exhausted recovery, or an
  irreversible op outside authorization.
- **Owner decisions 12-08:** the read-only `c6 log <1..120>` is allowed (#760; equivalent bounded, read-only diagnostics need no
  new approval). ISC is allowed in v3 (#761). Option D for services (#630): small SRAM kernel, fs/gfx/net as U-mode system
  processes in PSRAM. Updates from SD + USB, through a transport-independent pipeline (#640).
- **History (owner 12-07):** v3 lanes never edited the v2/v1 trees; since #776 those trees are gone from the active line and live on `legacy/v2` and `legacy/v1`.
- The Rust line is `main` (#776, 12-08; repo `lvschouwen/lichenos`). Branch `v3` is deleted: never push to it. Lane branches
  are pushed to origin as backups (`feat/<issue>-*`); rewritten branches are backed up as `backup/<issue>-<sha>` (no force push).
- Slots: wt-1 #782 lane C (impl-782a; #792 next), wt-2 #791 (impl-783), wt-4 #790 (impl-632a), wt-12 #736 (impl-736), wt-9 #630 (paused, PRESERVE), wt-6 firmware-bench build slot (claim 746); the rest are detached
  and free. Run `recover.sh` for the live map.
- Main merges a lane whose slot has a running agent from a copy in a free slot (`checkout -B merge/<n> <tip>`, rebase onto
  origin/main, gate, push `HEAD:main`). Release a slot with `agent-wt done wt-N` once its branch is in main.
- Agents cannot write GitHub issues (hook): they draft in the scratchpad, main posts.
- Standing decisions: ABI_VERSION_MIN stays 1; compositor/input owner id = pid; #632 single-buffer present, no core-0 IRQ
  model change; option D for services (ADR-001, docs/adr-001-system-services.md, owner Q1-Q6 on #630).
- The docs gate needs a base: `tools/gate/check.sh docs origin/main`.
- #648 experiment parked on origin/exp/648-prefetch, not for merge. Reproducible-build gaps: #780 (deferred).
- Graph (optional): root `graphify-out/`, `graphify update .` after merges. A long gate or push drops SSH: verify the origin ref and retry.
