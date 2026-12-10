//! Walk metadata and CTZ roots with a borrow limited to each filesystem read.

use crate::dir::{MDir, Survivors, StructureKind, Tortoise};
use crate::file::{F_DIRTY, F_DUSTY, F_PENDING_PARENT, F_WRITING};
use crate::fs::Fs;
use crate::tag::{INLINE, pair_null};
use crate::{Error, Result, Storage};
use core::ops::DerefMut;

/// A block walker needs one dynamic operation from its visitor.
pub(crate) trait BlockVisitor {
    fn visit(&mut self, block: u32) -> Result<()>;
}

impl<F: FnMut(u32) -> Result<()>> BlockVisitor for F {
    fn visit(&mut self, block: u32) -> Result<()> { self(block) }
}

pub(crate) enum BlockTarget<'a> {
    Visitor(&'a mut dyn BlockVisitor),
    /// Mark the allocator's window in the read cache's unused suffix.
    CacheBitmap,
}

/// The allocator has exclusive access already. A public walker acquires
/// the mount for each read and releases it before calling the visitor.
pub(crate) trait BlockView<'s, S: Storage + 's, const N: usize> {
    /// Public visitors receive entries in ascending directory order.
    const PUBLIC: bool;
    type Guard<'b>: DerefMut<Target = Fs<'s, S, N>> where Self: 'b;
    fn acquire(&mut self) -> Result<Self::Guard<'_>>;

    #[inline(never)]
    fn visit_block(&mut self, target: &mut BlockTarget<'_>, block: u32) -> Result<()> {
        match target {
            BlockTarget::Visitor(visitor) => visitor.visit(block),
            BlockTarget::CacheBitmap => self.acquire()?.mark_cache_bitmap(block),
        }
    }

    #[cfg(any(test, feature = "migrate"))]
    fn ctz_traverse(&mut self, head: u32, size: u32, visitor: &mut dyn BlockVisitor) -> Result<()> {
        self.visit_ctz(head, size, &mut BlockTarget::Visitor(visitor))
    }

    fn traverse_blocks(&mut self, visitor: &mut dyn BlockVisitor, orphans: bool) -> Result<()> {
        self.inventory(&mut BlockTarget::Visitor(visitor), orphans, None)
    }

    fn traverse_cache_bitmap(&mut self, survivor: Option<&Survivors<'_>>) -> Result<()> {
        self.inventory(&mut BlockTarget::CacheBitmap, true, survivor)
    }

    fn visit_ctz(&mut self, mut head: u32, size: u32, target: &mut BlockTarget<'_>) -> Result<()> {
        if size == 0 { return Ok(()); }
        let mut idx = crate::ctz::index::<S>(&mut (size - 1));
        let mut words = [[0; 4]; 2];
        loop {
            self.visit_block(target, head)?;
            if idx == 0 { return Ok(()); }
            // Positive even indices also carry a link two blocks back.
            let len = 8 >> (idx & 1);
            let links = crate::bd::head_mut(words.as_flattened_mut(), len as usize);
            self.acquire()?.read(len, head, 0, links)?;
            head = u32::from_le_bytes(words[0]);
            if len == 8 {
                self.visit_block(target, head)?;
                head = u32::from_le_bytes(words[1]);
            }
            idx -= len / 4;
        }
    }

