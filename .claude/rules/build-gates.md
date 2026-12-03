---
paths:
  - "tools/**"
  - "firmware/build.sh"
  - "host_tests/**"
---

# Build gates (moved from CLAUDE.md)

- Full check: `BADGE_IDF_PATH=~/esp/esp-idf-v6.1-head ./firmware/build.sh build` = static checks (`tools/static_checks.sh`: shellcheck, cppcheck on changed C/C++ with `tools/cppcheck-baseline.txt`) + host tests (ctest, ASan+UBSan) + C6 image + storage staging + P4 image + layer check (`tools/check_layers.sh`, `tools/layers.conf` + shrink-only `tools/layers-baseline.txt`; the app boundary is its L6 profile via `tools/check_app_boundary.sh`) + licence check + the release build (#401: `firmware/build-release`, last, nested via the private `--nested-from-check` argument (refused outside `release`; `tools/tests/build_plan_test.sh`) so static checks, host tests and the C6 image are not repeated; its checks are the release sdkconfig having the debug-command symbols off and `tools/check_release_image.sh`, which wants `LICHEN-DEBUG-BUILD-MARKER` and `LICHEN-BENCH-OPEN-MARKER` (#488, `CONFIG_LICHEN_BENCH_OPEN`: the dev image's remote bench reach, off in release) absent from the release image and present in the developer image; the release config must have `LICHEN_BENCH_OPEN` off). `BADGE_SKIP_RELEASE=1` (exactly 1, else exit 2) skips the release build and exits 3 so no green stamp is written. It must be green before a commit.
- ccache is on when installed (shared across worktree slots); `build.sh build` writes a gitignored `.clangd` for clangd/LSP.
- The standard gate `tools/check_standard.sh` runs inside `build` after the P4 image (lizard + `-fstack-usage` + P4/C6 image vs slot and per-archive size; fails when lizard is missing, `BADGE_SKIP_STANDARD=1` skips on purpose against `tools/standard-baseline.txt`; limits and ratchet rule in `docs/code-standard.md`). New files and functions past the fail line fail the build; the complexity baseline only shrinks. Archive sizes are per change against the parent: a green build rewrites the `size` lines of the baseline, commit them (never restore); >+8 KB per archive over the merge base with origin/main fails (rebuild and commit the size lines after a rebase), `--size-update` with a reason.
- `BADGE_FRAME_POINTERS=1 ./firmware/build.sh build` (exactly 1, else exit 2; not with `release`, #474): bench image with `CONFIG_ESP_SYSTEM_USE_FRAME_POINTER=y` (`firmware/sdkconfig.frame-pointers.defaults`) in its own `firmware/build-fp` and sdkconfig, so the normal build is not polluted; it runs no layer, size or release gate, writes no baseline, and exits 3 (never stamps green). About +8 % image size: only for a full watchdog backtrace on the bench. `check_release_image.sh config` pins the symbol off in the release sdkconfig.

## Review gate (#679, #686)
- `tools/gate/prepush.sh` runs `tools/gate/review_check.py` before any gate: every code commit in the pushed range (anything the classifier does not call docs; merges by `--remerge-diff`, octopus merges refused) needs an issue in its subject and must be covered by an ok review record in the orchestration state dir (`orchestration/records.md`: the `also:` line, `verified:`/`deferred:#N`, `review.py extend|normalize|also`). A record covers only commits of its own issue and of the issues its reviewer lists with `also:`. Owner override: `LICHEN_REVIEW_OVERRIDE=<reason>`, logged. The gate files (`prepush.sh` itself, `review_check.py`, `select.py`, `orchrec.py`) come from the base commit, so a push cannot rewrite the rules it is judged by.
- Tests: `gate_review_test`, `gate_dirty_test` and `orchestration/tools/test_records.py`, run by `v3/check.sh`.

