//! Read-only volume check (#836), written against the [`Backend`] seam so it serves any backend. It walks the tree
//! and, when `deep`, reads every file to its end; it never writes, repairs or formats. It is an owner-run tool, not a
//! request-path operation: a deep walk of a full card takes seconds (v2 #473 starved core 0 that way).

use crate::backend::Backend;
use crate::error::FsError;
use crate::path::{MAX_PATH, NAME_MAX};
use crate::service::{DirEntry, FileKind, OpenMode};

/// Directory nesting the walk follows; deeper directories are reported as errors, not followed.
const DEPTH: usize = 8;
/// Listing and read steps before the walk gives up (a volume whose tree never ends: a cycle).
const STEP_CAP: u32 = 2_000_000;

/// What the walk found. `errors` counts failed listings, reads and size mismatches; `first_error` is the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub dirs: u32,
    pub files: u32,
    pub bytes: u64,
    pub errors: u32,
    pub first_error: Option<FsError>,
}

impl CheckReport {
    pub const fn clean(&self) -> bool {
        self.errors == 0
    }
    fn note(&mut self, e: FsError) {
        self.errors = self.errors.saturating_add(1);
        self.first_error.get_or_insert(e);
    }
}

/// Walks `vol` read-only. Entries with names longer than [`NAME_MAX`] are not addressable and are skipped by the
/// listing, as everywhere else.
pub fn check_volume<'m, B: Backend<'m, N>, const N: usize>(vol: &mut B, deep: bool) -> CheckReport {
    let mut rep = CheckReport::default();
    let mut path = [0u8; MAX_PATH];
    path[0] = b'/';
    let mut plen = 1usize;
    let mut next: [Option<u64>; DEPTH] = [None; DEPTH];
    let mut mark = [0usize; DEPTH];
    next[0] = Some(0);
    let (mut level, mut steps) = (0usize, 0u32);
    let mut ent = [DirEntry::EMPTY; 1];
    loop {
        steps += 1;
        if steps > STEP_CAP {
            rep.note(FsError::Corrupt);
            return rep;
        }
        let Some(cursor) = next[level] else {
            if level == 0 {
                return rep;
            }
            plen = mark[level];
            level -= 1;
            continue;
        };
        let here = core::str::from_utf8(&path[..plen]).unwrap_or("/");
        match vol.readdir(here, cursor, &mut ent) {
            Err(e) => {
                rep.note(e);
                next[level] = None;
            }
            Ok(r) => {
                next[level] = r.next;
                if r.count == 1 {
                    if let Some(base) = visit(vol, &ent[0], &mut path, &mut plen, deep, &mut rep) {
                        if level + 1 < DEPTH {
                            mark[level + 1] = base;
                            level += 1;
                            next[level] = Some(0);
                        } else {
                            rep.note(FsError::NameTooLong);
                            plen = base;
                        }
                    }
                }
            }
        }
    }
}

/// Counts the entry. For a directory it extends `path` to it and returns the path length before, so the caller can
/// descend and later come back; `None` for a file or an entry that cannot be addressed.
fn visit<'m, B: Backend<'m, N>, const N: usize>(
    vol: &mut B,
    e: &DirEntry,
    path: &mut [u8; MAX_PATH],
    plen: &mut usize,
    deep: bool,
    rep: &mut CheckReport,
) -> Option<usize> {
    let name = e.name().as_bytes();
    let base = *plen;
    let sep = usize::from(base > 1);
    let end = base + sep + name.len();
    if end > MAX_PATH || name.len() > NAME_MAX {
        rep.note(FsError::NameTooLong);
        return None;
    }
    if sep == 1 {
        path[base] = b'/';
    }
    path[base + sep..end].copy_from_slice(name);
    let full = core::str::from_utf8(&path[..end]).unwrap_or("/");
    match e.kind {
        FileKind::Dir => {
            rep.dirs = rep.dirs.saturating_add(1);
            *plen = end;
            Some(base)
        }
        FileKind::File => {
            rep.files = rep.files.saturating_add(1);
            rep.bytes = rep.bytes.saturating_add(e.size);
            if deep {
                if let Err(err) = read_through(vol, full, e.size) {
                    rep.note(err);
                }
            }
            None
        }
    }
}

/// Reads the file to its end and compares with the listed size.
fn read_through<'m, B: Backend<'m, N>, const N: usize>(vol: &mut B, path: &str, size: u64) -> Result<(), FsError> {
    let f = vol.open(path, OpenMode::Read)?;
    let mut buf = [0u8; 64];
    let (mut got, mut result) = (0u64, Ok(()));
    for _ in 0..STEP_CAP {
        match vol.read(&f, &mut buf) {
            Ok(0) => break,
            Ok(n) => got += n as u64,
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    let closed = vol.close(f);
    result?;
    closed?;
    if got != size {
        return Err(FsError::Corrupt);
    }
    Ok(())
}
