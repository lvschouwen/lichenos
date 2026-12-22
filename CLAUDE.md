# Lichen OS (WHY2025 badge)
A native Rust operating system. The ESP32-P4 runs the Lichen kernel (RISC-V M-mode kernel, U-mode apps behind per-app PMP, services in PSRAM); the ESP32-C6 is a radio coprocessor running Lichen's own Rust C6 firmware. MeshCore is an app on top. WHY2025 is the first supported platform, with no speculative hardware abstraction. Spelling: Lichen, MeshCore. Apache-2.0 (`LICENSE`, `NOTICE`).

## Layout
- Cargo workspace at the root: `abi/` (app ABI), `kernel/`, `kcore/` (no_std logic, host-tested), `link/` (P4 <-> C6 protocol), `fs/`, `gfx/`, `ui/`, `platform/esp32p4/`, `apps/`, `probe-*`/`perflab/`. Own workspaces: `boot/` (stage), `c6/` (C6 firmware), `sdk/`, `bench/` (lichen-bench). `perf/` targets, `docs/`, `tools/` (checks, gate, bench helpers), `orchestration/`.
- The legacy C/ESP-IDF/LVGL tree (v1 BadgeVMS, v2 Lichen) lives on `legacy/v1` and `legacy/v2` (tags and branches); building the old C6 image: `docs/legacy-c6-image.md`.

