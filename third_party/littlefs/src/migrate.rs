//! Restartable v1 conversion. Until the final superblock commit all input is
//! still reachable through v1. Its active blocks are never scratch space.
use crate::bd;
use crate::blocks::BlockView;
use crate::dir::{MDir, Src};
use crate::fs::Fs;
use crate::tag::*;
use crate::{Buffer, Error, Result, Storage};
use core::cmp::Ordering;

#[derive(Clone, Copy)]
struct Page {
    pair: [u32; 2], // current v1 block first
    revision: u32,
    end: u32, // excludes CRC
    tail: [u32; 2],
    split: bool,
}
struct Pages {
    next: [u32; 2],
    remaining: u32,
}

#[derive(Clone, Copy)]
struct Record {
    kind: u8,
    link: [u8; 8],
    name_at: u32,
    len: u8,
}

/// v1 pages stay readable until the superblock switch. Keep common short
/// names inline and borrow the original bytes for a longer name's tail.
#[derive(Default)]
struct SavedName {
    block: u32,
    offset: u32,
    len: u8,
    prefix: [u8; 16],
}

impl SavedName {
    fn set(&mut self, block: u32, record: &Record, name: &[u8]) {
        self.block = block;
        self.offset = record.name_at;
        self.len = record.len;
        bd::copy(&mut self.prefix, name);
    }

    fn source(&self) -> Src<'_> {
        let len = usize::from(self.len);
        if len <= self.prefix.len() {
            Src::Mem(bd::head(&self.prefix, len))
        } else {
            Src::Disk(self.block, self.offset)
        }
    }
}

