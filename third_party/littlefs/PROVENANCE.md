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
   mount and its open files in one value. It calls the engine functions `Filesystem` calls, in the same order
   (`open` follows `Filesystem::open`'s large-cache branch); its directory cursor is a local `Slot`, not a table entry.
6. In-place construction (#840 wiring): `Fs::init_owned_at`, `Cache::init_at` and `Volume::init` build a volume field by
   field in a caller's static (no by-value copy on a 4 KiB-class stack), `Volume::new/remount/storage_mut`, `Fs::reset`.
   Each in-place initialiser has a compile-time guard that names every field of its type, so a new upstream field
   fails the build until it is initialised too (`init_owned_at_names_every_field` and its two siblings).
   These are the only `unsafe` in the crate, each with a SAFETY comment: `forbid(unsafe_code)` became `deny` (lib.rs and
   `[lints.rust]`) so those items can `#[allow]` it.
7. `Cargo.toml`: the `[profile.*]` sections (ignored outside a workspace root, a warning per build) are dropped.
   An empty `[workspace]` table is added (own workspace root; the repository workspace also excludes the path).
   `rustfmt.toml` and this file are additions.
8. The copy behind a write in steps (#968): `finish_data`'s copy loop is `copy_suffix` with an end, unchanged otherwise;
   `file_rest` says how much is left and `file_settle` copies a part of it, keeping the place in the `FileCheckpoint` that
   upstream keeps after a copy that failed. `file_abandon` releases a handle as a close of an erred one does.
   `Volume::rest/settle/abandon/sync_device` hand them out. A caller that uses none of these gets the old behaviour.
9. `Volume::close` answers the error that lost data of a file (the first one since its last good sync, #968).
   Upstream's `File::close` answers `Ok` there and leaves the file as its last sync left it; so do we, but we say so.
10. The blocks in use, one directory pair at a time (#981): `src/count.rs` (new) takes a file's block count from its size, so
   it reads the directories only, where `fs_size` reads a pointer in every block. `BlockCount` and
   `Volume::count_start/count_step` hand it out. `Fs::counting` holds the blocks the allocator has handed out
   (`Volume::blocks_taken`) and the pair to count next; `src/dir.rs` and `src/ops.rs` move that place along
   (`Counting::follow`) where a pair is dropped or replaced. `Volume::held_blocks` is what only open files hold, `Volume::blocks_of` what a size takes,
   `Volume::visit_blocks` LittleFS's own walk (for tests), `Volume::emptied` how much an open with `TRUNC` threw away;
   `previous_tag` and the fields of `OpenEntry` are `pub(crate)`.
11. `src/file.rs` (`create_file_entry`): making a file on a full volume answers `NoSpace` where the name fits a directory
   pair (always, with 4 KiB blocks). Upstream says `NameTooLong` for both.
12. A listing goes on where it stopped (#983): `Volume::read_dir` keeps the directory cursor in a `DirPlace` of the caller.
   It holds while `Fs::changes` stands, which every remount, every commit to a directory pair (`write_changes`, before
   anything else) and the re-read after a failed change (`force_consistency`) raise; otherwise the walk starts at the directory's first pair, as it always did.
13. The search for free blocks in steps (#982): `src/search.rs` (new) is the allocator's walk with its place and its map kept
   in `Fs::search` (one more `Lookahead` buffer in memory, none on the stack), `Volume::search_step` and `Volume::free_map`
   drive it, `Volume::unwritten` says whether an open file still has something to write. In `src/fs.rs`
   `refill_allocation` takes the next free run or word out of that map where upstream's `scan_scratch_bitmap` built one on
   the stack for each refill and kept the first part of it; that function and its packed encoding are gone. A geometry
   whose cache holds the whole map takes upstream's way as before. What is in use is found as `BlockView::inventory` and
   `visit_open_files` find it: a change there belongs in `search.rs` too. `bd::Media::reads` counts the reads of a step.
   `alloc_ckpoint`, `alloc_with_survivor` and the way back in `dir_alloc` tell `Search` which blocks an operation holds that
   nothing refers to yet, so a search inside the operation can look at the whole volume again and does not find them free.

Upstream's own suite (`tests/`, in-source tests, doc tests: 174 passed, 0 failed) runs identically on the pristine and
the patched source (checked in a scratch clone with the patched `src/` copied over `66f0f09`).

## Mount and recovery (what writes when)

`Volume::mount` (`mount_fresh`) only reads (`scan_volume`, `alloc_ckpoint`). Recovery of an interrupted update
(`force_consistency`: superblock repair, deorphan, move repair) runs lazily. Every call site, by function:

- `force_consistency` in `mkdir`, `change_entry` (remove, rename), `set_attr`, `gc`, `grow`, `mkconsistent`, and in
  `Volume::open` for a mode that can write (WRITE, CREATE, TRUNC).
- `resume_interrupted` in `file_flush`, `file_write`, `file_truncate`, `file_sync`: only a handle that writes.

`stat`, `read_dir`, a read-only `open`, `read`, `seek`, `used_blocks`, `info` and `Volume::sync` with no written file
reach none of them. Shown by `fs/src/robust/lfs_mount.rs`: zero sector writes and identical bytes, through the service
facade and through the backend's own `stat`, `readdir` and `free_space`, on blank, foreign, damaged and torn volumes;
and a torn volume exists whose first `mkdir` writes more than the same `mkdir` on its untorn volumes (the lazy fixup).

## Dependency acceptance (docs/v3-engineering-policy.md)

- Licence: BSD-3-Clause, owner decision #832 (2026-12-10), this crate and version only (`tools/check_licences.py`).
  The text ships in `THIRD_PARTY_NOTICES.txt` (BSD-3 clause 2, binary redistribution); `NOTICE` carries only the
  Apache-2.0 s.4 attributions of derived code and needs no entry: nothing here is derived from our own tree.
- Platform fit: `no_std`, no heap, `forbid(unsafe_code)`, no dependencies, no OS assumption; touches no hardware (the
  block device is ours). Builds for `riscv32imac` (fs-svc, esp32p4 prod, measured on #840).
- Cost and quality: measured on #840 (text, bss, stack). Young (5 commits, one maintainer, AI-assisted); reviewed at
  import, vendored and pinned, and gated by our power-loss suite (#835), the never-writes tests and the upstream C
  format oracle, not by trust. Upstream's own 174 tests pass.
- Build: pinned by vendoring at one commit; `Cargo.lock` carries it.
- Untrusted data: it parses the card. Our tests: damaged-sector sweeps, torn images, read faults and bit flips
  (#835), the C oracle. Not done: a fuzz target (open item).
- Placement: behind the `Backend` trait; the engine type never leaves `fs/src/lfs.rs`.
