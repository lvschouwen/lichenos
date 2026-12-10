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

## Local changes (the only edits to upstream files; everything else is byte-identical to 66f0f09)

1. `src/bd.rs`: `Media::inner` is a `Held` (borrowed `&mut S` as before, or owned `S`); `load`/`refill` call sites
   reborrow `&mut *dev.inner`; `Media::owned`.
2. `src/fs.rs`: `Fs::new_owned`; the borrowed constructor wraps in `Held::Borrowed`.
3. `src/api.rs`: `mod volume; pub use volume::{FileId, Volume}`; `unmount`/`shrink` use `Held::into_borrowed`.
4. `src/lib.rs`: re-exports `FileId`, `Volume`.
5. `src/api/volume.rs` (new): `Volume`, an owned volume with a handle table, so a backend can hold the device, the
   mount and its open files in one value. It calls exactly the engine functions `Filesystem` calls.
6. `Cargo.toml`: the `[profile.*]` sections (ignored outside a workspace root, a warning per build) are dropped.
   An empty `[workspace]` table is added (own workspace root; the repository workspace also excludes the path).
   `rustfmt.toml` and this file are additions.

Upstream's own suite (`tests/`, in-source tests, doc tests: 174 passed, 0 failed) runs identically on the pristine and
the patched source (checked in a scratch clone with the patched `src/` copied over `66f0f09`).

## Mount and recovery (what writes when)

`Volume::mount` (`mount_fresh`) only reads (`scan_volume`, `alloc_ckpoint`). Recovery of an interrupted update
(`force_consistency`: superblock repair, deorphan, move repair) runs lazily on the first operation that can write:
`open` with WRITE/CREATE/TRUNC, `mkdir`, `remove`, `rename`. `stat`, `read_dir`, read-only `open`, `read`, `seek`,
`used_blocks` and `info` never call it.
