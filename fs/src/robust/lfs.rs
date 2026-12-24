//! The suite on the LittleFS backend (#840). `EXPECTED_FAIL` is the strict table: an unlisted failure fails the
//! test, and so does a listed case that now passes.

use super::disk::Disk;
use super::suite::{Kind, Result1};
use crate::{FsError, LfsBackend};
use std::collections::BTreeMap;
use std::println;
use std::string::String;
use std::vec::Vec;

pub struct Lfs;

impl Kind for Lfs {
    type Tok = crate::LfsToken<Disk, 4>;
    type B<'m> = LfsBackend<'m, Disk, 4>;
    fn format(disk: Disk) -> Result<(), FsError> {
        crate::format_lfs(disk)
    }
}

const OPEN_CREATES: &str = "LittleFS creates the directory entry (an empty inline file) at open, before the data is committed by the sync or close: after a cut or a failed request an empty file is visible, neither absent nor complete";
const NO_DATA_CRC: &str = "file data blocks carry no checksum: a flipped bit in a read data block is returned as content (metadata is CRC-protected)";
const META_CRC_FALLBACK: &str = "a flipped bit in a read metadata block fails the commit CRC and the engine's log scan (dir.rs, `scan_log`) stops at the last good commit: every entry committed after that point in that block is gone from the view (committed data lost, not wrongly returned: an empty or missing file, a missing directory)";

/// Cases that fail only at points the sampled sweep skips: expected to fail under `LICHEN_FS_FULL_SWEEP`, allowed
/// either way in the sampled run.
const EXPECTED_FAIL_FULL_ONLY: &[(&str, &str)] = &[
    ("append/bit-flip/data", NO_DATA_CRC),
    ("create-multi-cluster/bit-flip/data", META_CRC_FALLBACK),
    ("create-small/bit-flip/data", META_CRC_FALLBACK),
    ("dir-grows-past-a-sector/bit-flip/data", META_CRC_FALLBACK),
    ("mkdir/bit-flip/data", META_CRC_FALLBACK),
    ("rename-over-existing/bit-flip/data", META_CRC_FALLBACK),
    ("rename-same-dir/bit-flip/data", META_CRC_FALLBACK),
];

/// (case, why LittleFS fails it): 13 in the sampled run (FAT: 26), 20 under the full sweep.
const EXPECTED_FAIL: &[(&str, &str)] = &[
    ("create-small/power-cut/data", OPEN_CREATES),
    ("create-small/torn-sector/data", OPEN_CREATES),
    ("create-small/read-error/data", OPEN_CREATES),
    ("create-multi-cluster/power-cut/data", OPEN_CREATES),
    ("create-multi-cluster/torn-sector/data", OPEN_CREATES),
    ("create-multi-cluster/read-error/data", OPEN_CREATES),
    ("create-in-subdir/power-cut/data", OPEN_CREATES),
    ("create-in-subdir/torn-sector/data", OPEN_CREATES),
    ("create-in-subdir/read-error/data", OPEN_CREATES),
    ("dir-grows-past-a-sector/power-cut/data", OPEN_CREATES),
    ("dir-grows-past-a-sector/torn-sector/data", OPEN_CREATES),
    ("dir-grows-past-a-sector/read-error/data", OPEN_CREATES),
    ("overwrite-in-place/bit-flip/data", NO_DATA_CRC),
];

/// A cut in this scenario may leave its new file there, and empty.
pub fn creates_at_open(scenario: &str) -> bool {
    let case = std::format!("{scenario}/power-cut/data");
    EXPECTED_FAIL.contains(&(case.as_str(), OPEN_CREATES))
}

#[test]
fn lfs_suite() {
    let results: Vec<Result1> = super::fat::run_all::<Lfs>();
    let fails: BTreeMap<_, _> = results.iter().filter_map(|(n, r)| r.as_ref().err().map(|e| (n.as_str(), e))).collect();
    println!("LittleFS: {} cases, {} fail", results.len(), fails.len());
    for (n, r) in &results {
        match r {
            Ok(()) => println!("  pass  {n}"),
            Err(e) => println!("  FAIL  {n}  {e}"),
        }
    }
    let full = std::env::var_os("LICHEN_FS_FULL_SWEEP").is_some();
    let mut expected: BTreeMap<&str, &str> = EXPECTED_FAIL.iter().copied().collect();
    if full {
        expected.extend(EXPECTED_FAIL_FULL_ONLY.iter().copied());
    }
    let sampled_only = |n: &str| !full && EXPECTED_FAIL_FULL_ONLY.iter().any(|(c, _)| *c == n);
    let mut problems: Vec<String> = Vec::new();
    for (name, r) in &results {
        match (r, expected.get(name.as_str())) {
            (Err(e), None) if !sampled_only(name) => problems.push(std::format!("unexpected failure {name}: {e}")),
            (Ok(()), Some(why)) => problems.push(std::format!("{name} now passes (listed as: {why}): remove it")),
            _ => {}
        }
    }
    for name in expected.keys() {
        if !results.iter().any(|(n, _)| n == name) {
            problems.push(std::format!("expected-fail case {name} does not exist"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
