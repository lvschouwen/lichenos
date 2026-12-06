# graphify

- **The v3 graph is the default** (v2 is retired): `graphify-v3/src/graphify-out/graph.json`, a local, AST-only graph of `git archive origin/v3 v3`, excluded via `.git/info/exclude`. Always pass `--graph graphify-v3/src/graphify-out/graph.json`.
  - Query with `graphify query "<q>" --graph <g>`. Use `explain "<path>::<symbol>"` and `path "A" "B"` the same way. IDs are path-qualified, e.g. `v3/kernel/src/syscall.rs::dispatch()`.
  - Run a query before grepping for code questions, and put its findings in every agent brief that touches code (agents cannot run graphify).
  - **Refresh after each v3 merge (main only):** `rm -r graphify-v3/src/v3 && git archive origin/v3 v3 | tar -x -C graphify-v3/src && graphify update graphify-v3/src`.
  - **Full rebuild (new extractor or ID scheme):** `graphify extract graphify-v3/src --code-only --force --cargo`, then `graphify cluster-only graphify-v3/src --no-label`. `--code-only` and `--no-label` keep it local with no LLM. Never plain `extract` or `/graphify .`, which are semantic and cost tokens.
- v2 graph (retired line, reference only): `graphify-out/graph.json` of `firmware/`, refreshed with `graphify update` with no path.
- MeshCore upstream graph: `graphify-meshcore/graphify-out/graph.json` (`--graph`, excluded via `.git/info/exclude`; `meshcore/` is a submodule, never write in it).
