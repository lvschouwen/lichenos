//! Path resolution and filesystem-level operations.

use crate::bd;
use crate::blocks::{BlockView, BlockVisitor};
use crate::dir::{Attr, Bit, MDir, Matcher, Reach, ReadDir, RecordKey, Reference, Src, StructureKind, Tortoise};
use crate::fs::Fs;
use crate::tag::*;
use crate::{DiskVersion, Error, FsInfo, Info, Result, Storage};

#[inline]
fn skip_slashes(mut path: &[u8]) -> &[u8] {
    while let [b'/', rest @ ..] = path { path = rest; }
    path
}

#[inline]
fn name_len(p: &[u8]) -> usize {
    p.iter().position(|&c| c == b'/').unwrap_or(p.len())
}

/// Skip leading separators and leave the cursor immediately after the name.
#[inline(never)]
fn component<'a>(path: &mut &'a [u8]) -> &'a [u8] {
    let name = skip_slashes(path);
    let (first, rest) = name.split_at_checked(name_len(name)).unwrap_or((name, &[]));
    *path = rest;
    first
}

/// Find a later parent that cancels the current component. A complete scan
/// bounds subsequent searches by the greatest ascent in the remaining path.
#[inline]
fn cancelled_suffix<'a>(mut suffix: &'a [u8], max_ascent: &mut usize) -> Option<&'a [u8]> {
    let mut depth = 1usize;
    // Distance back up from the deepest component seen during this scan.
    let mut ascent = 0usize;
    let mut highest_ascent = 0usize;
    while depth <= *max_ascent {
        match component(&mut suffix) {
            b"" => { *max_ascent = highest_ascent; break; }
            b"." => {}
            b".." => {
                depth -= 1;
                ascent += 1;
                highest_ascent = highest_ascent.max(ascent);
                if depth == 0 { return Some(suffix); }
            }
            _ => {
                depth += 1;
                ascent = ascent.saturating_sub(1);
            }
        }
    }
    None
}

enum Repair { Superblock, MoveSource }

/// Both paths keep the source parent alive until its deletion is durable.
/// A replacement directory is unlinked after its parent commit succeeds.
struct EntryEdit {
    source: MDir,
    victim: MDir,
}

/// A completed namespace edit or the deletion tag still to commit.
/// The deletion type leaves the low values available for `Reach`.
#[derive(PartialEq, Eq)]
#[repr(transparent)]
struct EntryAction(Tag);

impl EntryAction {
    const LOCAL: Self = Self(Tag(Reach::Local as u32));
    const THREAD: Self = Self(Tag(Reach::Thread as u32));
    const ORPHANS: Self = Self(Tag(Reach::Orphans as u32));

    fn complete(reach: Reach) -> Self {
        match reach {
            Reach::Local => Self::LOCAL,
            Reach::Thread => Self::THREAD,
            Reach::Orphans => Self::ORPHANS,
        }
    }

    fn delete(entry: u32) -> Self { Self(Tag::new(DELETE, entry, 0)) }
}

