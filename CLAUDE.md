# Lichen OS (WHY2025 badge)
ESP32-P4 runs Lichen (ESP-IDF 6.1, LVGL 9.6); ESP32-C6 is a radio coprocessor (Wi-Fi via esp_hosted, LoRa). MeshCore is an app on top. Spelling: Lichen, MeshCore.

## Layout
- `firmware/` P4 image (`firmware/components/`, apps behind `lichen_api`); `c6/` C6 image; `shared/lora` built into both; `host_tests/` ESP-free unit tests; `tools/` badge.sh and checks; `docs/` design docs.
- Submodules: `meshcore/` (fork, branch why2025-badge; never write in it), `esp_hosted/` (fork), `third_party/*`.

## Build and check
- Full check, green before every commit: `BADGE_IDF_PATH=~/esp/esp-idf-v6.1-head ./firmware/build.sh build` (static checks, host tests under ASan+UBSan, C6 + P4 images, layer, standard and licence checks). Log to a file, 600 s timeout. Gate details: `.claude/rules/build-gates.md`.
- Host tests only: `cmake -S host_tests -B host_tests/build && cmake --build host_tests/build -j8 && ctest --test-dir host_tests/build`.
- The full check ends with the release build (`firmware/build-release`, +~10 s with nothing changed, ~1 min after a source change, #401); `BADGE_SKIP_RELEASE=1` skips it but exits 3, so it never stamps green.
- A green build rewrites the `size` lines of `tools/standard-baseline.txt`: commit them, never restore. More than +8 KB per archive over the merge base fails; baselines only shrink.
- `git restore dependencies.lock` unless dependencies changed. After committing: `BADGE_IDF_PATH=~/esp/esp-idf-v6.1-head ./firmware/build.sh reconfigure build` (label `fw-<sha>`).
- `sdkconfig` is gitignored; `sdkconfig.defaults` (firmware/ and c6/) is the truth.
- A behaviour change ships with a host test that fails before and passes after; pure logic goes in ESP-free `.c` files.

## Never
- GPL or BadgeVMS code in `c6/` or `shared/lora/` (Apache-2.0). New libraries: `.claude/rules/licences.md`.
- IPs, MACs, host names, SSIDs or tokens in code, commits or issues.
- Console, OTA or on-air sends outside the main session (`lichen-bench` skill). Agents flash, wipe and run the dev badge only through `tools/agent-bench.sh` under their own claim (#726, owner 12-07: no backups, no restore of an older image) or the #614 load-ram carve-out. Wait 75 s after a reboot.
- Write or burn any eFuse (espefuse burn-*, Secure Boot or flash-encryption options, eFuse-controller writes in v3) without Lucas's explicit permission for that write. Reading a summary is fine.

## Where to look
- `docs/architecture.md`, `docs/app-api.md`, `docs/shell-design.md`, `docs/code-standard.md`, `docs/ui-standard.md` (12 UI rules; cite numbers in reviews).
- v3 work: `docs/v3-engineering-policy.md` (priorities, build vs reuse, dependency checks, v2 lessons) and `v3/perf/targets.toml` on the `v3` branch (beat v2, measured).
- Code questions: the v3 graph first, `graphify query "<q>" --graph graphify-v3/src/graphify-out/graph.json` (also in agent briefs; agents cannot run graphify). Refresh it after every v3 merge. Recipe and the v2 graph: `.claude/docs/graphify.md`.
- The issue is the spec: `gh issue view N --json body,comments --jq '.body, .comments[].body'`; the latest decision wins. Labels, scoring, bench checks: `.claude/docs/issues.md`.

## Agents (standard: `~/.claude/rules/common/agent-runs.md`)
- Check `agent-check` (`reconfigure` relabels); warm pool `agent-wt`; guards `lichen-implementer.md`, `lichen-reviewer.md`, `.claude/hooks/guard-badge.sh`.
- Tiers (owner 12-08, this repo's list wins over agent-runs.md): Sonnet implementers, reviewers and bench holder; Haiku for mechanical work; Opus only as a short-lived plan or review for genuinely hard architecture, security or hardware questions. At most 6 agents active (aim for 4). Rules: ORCHESTRATION.md "Economy".
- Risk areas (one independent reviewer pass, or keep the work in main): the LVGL lock / UI service, task and memory books, raw-hook tables, the P4 <-> C6 contract (#234), DMA/internal RAM, anything that changes what the badge transmits.
- v2 is retired (owner 2026-12-06: its issues closed, the badge runs v3 from flash); v3 is the only line. The v3 gate is `tools/gate/check.sh v3` (built by #666), not `firmware/build.sh`.
- Records (`orchestration/records.md`) live in `~/.local/state/lichen-orch`, written only through `orchestration/tools/` (`lane.py`, `review.py`). Agents commit `wip(<scope>):` checkpoints and update their lane record. After a /clear run `orchestration/tools/recover.sh` first, then the ORCHESTRATION.md recovery steps.
- Conflict files: `host_tests/CMakeLists.txt`, component `CMakeLists.txt`, `tools/layers.conf`, `tools/layers-baseline.txt`, `tools/standard-baseline.txt`, `tools/cppcheck-baseline.txt`, `tools/gate_manifest.txt`, `sdkconfig.defaults`, `boot_order[]`.