## Build and check
- While developing: the targeted tests and builds for what you touched (`./check.sh --affected [--base REF]` plans them from `cargo metadata`, never stamps; `--full` = the gate). `tools/managed.sh affected` is green before anyone asks for the gate or an integration (owner 12-20, #922); it stands in for neither. Full gate at integration (merge, push to main; the pre-push hook runs it): `./check.sh` (fmt, host tests, every image profile, clippy, prod-has-no-check-code guards, image and stack checks, QEMU harness, licences, notices, boot/c6/sdk/bench workspaces, gate and guard tests). Log to a file, 600 s timeout (cold builds: background). Gate details: `.claude/rules/build-gates.md`.
- Images: `./build.sh qemu-virt|esp32p4 [profile]` (never `--workspace`). The build id is `fw-<sha>`, `-dirty` for any uncommitted change; pin it with `LICHEN_PIN_BUILD_ID` for byte-identity proofs.
- A moved target dir keeps old absolute paths: `cargo clean` before a comparison build.
- A behaviour change ships with a host test that fails before and passes after; pure logic goes in `no_std` host-testable crates.

## Development badge (owner 2026-12-11)
A development device, not production. Main and the bench owner may, without asking: format, erase, repartition and
corrupt the SD card, run destructive filesystem, power-loss and recovery tests, replace firmware and bootloader, and
provoke failures. The bench words include every sys-dev `fs` word, `fs rm <path>` too (owner 12-11). A recoverable failure is no reason to defer work. The released OS still never formats storage
implicitly or destroys user data (#832, #836).

## Never
- GPL or BadgeVMS code (Apache-2.0 root; new dependencies: `.claude/rules/licences.md`).
- IPs, MACs, host names, SSIDs or tokens in code, commits or issues.
- Console, OTA or on-air sends outside the main session (`lichen-bench` skill). All physical badge access, RAM-only loads included, belongs to the single current bench owner: main, or the bench teammate holding the `tools/agent-bench.sh` claim (#726, which also holds the yard lease `badge`; no backups, no restore of an older image). Wait 75 s after a reboot.
- Write or burn any eFuse (espefuse burn-*, Secure Boot or flash-encryption options, eFuse-controller writes) without Lucas's explicit permission for that write. Reading a summary is fine.

## Working setup
- Dev loop (#808): one sccache for every worktree (`~/.cargo/config.toml` `build.rustc-wrapper`; bin crates are not cacheable); `lichen-bench image-size|image-diff <elf>` (regions, headroom, top symbols), `lichen-bench decode-crash <log>` (exact ELF by the banner's build id; `build.sh` archives kernel ELFs in `~/.local/state/lichen-elfs`, newest 5 ids).
- Yard (#901) owns builds, gate evidence, work items, slots, integration and the bench lease; `yard.toml` is its configuration (main registers it with `yard project add`).
  Run tasks as `tools/managed.sh <task> [args]` (`gate`, `affected`, `image-esp32p4`, ...): `yard run` when this repository is
  registered, the script itself otherwise, no fallback after yard refused or timed out (exit 3 is not green). Agents start with `yard recover`.
- Build safeguards (#887): target dirs on disk, RAM targets opt-in (`tools/ram-target.sh <tree>` plus `LICHEN_RAM_TARGET=1`). Without yard,
  `build.sh` and `check.sh` take the flock `tools/heavy-lock.sh` (`LICHEN_LOCK_WAIT_S`) and refuse under `LICHEN_MIN_DISK_MB` / `LICHEN_MIN_MEM_MB`. Max four implementation worktrees.
- A brief for a new or redesigned screen asks for visual polish explicitly (within `docs/ui-standard.md`): Opus 5.6 keeps visuals simple unless asked.
- A granted permission stays granted: check this file, the issue's comments and memory before asking the owner to
  approve something, and never ask again for what was already approved.

## Where to look
- `docs/v3-engineering-policy.md` (priorities, build vs reuse, dependency checks, v2 lessons), `docs/v3-memory-map.md`, `docs/psram-architecture.md`, `docs/abi.md`, `docs/sdk.md`, `docs/ui-standard.md` (12 UI rules; cite numbers in reviews), `docs/bono-provenance.md`, `perf/targets.toml` (beat v2, measured).
- Code questions: LSP and grep first; for a genuinely complex cross-crate question, `graphify query "<q>"` on the local AST graph `graphify-out/` (main only; `graphify update .` after merges). Recipe: `.claude/docs/graphify.md`.
- Research only on demand, when a concrete feature or blocker needs it (owner 12-22; no standing pipeline): `.claude/docs/research-pipeline.md`.
- The issue is the spec: `gh issue view N --json body,comments --jq '.body, .comments[].body'`; the latest decision wins. Labels, scoring, bench checks: `.claude/docs/issues.md`.

## Agents (standard: `~/.claude/rules/common/agent-runs.md`)
- Check `agent-check` (= `tools/managed.sh gate`); slots and work items `yard` (`agent-wt` only for the lanes paused in wt-1..4); guards `lichen-implementer.md`, `lichen-reviewer.md`, `.claude/hooks/guard-badge.sh` (fails closed without `tools/onair_guard.sh`).
- Models: Sonnet by default for implementation, orchestration and the bench owner; Haiku for straightforward code and mechanical work; Opus or Fable only when complexity, a failed attempt or a concrete risk justifies it. Effort per task: `low` for routine work and orchestration, `medium` for ordinary implementation, `high` only when justified (pass `effort` on dispatch). At most 6 agents active.
- Product invariants (hold on every task; an independent review only on a concrete risk to one): kernel traps, PMP and syscall checks, task and memory books, the P4 <-> C6 contract (#234), DMA and cache coherence, gates that must not fail open, anything that changes what the badge transmits, eFuses.
- Pre-push gates are `docs` and `rust` (`tools/gate/check.sh <docs|rust>`; `v3` and `v2` are aliases of `rust` while old bases exist). Branch `main` is the Rust line; `v3` stays gated as a pointer until retired (#776).
- Review records (`orchestration/records.md`, `~/.local/state/lichen-orch`) stay: `orchestration/tools/review.py` (the pre-push gate reads them). After a /clear run `yard recover`; `lane.py` and `recover.sh` only for the paused lanes.
- Conflict files: `Cargo.toml` (members), `Cargo.lock`, `check.sh`, `THIRD_PARTY_NOTICES.txt`, `tools/gate/*`, `.claude/agent-wt.conf`, `yard.toml`.