impl<S: Storage, const N: usize> Fs<'_, S, N> {
    /// Compare a saved key with a newly read name in littlefs directory order.
    /// A longer name precedes its strict prefix.
    fn v1_name_order(&mut self, saved: &SavedName, name: &[u8]) -> Result<Ordering> {
        let common = usize::from(saved.len).min(name.len());
        let prefix = common.min(saved.prefix.len());
        let order = saved.prefix[..prefix].cmp(&name[..prefix]);
        if !order.is_eq() { return Ok(order); }
        if prefix < common {
            let tail = &name[prefix..common];
            let order = bd::cmp(
                &mut self.dev, &mut self.rcache, tail.len() as u32,
                saved.block, saved.offset + prefix as u32, tail,
            )?.ordering();
            if !order.is_eq() { return Ok(order); }
        }
        Ok(name.len().cmp(&usize::from(saved.len)))
    }

    fn v1_page(&mut self, pair: [u32; 2]) -> Result<Page> {
        if pair[0] == pair[1] || pair.iter().any(|&b| b >= self.dev.block_count) {
            return Err(Error::Corrupt);
        }
        let mut newest: Option<Page> = None;
        for [block, spare] in [pair, [pair[1], pair[0]]] {
            let mut h = [0; 16];
            // A successfully read torn or erased revision may be skipped.
            // An unreadable one could be the newest: never select a writable
            // spare on the strength of an incomplete comparison.
            self.read(16, block, 0, &mut h)?;
            let size = le32(&h, 4);
            let n = size & 0x7fff_ffff;
            if !(20..=S::BLOCK_SIZE).contains(&n) { continue; }
            let mut crc = crc32(u32::MAX, &h);
            crc = self.crc(n - 16, block, 16, n - 16, crc)?;
            let revision = le32(&h, 0);
            if crc == 0 && newest.is_none_or(|old| (revision.wrapping_sub(old.revision) as i32) >= 0) {
                newest = Some(Page {
                    pair: [block, spare],
                    revision,
                    end: n - 4,
                    tail: pair_from(&h[8..]),
                    split: size >> 31 != 0,
                });
            }
        }
        newest.ok_or(Error::Corrupt)
    }

    fn v1_entry(&mut self, p: Page, off: &mut u32) -> Result<Option<Record>> {
        if *off == p.end {
            return Ok(None);
        }
        let mut h = [0; 12];
        if p.end - *off < 12 {
            return Err(Error::Corrupt);
        }
        self.read(12, p.pair[0], *off, &mut h)?;
        let [kind, elen, alen, len] = [h[0], h[1], h[2], h[3]];
        if !matches!(kind & 0x7f, 0x11 | 0x22) || elen < 8 || len == 0 {
            return Err(Error::Corrupt);
        }
        let span = 4 + u32::from(elen) + u32::from(alen) + u32::from(len);
        if span > p.end - *off {
            return Err(Error::Corrupt);
        }
        *off += span;
        Ok(Some(Record {
            kind,
            link: h[4..].try_into().unwrap(),
            name_at: *off - u32::from(len),
            len,
        }))
    }

    fn v1_pages(&self, head: [u32; 2]) -> Pages {
        Pages { next: head, remaining: self.dev.block_count / 2 }
    }

    // Each traversal has an independent budget, including nested ownership checks.
    #[inline(never)]
    fn v1_next_page(&mut self, pages: &mut Pages) -> Result<Option<Page>> {
        if pages.next == [NULL; 2] { return Ok(None); }
        if pages.remaining == 0 || pages.next.iter().any(|&b| b < 2) {
            return Err(Error::Corrupt);
        }
        let page = self.v1_page(pages.next)?;
        if page.split && page.tail == [NULL; 2] { return Err(Error::Corrupt); }
        pages.remaining -= 1;
        pages.next = page.tail;
        Ok(Some(page))
    }

    fn v1_moved(&mut self, root: [u32; 2], link: [u8; 8]) -> Result<bool> {
        let mut found = false;
        let mut pages = self.v1_pages(root);
        while let Some(page) = self.v1_next_page(&mut pages)? {
            let mut off = 16;
            while let Some(e) = self.v1_entry(page, &mut off)? {
                found |= e.kind & 0x80 == 0 && e.link == link;
            }
        }
        Ok(found)
    }

    /// A v2 DIRSTRUCT must point at a logical v1 directory head, not merely
    /// some readable page or a continuation that conversion might discard.
    fn v1_dir_target(&mut self, root: [u32; 2], target: [u32; 2]) -> Result<()> {
        let mut head = true;
        let mut found = false;
        let mut pages = self.v1_pages(root);
        while let Some(p) = self.v1_next_page(&mut pages)? {
            found |= head && pair_sync(p.pair, target);
            head = !p.split;
        }
        if found { Ok(()) } else { Err(Error::Corrupt) }
    }

    // A damaged but CRC-valid link must not turn live file data into a
    // writable metadata spare. Check physical ownership in bounded windows.
    fn v1_check_ownership(&mut self, root: [u32; 2]) -> Result<()> {
        let count = self.dev.block_count;
        self.la.start = 2;
        while self.la.start < count {
            let start = self.la.start;
            self.la.size = Self::LOOKAHEAD_BITS.min(count - start);
            let end = start + self.la.size;
            let mut next_metadata = count;
            let mut metadata = S::Lookahead::filled(0);
            let mut pages = self.v1_pages(root);
            while let Some(p) = self.v1_next_page(&mut pages)? {
                for b in p.pair {
                    if b >= end {
                        next_metadata = next_metadata.min(b);
                        continue;
                    }
                    if b < start {
                        continue;
                    }
                    let offset = b - start;
                    let byte = &mut metadata.as_mut()[(offset / 8) as usize];
                    let bit = 1 << (offset % 8);
                    if *byte & bit != 0 {
                        return Err(Error::Corrupt);
                    }
                    *byte |= bit;
                }
            }
            let mut pages = self.v1_pages(root);
            while let Some(p) = self.v1_next_page(&mut pages)? {
                let mut off = 16;
                while let Some(e) = self.v1_entry(p, &mut off)? {
                    let [a, b] = pair_from(&e.link);
                    if e.kind & 0x7f == 0x22 {
                        if start == 2 {
                            self.v1_dir_target(root, [a, b])?;
                        }
                        continue;
                    }
                    if b > S::FILE_MAX {
                        return Err(Error::FileTooBig);
                    }
                    self.ctz_traverse(
                        a,
                        b,
                        &mut |block| {
                            if !(2..count).contains(&block) {
                                return Err(Error::Corrupt);
                            }
                            if (start..end).contains(&block) {
                                let i = block - start;
                                if metadata.as_ref()[(i / 8) as usize] & (1 << (i % 8)) != 0 {
                                    return Err(Error::Corrupt);
                                }
                            }
                            Ok(())
                        },
                    )?;
                }
            }
            self.la.start = next_metadata;
        }
        Ok(())
    }

    // One ascending allocation pass per attempt. Rebuilding starts from v1
    // each time; no migration journal or persistent scratch-block map is needed.
    fn v1_alloc(&mut self, root: [u32; 2], bitmap: &mut S::Lookahead) -> Result<u32> {
        loop {
            if self.la.next == self.la.size {
                self.la.start += self.la.size;
                if self.la.start == self.dev.block_count {
                    return Err(Error::NoSpace);
                }
                self.la.size = Self::LOOKAHEAD_BITS.min(self.dev.block_count - self.la.start);
                self.la.next = 0;
                bitmap.as_mut().fill(0);
                let mut mark = crate::fs::marker(bitmap, self.la.start, self.la.size, self.dev.block_count);
                let mut pages = self.v1_pages(root);
                while let Some(p) = self.v1_next_page(&mut pages)? {
                    for b in p.pair {
                        mark(b)?;
                    }
                    let mut off = 16;
                    while let Some(e) = self.v1_entry(p, &mut off)? {
                        let [a, b] = pair_from(&e.link);
                        if e.kind & 0x7f == 0x11 {
                            self.ctz_traverse(a, b, &mut mark)?;
                        } else {
                            for block in [a, b] {
                                mark(block)?;
                            }
                        }
                    }
                }
            }
            let i = self.la.next;
            self.la.next += 1;
            if bitmap.as_ref()[(i / 8) as usize] & (1 << (i % 8)) == 0 {
                return Ok(self.la.start + i);
            }
        }
    }

    fn v1_convert_dir(&mut self, root: [u32; 2], head: [u32; 2], bitmap: &mut S::Lookahead) -> Result<[u32; 2]> {
        let mut old = self.v1_page(head)?;
        let mut commit = self.snapshot_begin(old.pair[1], old.revision.wrapping_add(1))?;
        let mut used = 4;
        let mut id = 0;
        // v1 entries may be unordered, even across continuation pages. Select
        // successive byte names without retaining a volume-sized sort index.
        let mut previous = SavedName::default();
        let mut best = SavedName::default();
        let mut scratch = [0; 255];
        loop {
            let mut candidate: Option<Record> = None;
            let mut pages = self.v1_pages(head);
            while let Some(p) = self.v1_next_page(&mut pages)? {
                let mut off = 16;
                while let Some(e) = self.v1_entry(p, &mut off)? {
                    if u32::from(e.len) > S::NAME_MAX {
                        return Err(Error::NameTooLong);
                    }
                    let name = &mut scratch[..usize::from(e.len)];
                    self.read(u32::from(e.len), p.pair[0], e.name_at, name)?;
                    if name.contains(&0) || name.contains(&b'/') || name == b"." || name == b".." {
                        return Err(Error::Corrupt);
                    }
                    let name: &[u8] = name;
                    if previous.len != 0 && !self.v1_name_order(&previous, name)?.is_lt() {
                        continue;
                    }
                    if e.kind & 0x80 != 0 && self.v1_moved(root, e.link)? {
                        continue;
                    }
                    if candidate.is_some() {
                        match self.v1_name_order(&best, name)? {
                            Ordering::Equal => return Err(Error::Corrupt),
                            Ordering::Less => continue,
                            Ordering::Greater => (),
                        }
                    }
                    best.set(p.pair[0], &e, name);
                    candidate = Some(e);
                }
                if !p.split { break; }
            }
            let Some(e) = candidate else {
                self.snapshot_end(&mut commit, pages.next, false)?;
                return Ok(pages.next);
            };
            let cost = 16 + u32::from(e.len);
            // Reserve a tail, forward CRC and commit CRC, including alignment.
            if cost + 36 > S::METADATA_MAX {
                return Err(Error::NoSpace);
            }
            if used + cost + 32 > S::METADATA_MAX || id == 0x3ff {
                let (pair, revision) = if old.split {
                    old = self.v1_page(old.tail)?;
                    (old.pair, old.revision.wrapping_add(1))
                } else {
                    let pair = [self.v1_alloc(root, bitmap)?, self.v1_alloc(root, bitmap)?];
                    self.dev.erase(pair[0])?; // discard any old valid v2 revision
                    (pair, 0)
                };
                self.snapshot_end(&mut commit, pair, true)?;
                commit = self.snapshot_begin(pair[1], revision)?;
                used = 4;
                id = 0;
            }
            let (ty, structure) = if e.kind & 0x7f == 0x22 {
                (DIR, DIRSTRUCT)
            } else {
                (REG, CTZSTRUCT)
            };
            self.commit_attr(&mut commit, Tag::new(ty, id, u32::from(e.len)), best.source())?;
            self.commit_attr(&mut commit, Tag::new(structure, id, 8), Src::Mem(&e.link))?;
            core::mem::swap(&mut previous, &mut best);
            used += cost;
            id += 1;
        }
    }

    fn snapshot_end(
        &mut self,
        c: &mut crate::dir::Commit<S::Cache>,
        tail: [u32; 2],
        split: bool,
    ) -> Result<()> {
        if tail != [NULL; 2] {
            self.commit_attr(
                c,
                Tag::new(TAIL + u32::from(split), 0x3ff, 8),
                Src::Mem(&le_pair(tail)),
            )?;
        }
        self.commit_crc(c).map(|_| ())
    }

    pub fn migrate(&mut self) -> Result<()> {
        let count = self.dev.block_count;
        if count < 2 {
            return Err(Error::Invalid);
        }
        // Once either member has a v2 commit, its tree owns the volume.
        // An interrupted switch can leave a valid but obsolete v1 superblock
        // beside it. A failed v2 mount must never restart v1 conversion.
        let mut active = MDir::NULL;
        let first = self.superblock_member(0, &mut active)?.is();
        let second = self.superblock_member(1, &mut active)?.is();
        if first || second {
            self.mount_fresh()?;
            // Both revisions can already be readable after a failed sync.
            // Make the source durable before erasing a spare or acknowledging
            // a previous switch whose final barrier failed.
            self.dev.inner.sync()?;
            if first != second {
                self.restore_member(&active)?;
            }
            return Ok(());
        }
        let p = self.v1_page([0, 1])?;
        let mut sb = [0; 24];
        if p.end < 48 || p.split {
            return Err(Error::Corrupt);
        }
        self.read(24, p.pair[0], 16, &mut sb)?;
        if sb[0] != 0x2e || sb[1] != 20 || sb[3] != 8 || p.end != 48 + u32::from(sb[2]) {
            return Err(Error::Corrupt);
        }
        let mut magic = [0; 8];
        self.read(8, p.pair[0], p.end - 8, &mut magic)?;
        if &magic != b"littlefs" {
            return Err(Error::Corrupt);
        }
        if !(0x10000..=0x10001).contains(&le32(&sb, 20))
            || le32(&sb, 12) != S::BLOCK_SIZE
            || le32(&sb, 16) != count
        {
            return Err(Error::Invalid);
        }
        let root = pair_from(&sb[4..]);
        if !pair_sync(root, p.tail) {
            return Err(Error::Corrupt);
        }
        self.v1_check_ownership(root)?;
        self.la.start = 2;
        self.la.next = 0;
        self.la.size = 0;
        let mut bitmap = S::Lookahead::filled(0);
        let mut dir = root;
        while dir != [NULL; 2] {
            dir = self.v1_convert_dir(root, dir, &mut bitmap)?;
        }
        let payload = self.superblock();
        for (i, block) in [p.pair[1], p.pair[0]].into_iter().enumerate() {
            let mut c = self.snapshot_begin(block, p.revision.wrapping_add(1 + i as u32))?;
            self.commit_attr(&mut c, Tag::new(SUPERBLOCK, 0, 8), Src::Mem(b"littlefs"))?;
            self.commit_attr(&mut c, Tag::new(INLINESTRUCT, 0, 24), Src::Mem(payload.as_flattened()))?;
            self.snapshot_end(&mut c, root, true)?;
        }
        Ok(())
    }
}
