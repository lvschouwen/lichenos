---
paths:
  - "check.sh"
  - "build.sh"
  - "*/check.sh"
  - "tools/gate/**"
  - "tools/tests/**"
  - ".claude/agent-wt.conf"
  - ".claude/hooks/**"
  - "orchestration/tools/**"
---

# Build gates

## The rust gate: `./check.sh`
- One check for the whole repository, green before every commit: rustfmt, host tests (proptest) of the pure crates, optional miri on the mailbox, no host path in a committed binary, python tool tests, the gate and guard tests (below), release builds of every image profile (`./build.sh qemu-virt`, `esp32p4` prod and check halves, the probe and bench profiles), clippy `-D warnings` per crate and target, the guards that keep bench and probe code out of prod, `tools/check_image.py` (RAM-only, inside the load window), stack depth per image, the QEMU harness, licences (`tools/check_licences.py`), notices current (`tools/gen_notices.py --check`), and the separate workspaces `boot/`, `c6/`, `sdk/` and `bench/`, and the root member `probe-perf/` (with `perflab`), each through its own `check.sh`. Log to a file, 600 s timeout per call (a cold build takes longer: run it in the background).
- Never `--workspace`: feature unification would switch on lichen-abi/rt for the kernel (see `build.sh`).
- `agent-check` runs `CHECK=./check.sh` from `.claude/agent-wt.conf` and stamps `target/.green-<tree>` when the tree is clean and unchanged; `WARM=target` keeps the cargo caches of a slot. A moved or copied target dir carries old absolute paths: `cargo clean` before a comparison build.
- Image identity: `build.sh` stamps the git sha (`-dirty` when the repository has uncommitted changes, the whole repo since #776); `LICHEN_PIN_BUILD_ID` pins it for byte-identity proofs.
- The gate tests that run inside `./check.sh`: `tools/gate/test_select.py`, `gate_prepush_test`, `gate_legacy_stamp_test`, `gate_hook_e2e_test`, `gate_gitdir_test`, `gate_override_test`, `gate_dirty_test`, `gate_review_test`, `orchestration/tools/test_records.py`, and the guard and bench tool tests (`guard_agent_test`, `guard_onair_test`, `agent_bench_test`, `elf_archive_test`, `badge_*_test`, `v3_load_ram_test.py`, `load_ram_run_test.py`, `serial_log_test.py`). Never call a shell test's helpers in `$(...)`: its repos live in a temp dir and a lost `cd` would hit the real checkout.
- Every test that makes a temp repo unsets `GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR GIT_PREFIX GIT_QUARANTINE_PATH GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT GIT_CONFIG_KEY_*/VALUE_*` first (a hook exports them and `git -C` does not override them, #671); `gate_gitdir_test` runs the suites with `GIT_DIR` on a sacrificial repo and fails when its config, refs or index change.

## Pre-push gates (#666, #776)
- `.claude/agent-wt.conf` has `PREPUSH_BRANCHES=main v3`, `PREPUSH_CHECK=tools/gate/prepush.sh` and `PREPUSH_ALWAYS=1`: the shared hook (`~/.claude/bin/agent-pre-push`) runs the entry on every push to `main` or `v3` (the old `v3` name stays gated while it exists), even when the tree has a whole-tree stamp. The hook reads the conf from the working tree and runs the pushed tree's `prepush.sh`, which hands over to the BASE commit's gate files (`tools/gate/prepush.sh`, `review_check.py`, `select.py`, and `orchestration/tools/orchrec.py`), with only `check.sh` taken from the pushed tree: a push cannot rewrite the rules it is judged by.
- Gates are `docs` and `rust` (`tools/gate/check.sh <docs|rust> [base]`). `v3` and `v2` are aliases that run the full rust gate under the rust stamp (an older base's selector still names them); an unknown gate exits 2. docs = `git --attr-source=<base> diff --check` plus a scan of the added lines of docs files for IPv4, MAC and `.local/.lan/.home/.internal` host names (`select.py scan`; a line carrying `gate-ok` is a deliberate example; a 100 % rename between docs paths adds no line). rust = `./check.sh`, failing closed when it is missing. No gate passes because a directory is absent.
- `tools/gate/select.py` classifies every path in `merge-base..pushed sha`: the net diff (both sides of a rename, deletes included) plus every path of every commit. First match wins: infra (`tools/**`, `.claude/hooks/**`, `.claude/settings*.json`, `.claude/agent-wt.conf`, `orchestration/tools/**`, `.gitignore`, `.gitmodules`, `check.sh`, `build.sh`, `.gitattributes` anywhere, non-markdown files under `.claude/{agents,rules,docs,skills}/`) = every gate; the Rust trees, the root Cargo and toolchain files and the old `v3/` prefix = rust; the deleted legacy trees (`firmware/ host_tests/ sdapps/ shared/ third_party/ meshcore/ esp_hosted/`) = rust; policy (`.claude/agents/*`, `.claude/skills/*`) and docs (`*.md`, `docs/**`, `.claude/{rules,docs}`) = docs; anything else = every gate (fail closed). A doc inside a code tree also adds the docs gate. A missing, zero or invalid base selects every gate.
- A gate that passed on a clean tree leaves a per-gate stamp in the git common dir (`.green-<gate>-<tree>`, docs: `-<commit>-<base12>`); `agent-check` leaves `target/.green-<tree>`, which counts for the rust gate. A dirty tree always runs the gate.
- A commit subject starting with `wip` in the pushed range refuses the push.
- Test overrides `GATE_CMD_<GATE>` work only when `GATE_TEST_ROOT` is an absolute dir holding a `.gate-test-root` marker, contains the repo, and the repo has no remote (#672).
- After the gates, `prepush.sh` compares HEAD and the porcelain status with the state before and refuses the push when they differ (#680). The dirty-tree check uses `git status --porcelain --untracked-files=all --ignore-submodules=none` and a git error counts as not clean (#678).
- Review requirement (#679): `prepush.sh` runs `tools/gate/review_check.py` before the gates. Every commit in the range that touches anything beyond docs needs `(#N)` in its subject and an ok review record `$LICHEN_ORCH_DIR/reviews/N-*.md` whose `range:` (full SHAs, `review.py extend|normalize|also`) covers it by SHA or patch-id; a later commit under an old review needs a delta review. Owner override: `LICHEN_REVIEW_OVERRIDE='<reason>'`, logged to `gate-overrides.log`. Without a valid base only commits not on `origin/main` or `origin/v3` are checked.

## Guards
- `.claude/hooks/guard-badge.sh` (project hook): agents reach the badge only through `tools/agent-bench.sh` or `tools/v3-load-ram.sh` in the main checkout; on-air lines are judged by `tools/onair_guard.sh`, and a missing `onair_guard.sh` refuses what reaches the badge (#776). Tests: `guard_agent_test.sh`, `guard_onair_test.sh`.