    /// Visit every block in use (metadata pairs, file data, open files).
    fn inventory(&mut self, target: &mut BlockTarget<'_>, orphans: bool, survivor: Option<&Survivors<'_>>) -> Result<()> {
        let mut dir = MDir::thread_start();
        let mut tortoise = Tortoise::new();
        let mut w = [0; 2];
        while !pair_null(dir.tail) {
            tortoise.step(&dir)?;
            self.visit_block(target, dir.tail[0])?;
            self.visit_block(target, dir.tail[1])?;
            self.acquire()?.fetch_tail_with(&mut dir, orphans, survivor)?;
            let mut entries = 0..u32::from(dir.count);
            let committed = dir.cursor;
            while let Some(id) = if Self::PUBLIC { entries.next() } else { entries.next_back() } {
                let structure = {
                    let mut fs = self.acquire()?;
                    if Fs::<S, N>::CAN_HOLD_FULL_RUN {
                        if !Self::PUBLIC {
                            fs.trim_structure_log(&mut dir.cursor, id)?;
                        } else if id % 16 == 0 {
                            // The discarded suffix cannot affect any of the
                            // next 16 entries. Start each group at the full log.
                            dir.cursor = committed;
                            fs.trim_structure_log(&mut dir.cursor, id + 15)?;
                        }
                    }
                    fs.entry_structure(&dir, id, &mut w)
                };
                match structure {
                    Ok(StructureKind::Ctz) => self.visit_ctz(w[0], w[1], target)?,
                    Ok(StructureKind::Directory) if orphans => {
                        self.visit_block(target, w[0])?;
                        self.visit_block(target, w[1])?;
                    }
                    Ok(_) | Err(Error::NoEntry) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.visit_open_files(target, orphans)
    }

    // Release the directory cursor's stack frame before visiting handle roots.
    #[inline(never)]
    fn visit_open_files(&mut self, target: &mut BlockTarget<'_>, orphans: bool) -> Result<()> {
        for i in 0..N {
            let slot = {
                let mut fs = self.acquire()?;
                let s = fs.sl(i);
                if !s.is_file() { continue; }
                *s
            };
            // Keep the metadata lookup key and the previous file snapshot
            // alive while a directory split or interrupted edit is resolved.
            if orphans && slot.pending_parent() { self.visit_block(target, slot.pair[0])?; }
            if slot.pins_inline::<S>() {
                // The open snapshot stays live even after a peer removes its directory.
                self.visit_block(target, slot.head)?;
            } else if slot.head != INLINE
                && (slot.flags & (F_PENDING_PARENT | F_DIRTY | F_DUSTY) != 0 || pair_null(slot.pair)) {
                self.visit_ctz(slot.head, slot.size, target)?;
            }
            if slot.flags & F_WRITING != 0 {
                self.visit_block(target, slot.block)?;
                self.visit_ctz(slot.whead, slot.write_size_or_dir_pos, target)?;
            }
        }
        Ok(())
    }
}

impl<'s, S: Storage, const N: usize> BlockView<'s, S, N> for Fs<'s, S, N> {
    const PUBLIC: bool = false;
    type Guard<'b> = &'b mut Self where Self: 'b;
    fn acquire(&mut self) -> Result<Self::Guard<'_>> { Ok(self) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Filesystem, ram::RamStorage};
    use std::{format, vec, vec::Vec};

    #[test]
    fn descending_inventory_keeps_every_block_across_splices() {
        fn check(storage: &mut RamStorage<'_, 4096>, sorted: bool) {
            for include_orphans in [false, true] {
                let mut fs = Fs::<_, 4>::new(storage);
                fs.mount().unwrap();
                let start = fs.dev.inner.stats.reads;
                let mut expected = Vec::new();
                let mut dir = MDir::thread_start();
                while !pair_null(dir.tail) {
                    expected.extend(dir.tail);
                    fs.fetch_tail(&mut dir, include_orphans).unwrap();
                    for id in 0..u32::from(dir.count) {
                        let mut w = [0; 2];
                        match fs.entry_structure(&dir, id, &mut w) {
                            Ok(StructureKind::Ctz) => {
                                fs.ctz_traverse(w[0], w[1], &mut |b| { expected.push(b); Ok(()) }).unwrap();
                            }
                            Ok(StructureKind::Directory) if include_orphans => expected.extend(w),
                            Ok(_) | Err(Error::NoEntry) => {}
                            Err(e) => panic!("unexpected structure error {e:?}"),
                        }
                    }
                }
                let forward_reads = fs.dev.inner.stats.reads - start;
                let mounted = Filesystem::<_, 4>::mount(storage).unwrap();
                let start = (&mounted).acquire().unwrap().dev.inner.stats.reads;
                let mut actual = Vec::new();
                (&mounted).traverse_blocks(&mut |b| { actual.push(b); Ok(()) }, include_orphans).unwrap();
                let reads = mounted.unmount().stats.reads - start;
                if sorted { assert!(reads < forward_reads, "{reads} >= {forward_reads}"); }
                assert_eq!(actual, expected);
                let mut fs = Fs::<_, 4>::new(storage);
                fs.mount().unwrap();
                actual.clear();
                fs.traverse_blocks(&mut |b| { actual.push(b); Ok(()) }, include_orphans).unwrap();
                actual.sort_unstable();
                expected.sort_unstable();
                assert_eq!(actual, expected);
            }
        }

        let mut image = vec![0xff; 4096 * 128];
        let mut flash = RamStorage::<4096>::new(&mut image);
        Filesystem::<_>::format(&mut flash).unwrap();
        let fs = Filesystem::<_>::mount(&mut flash).unwrap();
        fs.create_dir("d").unwrap();
        let data = [0x5a; 4100];
        for i in 0..40 {
            let path = format!("d/f{i:02}");
            fs.write_file(&path, if i % 3 == 0 { &data } else { &data[..2] }).unwrap();
            fs.set_attribute(&path, 1, &[i]).unwrap();
        }
        let storage = fs.unmount();
        check(storage, true);
        let fs = Filesystem::<_>::mount(storage).unwrap();
        for i in (1..39).step_by(4) {
            fs.remove(&format!("d/f{i:02}")).unwrap();
            fs.rename(&format!("d/f{:02}", i + 1), &format!("d/a{i:02}")).unwrap();
        }
        fs.create_dir("d/a10").unwrap();
        fs.write_file("d/a10/child", &data).unwrap();
        fs.write_file("d/f00", b"inline").unwrap();
        fs.write_file("d/f11", &data).unwrap();
        check(fs.unmount(), false);
    }
}
