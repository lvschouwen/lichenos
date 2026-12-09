# graphify (optional)

- One local, AST-only graph of the repository: `graphify-out/` at the root (gitignored, no tokens). Useful for genuinely complex cross-crate questions; LSP and grep answer the rest.
- Query: `graphify query "<q>"`, `graphify explain "<path>::<symbol>"`, `graphify path "A" "B"`. IDs are path-qualified, e.g. `kernel/src/syscall.rs::dispatch()`.
- Refresh after merges (main only): `graphify update .`. Never plain `extract` or `/graphify .` semantic runs, which cost tokens.
