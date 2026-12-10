# littlefs (vendored)

- Upstream: `littlefs` 0.1.0, https://github.com/littepointR/littlefs-rs, commit `66f0f09` (2026-11-29). A pure-Rust,
  `no_std`, no-heap, `forbid(unsafe_code)` port of littlefs v2 (on-disk 2.0/2.1), no dependencies.
- Licence: BSD-3-Clause (`LICENSE`). Owner-approved for this crate only (#832, 2026-12-10); `tools/check_licences.py`
  names the crate and version, and `THIRD_PARTY_NOTICES.txt` carries the text. Why vendored: the crate is GitHub-only
  (not on crates.io) and young, so the source is reviewed once and pinned in the tree.
- Imported: `src/`, `build.rs`, `Cargo.toml`, `LICENSE`, `README.md`, `DESIGN.md`, `examples/` (the `exclude` set of
  upstream's manifest, plus `tests/`, left out). The first commit is byte-identical to upstream for these files.
- Review at import: `build.rs` only sets a `cfg` for thumbv6m; no `unsafe`, no `extern`, no I/O outside the `Storage`
  trait. The code is partly AI-assisted (upstream `DESIGN.md`); the gate is our own power-loss suite (#835) and the
  upstream C format oracle (`tools/lfs-oracle/`), not trust in the author.
- Not rustfmt-formatted by us (`rustfmt.toml`): upstream formatting is kept so a re-import diffs cleanly.

## Local changes

None yet (pristine import).
