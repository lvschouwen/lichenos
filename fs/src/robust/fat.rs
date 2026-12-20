//! The suite on the FAT backend. `EXPECTED_FAIL` is FAT's recorded baseline (#835): the cases hadris-fat fails, each
//! with its reason. The run is strict both ways: an unlisted failure fails the test, and so does a listed case that
//! now passes (a better engine must shrink the list). Not bugs to fix in FAT; the numbers LittleFS (#830, #837) must beat.

use super::disk::Disk;
use super::suite::{self, Kind, Result1};
use crate::{FatBackend, FsError};
use std::collections::BTreeMap;
use std::println;
use std::string::String;
use std::vec::Vec;

pub struct Fat;

impl Kind for Fat {
    type Tok = crate::MountToken;
    type B<'m> = FatBackend<'m, Disk, 4>;
    fn format(disk: Disk) -> Result<(), FsError> {
        crate::format(disk)
    }
}

/// Cases that fail only at points the sampled sweep skips: expected to fail under `LICHEN_FS_FULL_SWEEP`, allowed
/// either way in the sampled run.
const EXPECTED_FAIL_FULL_ONLY: &[(&str, &str)] = &[(
    "create-multi-cluster/bit-flip/data",
    "no checksums: a flipped bit in a read directory/FAT sector is trusted and the file ends up with the wrong content",
)];

/// (case, why FAT fails it).
const EXPECTED_FAIL: &[(&str, &str)] = &[
    (
        "create-small/power-cut/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-small/torn-sector/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-small/read-error/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-multi-cluster/power-cut/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-multi-cluster/torn-sector/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-multi-cluster/read-error/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-in-subdir/power-cut/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-in-subdir/torn-sector/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-in-subdir/read-error/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "create-in-subdir/bit-flip/data",
        "no checksums: a flipped bit in a read directory/FAT sector is trusted and the file ends up with the wrong size or content",
    ),
    (
        "dir-grows-past-a-sector/power-cut/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "dir-grows-past-a-sector/torn-sector/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "dir-grows-past-a-sector/read-error/data",
        "the entry is created (size 0) before its data lands: after a cut or a failed request an empty file is visible, neither absent nor complete",
    ),
    (
        "dir-grows-past-a-sector/bit-flip/data",
        "no checksums: a flipped bit in a read directory/FAT sector is trusted and the file ends up with the wrong size or content",
    ),
    ("overwrite-in-place/power-cut/data", "an in-place overwrite is not atomic: sectors of old and new data mix"),
    ("overwrite-in-place/torn-sector/data", "an in-place overwrite is not atomic: sectors of old and new data mix"),
    ("overwrite-in-place/read-error/data", "an in-place overwrite is not atomic: sectors of old and new data mix"),
    (
        "overwrite-in-place/bit-flip/data",
        "no checksums: a flipped bit in a read directory/FAT sector is trusted and the file ends up with the wrong size or content",
    ),
    (
        "replace-file/power-cut/data",
        "Create truncates (frees the chain, size 0) before the new data lands: a cut shows an empty or partial file",
    ),
    (
        "replace-file/torn-sector/data",
        "Create truncates (frees the chain, size 0) before the new data lands: a cut shows an empty or partial file",
    ),
    (
        "replace-file/read-error/data",
        "Create truncates (frees the chain, size 0) before the new data lands: a cut shows an empty or partial file",
    ),
    (
        "replace-file/bit-flip/data",
        "no checksums: a flipped bit in a read directory/FAT sector is trusted and the file ends up with the wrong size or content",
    ),
    (
        "append/read-error/data",
        "a failed request leaves the size grown by the tail written so far: partial, neither old nor new",
    ),
    (
        "append/bit-flip/data",
        "no checksums: a flipped bit in a read directory/FAT sector is trusted and the file ends up with the wrong size or content",
    ),
    (
        "rename-over-existing/power-cut/data",
        "rename over an existing file is not atomic: the entry's size and chain disagree after a cut (listed size differs from the readable bytes)",
    ),
    (
        "rename-over-existing/torn-sector/data",
        "rename over an existing file is not atomic: the entry's size and chain disagree after a cut (listed size differs from the readable bytes)",
    ),
];

pub fn run_all<K: Kind>() -> Vec<Result1> {
    let mut out = Vec::new();
    suite::sweeps::<K>(&mut out);
    suite::reset_unsynced::<K>(&mut out);
    suite::reset_between_ops::<K>(&mut out);
    suite::metadata_damage::<K>(&mut out);
    super::never_writes::run::<K>(&mut out);
    out
}

/// The table of results, one line per case, for the issue text (`cargo test -p lichen-fs fat_baseline -- --nocapture`).
fn print(results: &[Result1]) {
    let fails: BTreeMap<_, _> = results.iter().filter_map(|(n, r)| r.as_ref().err().map(|e| (n.as_str(), e))).collect();
    println!("FAT baseline: {} cases, {} fail", results.len(), fails.len());
    for (n, r) in results {
        match r {
            Ok(()) => println!("  pass  {n}"),
            Err(e) => println!("  FAIL  {n}  {e}"),
        }
    }
}

#[test]
fn fat_baseline() {
    let results = run_all::<Fat>();
    print(&results);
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