impl<'s, S: Storage, const N: usize> Fs<'s, S, N> {
    /// Validate the unresolved suffix before creating a directory entry.
    pub fn new_name<'a>(&self, path: &'a [u8], directory: bool) -> Result<&'a [u8]> {
        let mut suffix = path;
        let name = component(&mut suffix);
        if !suffix.is_empty() {
            if !skip_slashes(suffix).is_empty() { return Err(Error::NoEntry); }
            if !directory { return Err(Error::NotDir); }
        }
        if name.len() > usize::from(self.name_max) { return Err(Error::NameTooLong); }
        Ok(name)
    }

    /// Resolve `*path` to the entry's name tag (`id 0x3ff` for root).
    /// `*path` points to the suffix starting at the last examined component,
    /// including its leading separators. On `NoEntry`, `dir` holds the pair
    /// for the missing name and `id_out` is its insertion id.
    pub fn find_with_id(&mut self, dir: &mut MDir, path: &mut &[u8], id_out: &mut u16, updating: bool) -> Result<Tag> {
        self.resolve(dir, path, id_out, None, updating)
    }

    /// A move may resolve its destination through any ancestor except the
    /// directory being moved. Compare physical entries after lexical `..`
    /// cancellation so aliases and shared name prefixes are handled naturally.
    fn resolve(
        &mut self, dir: &mut MDir, path: &mut &[u8], id_out: &mut u16,
        excluded: Option<(&ReadDir, Tag)>, updating: bool,
    ) -> Result<Tag> {
        let mut name = *path;
        let mut max_ascent = usize::MAX;
        let mut tag = Tag::ROOT_DIR;
        if name.is_empty() {
            return Err(Error::Invalid);
        }
        loop {
            let mut after = name;
            let comp = component(&mut after);
            if comp.is_empty() { return Ok(tag); }
            if comp == b"." {
                name = after;
                continue;
            }
            if comp == b".." {
                return Err(Error::Invalid);
            }
            if let Some(tail) = cancelled_suffix(after, &mut max_ascent) {
                name = tail;
                continue;
            }
            *path = name;
            if let Some((parent, entry)) = excluded {
                if tag == entry && pair_eq(&dir.pair, &parent.pair) { return Err(Error::Invalid); }
            }
            self.directory_pair(&dir.cursor, tag, &mut dir.tail)?;
            loop {
                let candidate = self.lookup_pair(dir, Matcher::Name(&comp), updating)?;
                let position = candidate.id() as u16;
                *id_out = position.min(dir.count);
                if candidate.is_valid() {
                    tag = candidate;
                    break;
                }
                if position < dir.count || !dir.split { return Err(Error::NoEntry); }
            }
            if after.is_empty() { return Ok(tag); }
            if tag.type3() != DIR { return Err(Error::NotDir); }
            name = after;
        }
    }

    pub fn find(&mut self, dir: &mut MDir, path: &mut &[u8]) -> Result<Tag> {
        self.find_with_id(dir, path, &mut 0, false)
    }

    /// Resolve the root sentinel or the child pair stored in a directory entry.
    /// Path traversal can use the cursor's tail as the destination.
    #[inline(never)]
    pub fn directory_pair(&mut self, parent: &ReadDir, tag: Tag, out: &mut [u32; 2]) -> Result<()> {
        if tag.id() == 0x3ff && tag.type1() == NAME {
            *out = self.root;
            return Ok(());
        }
        if self.entry_structure(parent, tag.id(), out)? != StructureKind::Directory {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub fn get_info(&mut self, dir: &ReadDir, id: u32, info: &mut Info) -> Result<()> {
        if id == 0x3ff {
            info.set_root();
            return Ok(());
        }
        let name = bd::head_mut(&mut info.name, self.name_max.into());
        let tag = self.get(dir, RecordKey::name(id), name)?;
        info.size = self.entry_size(dir, id, tag.size())?;
        info.len = tag.size() as crate::NameLength;
        info.regular = tag.type3() != DIR;
        Ok(())
    }

    pub fn entry_size(&mut self, dir: &ReadDir, entry: u32, name_len: u32) -> Result<u32> {
        if name_len > self.name_max.into() { return Err(Error::Corrupt); }
        let mut w = [0; 2];
        Ok(match self.entry_structure(dir, entry, &mut w)? {
            StructureKind::Inline | StructureKind::Ctz => w[1],
            _ => 0,
        })
    }

    pub(crate) fn superblock(&self) -> [[u8; 4]; 6] {
        [
            (S::DISK_VERSION as u32).to_le_bytes(),
            S::BLOCK_SIZE.to_le_bytes(),
            self.dev.block_count.to_le_bytes(),
            u32::from(self.name_max).to_le_bytes(),
            self.file_max.to_le_bytes(),
            u32::from(self.attr_max).to_le_bytes(),
        ]
    }

    pub fn format(&mut self) -> Result<()> {
        if self.dev.block_count == 0 {
            return Err(Error::Invalid);
        }
        self.la.start = 0;
        self.la.size = Self::LOOKAHEAD_BITS.min(self.dev.block_count);
        self.la.next = 0;
        self.alloc_ckpoint();
        let mut root = MDir::NULL;
        self.dir_alloc(&mut root)?;
        let sb = self.superblock();
        self.commit(
            &mut root,
            &[
                Attr::tag(Tag::new(CREATE, 0, 0)),
                Attr::mem(Tag::new(SUPERBLOCK, 0, 8), b"littlefs"),
                Attr::mem(Tag::new(INLINESTRUCT, 0, 24), sb.as_flattened()),
            ],
        )?;
        // force a compaction so older littlefs versions on disk cannot mount
        root.erased = false;
        self.commit(&mut root, &[])?;
        self.fetch(&mut root, [0, 1])
    }

    #[cfg(test)]
    pub fn mount(&mut self) -> Result<()> { self.mount_inner::<false>() }

    /// Open a newly initialized state whose lookahead window is already empty.
    pub fn mount_fresh(&mut self) -> Result<()> {
        debug_assert_eq!((self.la.size, self.la.next), (0, 0));
        debug_assert!(self.gdelta.is_zero());
        self.mount_inner::<true>()
    }

    fn mount_inner<const FRESH: bool>(&mut self) -> Result<()> {
        self.scan_volume(false)?;
        if !FRESH {
            self.gdelta = GState::ZERO;
        }
        if Self::WRITABLE {
            if FRESH {
                self.alloc_ckpoint();
            } else {
                self.alloc_drop();
            }
        }
        Ok(())
    }

    fn read_superblock(&mut self, dir: &ReadDir, words: &mut [[u8; 4]; 6]) -> Result<()> {
        let bytes = words.as_flattened_mut();
        let tag = self.get(dir, RecordKey::exact(Tag::new(INLINESTRUCT, 0, 0)), bytes)?;
        if tag.size() != bytes.len() as u32 { return Err(Error::Corrupt); }
        Ok(())
    }

    /// A fresh mount validates or discovers its geometry. After an interrupted
    /// edit, retain the mounted bounds until a grow or shrink succeeds.
    fn scan_volume(&mut self, updating: bool) -> Result<()> {
        // A provisional mount must confirm its geometry while readers are
        // still using it. After a failed resize keep the mounted bounds.
        let expected_count = if !updating || self.partial_mount() { self.dev.block_count } else { 0 };
        // Validate the same sequence of limits on mount and on retry. Older
        // superblocks can permit larger entries than the mounted root.
        let mut limits = [S::NAME_MAX, S::FILE_MAX, S::ATTR_MAX];
        let mut root = [NULL; 2];
        let mut state = GState::ZERO;
        let mut dir = MDir::thread_start();
        let mut tortoise = Tortoise::new();
        while !pair_null(dir.tail) {
            tortoise.step(&dir)?;
            let tag = self.lookup_pair(&mut dir, Matcher::Superblock, updating)?;
            if !tag.is_valid() && (tag.id() as u16) < dir.count { return Err(Error::NoEntry); }
            if tag.is_valid() && !tag.is_delete() {
                root = dir.pair;
                let mut sb = [[0; 4]; 6];
                self.read_superblock(&dir, &mut sb)?;
                let version = u32::from_le_bytes(sb[0]);
                let target = S::DISK_VERSION as u32;
                if !(DiskVersion::V2_0 as u32..=target).contains(&version) {
                    return Err(Error::Invalid);
                }
                state.set_superblock(version < target);
                for (limit, bytes) in limits.iter_mut().zip(&sb[3..]) {
                    let value = u32::from_le_bytes(*bytes);
                    if value > *limit { return Err(Error::Invalid); }
                    // A zero limit inherits the current configuration.
                    if value != 0 { *limit = value; }
                }
                let count = u32::from_le_bytes(sb[2]);
                if count < 2 || (expected_count != 0 && expected_count != count) {
                    return Err(Error::Invalid);
                }
                if !updating { self.dev.block_count = count; }
                if u32::from_le_bytes(sb[1]) != S::BLOCK_SIZE {
                    return Err(Error::Invalid);
                }
            }
            self.combine_state(&dir, crate::dir::StateTarget::Accumulate(&mut state))?;
        }
        // Any root selected above came from a non-null thread link.
        if root[0] == NULL {
            return Err(Error::Corrupt);
        }
        state.tag = Tag(state.tag.raw().wrapping_add(!state.tag.is_valid() as u32));
        // A failed recovery can leave readers using the previous mount.
        self.root = root;
        let [name, file, attr] = limits;
        self.name_max = name as crate::NameLength;
        self.file_max = file;
        self.attr_max = attr as u16;
        self.gstate = state;
        self.gdisk = state;
        Ok(())
    }

    /// Resume an interrupted namespace update before a file can allocate or
    /// publish blocks reached through a partially linked replacement pair.
    pub fn resume_interrupted(&mut self) -> Result<()> {
        if self.interrupted() { return self.force_consistency(); }
        // All surviving open data is registered before another operation.
        self.alloc_ckpoint();
        Ok(())
    }

    pub fn fs_stat(&mut self) -> Result<FsInfo> {
        let disk_version = if !self.gstate.needs_superblock() {
            S::DISK_VERSION as u32
        } else {
            let mut dir = MDir::NULL;
            let r = self.root;
            self.fetch(&mut dir, r)?;
            let mut sb = [[0; 4]; 6];
            self.read_superblock(&dir, &mut sb)?;
            u32::from_le_bytes(sb[0])
        };
        Ok(FsInfo {
            disk_version,
            block_size: S::BLOCK_SIZE,
            block_count: self.dev.block_count,
            name_max: self.name_max.into(),
            file_max: self.file_max,
            attr_max: self.attr_max.into(),
        })
    }

    pub fn fs_size(&mut self) -> Result<u32> {
        struct CountBlocks(u32);

        impl BlockVisitor for CountBlocks {
            fn visit(&mut self, _: u32) -> Result<()> {
                self.0 = self.0.checked_add(1).ok_or(Error::Corrupt)?;
                Ok(())
            }
        }

        let mut count = CountBlocks(0);
        self.traverse_blocks(&mut count, false)?;
        Ok(count.0)
    }

    // ---- consistency ---------------------------------------------------------

    /// The pair the directory entry referencing `pair` points to, if any
    /// entry does (it differs from `pair` for a half-orphan). Separate so the
    /// parent mdir is not kept in `deorphan`'s frame across its commits.
    #[inline(never)]
    pub fn parent_pair(&mut self, pair: &[u32; 2], out: &mut [u32; 2]) -> Result<Bit> {
        let mut parent = MDir::NULL;
        let Some(tag) = self.find_reference(pair, &mut parent, Reference::Parent)? else {
            return Ok(Bit::No);
        };
        self.directory_pair(&parent, tag.get(), out)?;
        Ok(Bit::Yes)
    }

    pub fn deorphan(&mut self, powerloss: bool) -> Result<()> {
        if !self.gstate.has_orphans() {
            return Ok(());
        }
        let mut remove_unowned = false;
        loop {
            let mut pdir = MDir::thread_start();
            pdir.split = true;
            let mut dir = MDir::NULL;
            let mut more = Bit::No;
            while !pair_null(pdir.tail) {
                let t = pdir.tail;
                self.fetch_view(&mut dir, t, true)?;
                if !pdir.split {
                    let mut pair = [0; 2];
                    let parent = self.parent_pair(&pdir.tail, &mut pair)?;
                    let (deletion, split) = if !remove_unowned && parent.is() && !pair_sync(pair, pdir.tail) {
                        // Replace the stale tail with the pair named by its parent.
                        (self.take_move_deletion(pdir.pair), false)
                    } else if remove_unowned && !parent.is() {
                        // No parent owns this pair. Splice its successor into the thread.
                        self.steal_gstate(&dir)?;
                        pair = dir.tail;
                        (Tag::NO_MOVE_DELETE, dir.split)
                    } else {
                        pdir = dir;
                        continue;
                    };
                    let attrs = [Attr::tag(deletion),
                                 Attr::new(Tag::new(TAIL + split as u32, 0x3ff, 8), Src::Pair(pair))];
                    if self.orphaning_commit(&mut pdir, &attrs)? == Reach::Orphans { more = Bit::Yes; }
                    self.counting.follow(t, pair);
                    continue;
                }
                pdir = dir;
            }
            // A live operation may still publish its new directory. Only a
            // recovery walk removes unowned pairs after all links are repaired.
            if !more.is() && (remove_unowned || !powerloss) { break; }
            remove_unowned = !more.is();
        }
        let n = self.gstate.orphans() as i32;
        self.prep_orphans(-n);
        Ok(())
    }

    /// Commit a repair before the caller performs any resulting orphan walk.
    /// The directory and serialized superblock leave the stack on return.
    #[inline(never)]
    fn repair_record(&mut self, repair: Repair) -> Result<Reach> {
        let mut dir = MDir::NULL;
        let pair = match repair {
            Repair::Superblock => self.root,
            Repair::MoveSource => self.gdisk.pair,
        };
        // A repair publishes a replacement commit against this directory.
        self.fetch_view(&mut dir, pair, true)?;
        let words;
        let change = match repair {
            Repair::Superblock => {
                words = self.superblock();
                Attr::mem(Tag::new(INLINESTRUCT, 0, 24), words.as_flattened())
            }
            Repair::MoveSource => {
                let source = self.gdisk.tag.id();
                self.gstate.clear_move();
                Attr::tag(Tag::new(DELETE, source, 0))
            }
        };
        self.orphaning_commit(&mut dir, &[change])
    }

    /// Finish interrupted work before a modification.
    ///
    /// Unlike C, orphans are repaired before the pending move is resolved: the
    /// move's source pair can be the off-thread replacement of a half-orphan,
    /// and a delete committed there does not clear the move in the gstate the
    /// next mount sees, so an interrupted recovery would replay the move and
    /// delete the following entry.
    #[inline(never)]
    pub fn force_consistency(&mut self) -> Result<()> {
        if self.interrupted() {
            // LOCAL: the root and the pending move come from the card again, and this may write nothing.
            self.changed();
            self.rcache.drop();
            self.forget_parent();
            // Preserve the active allocation window while the superblock
            // search uses its start word to mix CRCs into a mount seed.
            let start = self.la.start;
            let result = self.scan_volume(true);
            self.la.start = start;
            result?;
            self.gdelta = GState::ZERO;
        }
        if self.gstate.needs_superblock() {
            if self.repair_record(Repair::Superblock)? == Reach::Orphans {
                self.deorphan(false).inspect_err(|_| self.mark_interrupted())?;
            }
            self.gstate.set_superblock(false);
        }
        self.recover_namespace().inspect_err(|_| self.mark_interrupted())?;
        self.clear_interrupted();
        self.alloc_ckpoint();
        Ok(())
    }

    fn recover_namespace(&mut self) -> Result<()> {
        self.deorphan(true)?;
        if self.gdisk.has_move() && self.repair_record(Repair::MoveSource)? == Reach::Orphans {
            self.deorphan(false)?;
        }
        Ok(())
    }

    /// Recover, then persist any pending gstate change. The gstate is XORed
    /// over the whole thread, so when the root has no room any other pair
    /// may carry it (C gives up with NoSpace).
    pub fn mkconsistent(&mut self) -> Result<()> {
        self.force_consistency()?;
        if self.pending_delta(false).is_zero() {
            return Ok(());
        }
        let mut m = MDir::NULL;
        let r = self.root;
        self.fetch_view(&mut m, r, true)?;
        let mut tortoise = Tortoise::new();
        loop {
            let tail = m.tail;
            match self.commit(&mut m, &[]) {
                Err(Error::NoSpace) if !pair_null(tail) => {
                    tortoise.step(&m)?;
                    self.fetch_view(&mut m, tail, true)?;
                }
                r => return r,
            }
        }
    }

    pub fn gc(&mut self) -> Result<()> {
        self.force_consistency()?;
        if S::COMPACT_THRESH < S::BLOCK_SIZE - S::PROG_SIZE {
            let mut m = MDir::thread_start();
            while !pair_null(m.tail) {
                self.fetch_tail(&mut m, true)?;
                let thresh = if S::COMPACT_THRESH == 0 { S::BLOCK_SIZE - S::BLOCK_SIZE / 8 } else { S::COMPACT_THRESH };
                if !m.erased || m.off > thresh {
                    m.erased = false;
                    self.commit(&mut m, &[])?;
                }
            }
        }
        if self.la.size < Self::LOOKAHEAD_BITS.min(self.dev.block_count) {
            self.alloc_scan()?;
        }
        Ok(())
    }

    pub fn grow(&mut self, count: u32) -> Result<()> {
        if count == self.dev.block_count {
            return Ok(());
        }
        if count < self.dev.block_count {
            return Err(Error::Invalid);
        }
        // Keep allocations inside the old volume until the geometry commit
        // succeeds. A failed attempt can be retried on this mount.
        self.force_consistency()?;
        self.write_block_count(count)?;
        // A mount can still carry a seed for the original geometry.
        self.normalize_alloc_start();
        self.dev.block_count = count;
        self.alloc_drop();
        Ok(())
    }

    pub fn shrink(&mut self, count: u32) -> Result<()> {
        if count < 2 || count > self.dev.block_count {
            return Err(Error::Invalid);
        }
        if count == self.dev.block_count {
            return Ok(());
        }
        self.mkconsistent()?;
        self.traverse_blocks(&mut |block| {
            if block < count { Ok(()) } else { Err(Error::NotEmpty) }
        }, true)?;
        // Any allocation during the superblock commit must use the retained
        // prefix. Lookahead bit positions depended on the old block count.
        self.dev.block_count = count;
        self.la.start = 0;
        self.alloc_drop();
        self.write_block_count(count)
    }

    fn write_block_count(&mut self, count: u32) -> Result<()> {
        let mut root = MDir::NULL;
        let r = self.root;
        self.fetch_view(&mut root, r, true)?;
        let mut sb = [[0; 4]; 6];
        self.read_superblock(&root, &mut sb)?;
        sb[2] = count.to_le_bytes();
        let bytes = sb.as_flattened();
        self.commit(&mut root, &[Attr::mem(Tag::new(INLINESTRUCT, 0, bytes.len() as u32), bytes)])
    }

    // ---- namespace -------------------------------------------------------------

    #[inline(never)]
    pub fn mkdir(&mut self, path: &[u8]) -> Result<()> {
        self.force_consistency()?;
        let mut cwd = MDir::NULL;
        let mut id = 0u16;
        let mut name = path;
        let name = match self.find_with_id(&mut cwd, &mut name, &mut id, true) {
            Err(Error::NoEntry) => self.new_name(name, true)?,
            Err(e) => return Err(e),
            Ok(_) => return Err(Error::Exists),
        };
        let mut pred = cwd;
        while pred.split {
            self.fetch_tail(&mut pred, true)?;
        }
        let mut dp = [0; 2];
        self.create_child_pair(pred.tail, &mut dp)?;
        let link = !cwd.split;
        if !link {
            // link the new pair at the end of the thread first (desync)
            self.prep_orphans(1);
            let reach = self.commit_reach(&mut pred, &[Attr::new(Tag::new(SOFTTAIL, 0x3ff, 8), Src::Pair(dp))])?;
            if reach != Reach::Local {
                // A relocation may have changed the parent or split its log.
                match self.find_with_id(&mut cwd, &mut { path }, &mut id, true) {
                    Err(Error::NoEntry) => {}
                    result => {
                        self.mark_interrupted();
                        return Err(result.err().unwrap_or(Error::Exists));
                    }
                }
            }
            self.prep_orphans(-1);
        }
        let id = id as u32;
        self.commit(
            &mut cwd,
            &[
                Attr::tag(Tag::new(CREATE, id, 0)),
                Attr::mem(Tag::new(DIR, id, name.len() as u32), name),
                Attr::new(Tag::new(DIRSTRUCT, id, 8), Src::Pair(dp)),
                Attr::when(link, Tag::new(SOFTTAIL, 0x3ff, 8), Src::Pair(dp)),
            ],
        )
    }

    /// Register an empty directory for removal when its parent commits.
    fn prepare_unlink(&mut self, cwd: &MDir, tag: Tag, dir: &mut MDir) -> Result<()> {
        self.directory_pair(cwd, tag, &mut dir.tail)?;
        self.fetch_tail(dir, true)?;
        if dir.count > 0 || dir.split {
            return Err(Error::NotEmpty);
        }
        self.prep_orphans(1);
        Ok(())
    }

    #[inline(never)]
    fn finish_namespace(&mut self, dir: &MDir, reach: Reach) -> Result<()> {
        if reach != Reach::Local {
            // A thread update can relocate both the victim and the move
            // source. Resolve their durable references just as after a mount.
            return self.recover_namespace();
        }
        if dir.off == 0 {
            return Ok(());
        }
        self.prep_orphans(-1);
        let mut cwd = MDir::NULL;
        if !self.find_reference(&dir.pair, &mut cwd, Reference::Predecessor)?.is_some() {
            return Err(Error::NoEntry);
        }
        self.dir_drop(&mut cwd, dir)
    }

    // Reserve the deletion record after the destination's commit has returned.
    #[inline(always)]
    fn commit_source_deletion(&mut self, parent: &mut MDir, tag: Tag) -> Result<Reach> {
        self.orphaning_commit(parent, &[Attr::tag(tag)])
    }

    pub fn change_entry(&mut self, old: &[u8], destination: Option<&[u8]>) -> Result<()> {
        self.force_consistency()?;
        let mut edit = EntryEdit { source: MDir::NULL, victim: MDir::NULL };
        let reach = match self.prepare_change(&mut edit, old, destination)? {
            EntryAction::LOCAL => Reach::Local,
            EntryAction::THREAD => Reach::Thread,
            EntryAction::ORPHANS => Reach::Orphans,
            EntryAction(tag) => self.commit_source_deletion(&mut edit.source, tag)?,
        };
        self.finish_namespace(&edit.victim, reach).inspect_err(|_| self.mark_interrupted())
    }

    /// Install the destination first. Release its scratch space before the
    /// source commit, which can itself require compaction or relocation.
    #[inline(never)]
    fn prepare_change(&mut self, edit: &mut EntryEdit, old: &[u8], destination: Option<&[u8]>) -> Result<EntryAction> {
        let oldcwd = &mut edit.source;
        let oldtag = self.find_with_id(oldcwd, &mut { old }, &mut 0, true)?;
        if oldtag.id() == 0x3ff {
            return Err(Error::Invalid);
        }
        let kind = oldtag.type3();
        let Some(new) = destination else {
            if kind == DIR {
                self.prepare_unlink(oldcwd, oldtag, &mut edit.victim)?;
            }
            return Ok(EntryAction::delete(oldtag.id()));
        };
        let mut newcwd = MDir::NULL;
        let mut newid = 0u16;
        let mut newname = new;
        let directory = kind == DIR;
        let source = directory.then_some((&oldcwd.cursor, oldtag));
        let found = self.resolve(&mut newcwd, &mut newname, &mut newid, source, true);
        let samepair = pair_eq(&oldcwd.pair, &newcwd.pair);
        let oldid = oldtag.id();
        let (replace, newname) = match found {
            Ok(tag) => {
                if tag.id() == 0x3ff { return Err(Error::Invalid); }
                let new_kind = tag.type3();
                if new_kind != kind {
                    return Err(if new_kind == DIR { Error::IsDir } else { Error::NotDir });
                }
                if samepair && u32::from(newid) == oldid { return Ok(EntryAction::LOCAL); }
                if directory {
                    self.prepare_unlink(&newcwd, tag, &mut edit.victim)?;
                }
                (true, component(&mut newname))
            }
            Err(Error::NoEntry) => (false, self.new_name(newname, directory)?),
            Err(error) => return Err(error),
        };
        // An insertion before the source shifts its ID within this commit.
        let shifted_id = oldid + u32::from(!replace && u32::from(newid) <= oldid);
        let source_deletion = if samepair {
            Tag::new(DELETE, shifted_id, 0)
        } else {
            self.gstate.set_move(oldid, oldcwd.pair);
            Tag::NOOP
        };

        let newid = newid as u32;
        let log = oldcwd.log();
        let reach = self.orphaning_commit(
            &mut newcwd,
            &[
                Attr::when(replace, Tag::new(DELETE, newid, 0), Src::Empty),
                Attr::tag(Tag::new(CREATE, newid, 0)),
                Attr::mem(Tag::new(kind, newid, newname.len() as u32), newname),
                Attr::new(Tag::new(FROM_MOVE, newid, oldid), Src::Pair([log.block, log.end])),
                Attr::tag(source_deletion),
            ],
        )?;
        if reach == Reach::Local && !samepair && self.gstate.has_move() {
            self.gstate.clear_move();
            return Ok(EntryAction::delete(oldid));
        }
        Ok(EntryAction::complete(reach))
    }

    pub fn stat(&mut self, path: &[u8], info: &mut Info) -> Result<()> {
        let mut cwd = MDir::NULL;
        let tag = self.find(&mut cwd, &mut { path })?;
        self.get_info(&cwd, tag.id(), info)
    }

    /// Resolve `path` for attribute access: (mdir, id) with root mapped to id 0.
    fn attr_target(&mut self, cwd: &mut MDir, path: &[u8], updating: bool) -> Result<u32> {
        let tag = self.find_with_id(cwd, &mut { path }, &mut 0, updating)?;
        let mut id = tag.id();
        if id == 0x3ff {
            id = 0;
            let r = self.root;
            self.fetch_view(cwd, r, updating)?;
        }
        Ok(id)
    }

    pub fn get_attr(&mut self, path: &[u8], ty: u8, buf: &mut [u8]) -> Result<u32> {
        let mut cwd = MDir::NULL;
        let id = self.attr_target(&mut cwd, path, false)?;
        let out = bd::head_mut(buf, usize::from(self.attr_max));
        match self.get(&cwd, RecordKey::attribute(id, ty), out) {
            Ok(t) => Ok(t.size()),
            Err(Error::NoEntry) => Err(Error::NoAttribute),
            Err(e) => Err(e),
        }
    }

    /// Set (`Some`) or remove (`None`) a custom attribute.
    pub fn set_attr(&mut self, path: &[u8], ty: u8, data: Option<&[u8]>) -> Result<()> {
        if data.is_some_and(|d| d.len() > self.attr_max as usize) {
            return Err(Error::NoSpace);
        }
        self.force_consistency()?;
        let mut cwd = MDir::NULL;
        let id = self.attr_target(&mut cwd, path, true)?;
        let (sz, b) = match data {
            Some(d) => (d.len() as u32, d),
            None => (0x3ff, &[][..]),
        };
        self.commit(&mut cwd, &[Attr::mem(Tag::new(USERATTR + ty as u32, id, sz), b)])
    }
}

#[cfg(test)]
#[test]
fn discovered_geometry_must_hold_the_superblock_pair() {
    use crate::ram::RamStorage;
    for count in [0, 1, 2] {
        let mut bytes = [0xff; 1024];
        let mut flash = RamStorage::<512>::from_image(&mut bytes);
        Fs::<_, 1>::new(&mut flash).format().unwrap();
        {
            let mut fs = Fs::<_, 1>::new(&mut flash);
            fs.mount().unwrap();
            fs.write_block_count(count).unwrap();
        }
        let mut reader = Fs::<_, 1>::new(&mut flash);
        // Simulate a driver which takes its capacity from the on-disk header.
        reader.dev.block_count = 0;
        assert_eq!(reader.mount(), if count < 2 { Err(Error::Invalid) } else { Ok(()) });
        if count == 2 { assert_eq!(reader.dev.block_count, count); }
    }
}

#[cfg(test)]
#[test]
fn mount_requires_all_six_superblock_words() {
    use crate::ram::RamStorage;
    for len in [12, 23, 24, 25] {
        let mut image = [0xff; 1024];
        let mut flash = RamStorage::<512>::from_image(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        fs.format().unwrap();
        fs.mount().unwrap();
        let mut root = MDir::NULL;
        fs.fetch(&mut root, fs.root).unwrap();
        let mut payload = [0; 25];
        payload[..24].copy_from_slice(fs.superblock().as_flattened());
        fs.commit(&mut root, &[Attr::mem(Tag::new(INLINESTRUCT, 0, len as u32), &payload[..len])]).unwrap();
        let mut reader = Fs::<_, 1>::new(&mut flash);
        assert_eq!(reader.mount(), if len == 24 { Ok(()) } else { Err(Error::Corrupt) });
    }
}

#[cfg(test)]
#[test]
fn resize_rejects_a_short_or_oversized_standby_superblock() {
    use crate::ram::RamStorage;

    for len in [12, 23, 25] {
        let mut image = [0xff; 512 * 9];
        let mut flash = RamStorage::<512>::from_image(&mut image);
        let (standby, active) = {
            let mut fs = Fs::<_, 1>::new(&mut flash);
            fs.dev.block_count = 8;
            fs.format().unwrap();
            fs.mount().unwrap();
            let mut dir = MDir::NULL;
            fs.fetch(&mut dir, fs.root).unwrap();
            let original = fs.superblock();
            let mut malformed = [0; 25];
            malformed[..24].copy_from_slice(original.as_flattened());
            fs.commit(&mut dir, &[Attr::mem(Tag::new(INLINESTRUCT, 0, len as u32), &malformed[..len])]).unwrap();
            let standby = dir.pair[0];
            dir.erased = false;
            fs.commit(&mut dir, &[Attr::mem(Tag::new(INLINESTRUCT, 0, 24), original.as_flattened())]).unwrap();
            (standby, dir.pair[0])
        };
        assert_ne!(active, standby);

        let mut fs = Fs::<_, 1>::new(&mut flash);
        fs.dev.block_count = 0;
        fs.mount().unwrap();
        // Lose the newer revision after a successful mount.
        let start = active as usize * 512;
        fs.dev.inner.image_mut()[start..start + 512].fill(0xff);
        fs.rcache.drop();
        let mut fallback = MDir::NULL;
        fs.fetch(&mut fallback, fs.root).unwrap();
        assert_eq!(fallback.pair[0], standby);

        let stats = fs.dev.inner.stats;
        assert_eq!(fs.grow(9), Err(Error::Corrupt), "superblock length {len}");
        assert_eq!(fs.dev.block_count, 8);
        assert_eq!(fs.dev.inner.stats.progs, stats.progs);
        assert_eq!(fs.dev.inner.stats.erases, stats.erases);
    }
}

#[cfg(test)]
#[test]
fn failed_recovery_preserves_mounted_limits() {
    use crate::ram::RamStorage;

    let mut image = [0xff; 512 * 16];
    let mut flash = RamStorage::<512>::from_image(&mut image);
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.format().unwrap();
    fs.mount().unwrap();
    let mounted = (fs.name_max, fs.file_max, fs.attr_max);
    let root_pair = fs.root;
    let original = fs.superblock();

    let mut replacement = MDir::NULL;
    fs.dir_alloc(&mut replacement).unwrap();
    let mut next_superblock = original;
    next_superblock[2] = 1u32.to_le_bytes();
    next_superblock[3..].fill([0; 4]);
    fs.commit(&mut replacement, &[
        Attr::tag(Tag::new(CREATE, 0, 0)),
        Attr::mem(Tag::new(SUPERBLOCK, 0, 8), b"littlefs"),
        Attr::mem(Tag::new(INLINESTRUCT, 0, 24), next_superblock.as_flattened()),
    ]).unwrap();

    let mut first = MDir::NULL;
    fs.fetch(&mut first, root_pair).unwrap();
    let mut first_superblock = original;
    first_superblock[3] = 3u32.to_le_bytes();
    first_superblock[4] = 64u32.to_le_bytes();
    first_superblock[5] = 8u32.to_le_bytes();
    fs.commit(&mut first, &[
        Attr::mem(Tag::new(INLINESTRUCT, 0, 24), first_superblock.as_flattened()),
        Attr::new(Tag::new(TAIL + 1, 0x3ff, 8), Src::Pair(replacement.pair)),
    ]).unwrap();

    fs.mark_interrupted();
    assert_eq!(fs.force_consistency(), Err(Error::Invalid));
    assert_eq!((fs.name_max, fs.file_max, fs.attr_max), mounted);
    assert_eq!(fs.root, root_pair);

    next_superblock[2] = first_superblock[2];
    fs.commit(&mut replacement, &[
        Attr::mem(Tag::new(INLINESTRUCT, 0, 24), next_superblock.as_flattened()),
    ]).unwrap();
    fs.force_consistency().unwrap();
    assert_eq!((fs.name_max, fs.file_max, fs.attr_max), (3, 64, 8));
    assert_eq!(fs.root, replacement.pair);

    // A retry must also accept a chain where the older superblock allows
    // larger entries and the newer one narrows the limits.
    fs.commit(&mut replacement, &[
        Attr::mem(Tag::new(INLINESTRUCT, 0, 24), first_superblock.as_flattened()),
    ]).unwrap();
    fs.commit(&mut first, &[
        Attr::mem(Tag::new(INLINESTRUCT, 0, 24), original.as_flattened()),
    ]).unwrap();
    fs.mark_interrupted();
    fs.force_consistency().unwrap();
    assert_eq!((fs.name_max, fs.file_max, fs.attr_max), (3, 64, 8));
}

#[cfg(test)]
#[test]
fn directory_entry_must_fit_the_mounted_name_limit() {
    use crate::{Filesystem, ram::RamStorage};
    let mut image = [0xff; 512 * 8];
    let mut flash = RamStorage::<512>::from_image(&mut image);
    Filesystem::<_>::format(&mut flash).unwrap();
    let fs = Filesystem::<_>::mount(&mut flash).unwrap();
    fs.write_file("longer", b"data").unwrap();
    let flash = fs.unmount();
    {
        let mut raw = Fs::<_, 1>::new(flash);
        raw.mount().unwrap();
        let mut root = MDir::NULL;
        raw.fetch(&mut root, raw.root).unwrap();
        let mut sb = raw.superblock();
        sb[3] = 4u32.to_le_bytes();
        raw.commit(&mut root, &[Attr::mem(Tag::new(INLINESTRUCT, 0, 24), sb.as_flattened())]).unwrap();
    }
    let fs = Filesystem::<_>::mount(flash).unwrap();
    assert_eq!(fs.info().unwrap().name_max, 4);
    assert_eq!(fs.stat("longer").unwrap_err(), Error::Corrupt);
    assert_eq!(fs.exists("longer"), Err(Error::Corrupt));
    let mut dir = fs.read_dir("/").unwrap();
    assert_eq!(dir.read().unwrap().unwrap().name_bytes(), b".");
    assert_eq!(dir.read().unwrap().unwrap().name_bytes(), b"..");
    assert_eq!(dir.read().unwrap_err(), Error::Corrupt);
}

#[cfg(test)]
#[test]
fn grow_wraps_the_mount_seed_using_the_original_count() {
    use crate::{Filesystem, ram::RamStorage};

    const ORIGINAL: u32 = 11;
    const EXPANDED: u32 = 19;
    let mut image = [0xff; 512 * ORIGINAL as usize];
    let mut flash = RamStorage::<512>::from_image(&mut image);
    Filesystem::<_>::format(&mut flash).unwrap();
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.mount_fresh().unwrap();

    // The two superblock members are the only occupied blocks.
    let first_free = (fs.la.start % ORIGINAL).max(2);
    fs.grow(EXPANDED).unwrap();
    assert_eq!(fs.alloc().unwrap(), first_free);
}

#[cfg(test)]
#[test]
fn live_orphan_repair_traverses_once_and_preserves_an_unpublished_directory() {
    use crate::{Filesystem, ram::RamStorage};

    let mut image = [0xff; 512 * 16];
    let mut flash = RamStorage::<512>::from_image(&mut image);
    Filesystem::<_>::format(&mut flash).unwrap();
    // mkdir can link its child into the thread before publishing the name.
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.mount().unwrap();
    let mut root = MDir::NULL;
    fs.fetch(&mut root, fs.root).unwrap();
    let mut child = [0; 2];
    fs.create_child_pair(root.tail, &mut child).unwrap();
    fs.prep_orphans(1);
    fs.commit(&mut root, &[Attr::new(Tag::new(SOFTTAIL, 0x3ff, 8), Src::Pair(child))]).unwrap();

    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.mount().unwrap();
    let start = fs.dev.inner.stats.reads;
    fs.fetch_view(&mut root, fs.root, true).unwrap();
    assert!(pair_sync(root.tail, child));
    fs.fetch_view(&mut MDir::thread_start(), child, true).unwrap();
    assert!(!fs.parent_pair(&child, &mut [0; 2]).unwrap().is());
    let one_pass = fs.dev.inner.stats.reads - start;

    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.mount().unwrap();
    let before = fs.dev.inner.stats;
    fs.deorphan(false).unwrap();
    let after = fs.dev.inner.stats;
    assert!(after.reads - before.reads <= one_pass);
    assert_eq!((after.progs, after.erases, after.syncs), (before.progs, before.erases, before.syncs));
    fs.fetch(&mut root, fs.root).unwrap();
    assert!(pair_sync(root.tail, child));

    // Once the mount is lost, the same on-disk orphan is safe to reclaim.
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.mount().unwrap();
    fs.mkconsistent().unwrap();
    fs.fetch(&mut root, fs.root).unwrap();
    assert!(pair_null(root.tail));
    assert_eq!(fs.fs_size(), Ok(2));
}
