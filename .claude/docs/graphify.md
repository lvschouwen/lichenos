# graphify

- **The Rust graph is the default** (v2 is retired): `graphify-v3/src/graphify-out/graph.json`, a local, AST-only graph of the repository tree (`git archive origin/main`, minus the docs), excluded via `.git/info/exclude`. Always pass `--graph graphify-v3/src/graphify-out/graph.json`.
  - Query with `graphify query "<q>" --graph <g>`. Use `explain "<path>::<symbol>"` and `path "A" "B"` the same way. IDs are path-qualified, e.g. `kernel/src/syscall.rs::dispatch()`. (A graph built before the #776 lift still has `v3/` in its IDs: rebuild it once.)
  - Run a query before grepping for code questions, and put its findings in every agent brief that touches code (agents cannot run graphify).
  - **Refresh after each merge (main only):** extract the new tree into `graphify-v3/src` (`git archive origin/main | tar -x -C graphify-v3/src`, after removing the old copies of the tracked dirs) and run `graphify update graphify-v3/src`.
  - **Full rebuild (new extractor or ID scheme, or after the #776 lift):** `graphify extract graphify-v3/src --code-only --force --cargo`, then `graphify cluster-only graphify-v3/src --no-label`. `--code-only` and `--no-label` keep it local with no LLM. Never plain `extract` or `/graphify .`, which are semantic and cost tokens.
- The v2 graph (`graphify-out/`, of the retired `firmware/` tree) and `graphify-meshcore/` are obsolete once `legacy/v2` is the only home of that code; delete them with the owner's agreement.
