//! The wanted C6 image: the booted P4 slot's paired bundle, as the manager needs it (fw_id, link_major, the parts).
//! The kernel builds it from the bundle header after checking the header's hash; it does not depend on the c6img
//! format, so c6img v2 can change underneath it.
use crate::c6rom::{Part, FLASH_SIZE, SECTOR};

/// The commit part: exactly the C6's first flash sector, written last (`c6mgr` commit order).
pub const COMMIT_LEN: u32 = SECTOR;
/// Parts in one plan: c6img's 8 entries (the IDF layout uses 5 once sector 0 is split off).
pub const MAX_PARTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// No parts, or more than `MAX_PARTS`.
    Count,
    /// A part that is not sector-aligned, not whole words, or outside the C6's flash.
    Range,
    /// Two parts share flash.
    Overlap,
    /// No part is exactly the first sector.
    NoCommit,
}

impl PlanError {
    pub const fn name(self) -> &'static str {
        match self {
            PlanError::Count => "plan_count",
            PlanError::Range => "plan_range",
            PlanError::Overlap => "plan_overlap",
            PlanError::NoCommit => "plan_commit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub fw_id: u32,
    pub link_major: u8,
    parts: [Part; MAX_PARTS],
    n: usize,
    commit: usize,
}

const NO_PART: Part = Part { offset: 0, len: 0, crc32: 0, md5: [0; 16] };

impl Plan {
    /// The parts in any order; one of them must be exactly `0..COMMIT_LEN`.
    pub fn new(fw_id: u32, link_major: u8, parts: &[Part]) -> Result<Plan, PlanError> {
        if parts.is_empty() || parts.len() > MAX_PARTS {
            return Err(PlanError::Count);
        }
        let mut commit = None;
        for (i, p) in parts.iter().enumerate() {
            let end = p.offset.checked_add(p.len).filter(|&e| e <= FLASH_SIZE);
            if p.len == 0 || !p.offset.is_multiple_of(SECTOR) || !p.len.is_multiple_of(4) || end.is_none() {
                return Err(PlanError::Range);
            }
            if parts[..i].iter().any(|q| p.offset < q.offset + q.len && q.offset < p.offset + p.len) {
                return Err(PlanError::Overlap);
            }
            if p.offset == 0 && p.len == COMMIT_LEN {
                commit = Some(i);
            }
        }
        let commit = commit.ok_or(PlanError::NoCommit)?;
        let mut all = [NO_PART; MAX_PARTS];
        all[..parts.len()].copy_from_slice(parts);
        Ok(Plan { fw_id, link_major, parts: all, n: parts.len(), commit })
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts[..self.n]
    }

    pub fn part(&self, i: usize) -> Part {
        self.parts()[i]
    }

    /// The index of the commit part (sector 0).
    pub fn commit(&self) -> usize {
        self.commit
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
}
