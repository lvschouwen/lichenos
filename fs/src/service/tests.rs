//! #968: one write request fills at most `GAP_MAX` behind the end of its file, on both formats.
use super::*;
use crate::robust::disk::Disk;
use crate::{format_hybrid, HybridBackend, HybridToken};

const SECTORS: usize = 80 * 1024;
type Svc<'m> = FsService<'m, HybridBackend<'m, Disk, 4>, 4>;

/// A card with an 8 MiB system partition, and `f` for a file on each format.
fn on_both(f: impl Fn(&mut Svc<'_>, &Capability, &Disk, &str)) {
    for path in ["/data/x", "/x"] {
        let disk = Disk::blank(SECTORS);
        format_hybrid(disk.clone(), 16 * 1024).unwrap();
        let mut token = HybridToken::new();
        let mut v = Svc::mount(disk.clone(), &mut token).unwrap();
        let cap = v.grant("/", Rights::READ_WRITE).unwrap();
        f(&mut v, &cap, &disk, path);
    }
}

fn size(v: &mut Svc<'_>, cap: &Capability, path: &str) -> u64 {
    v.stat(cap, path).unwrap().size
}

#[test]
fn a_write_far_past_the_end_is_refused_and_writes_nothing() {
    on_both(|v, cap, disk, path| {
        let h = v.open(cap, path, OpenMode::Create).unwrap();
        assert_eq!(v.write(cap, h, b"abc"), Ok(3));
        v.sync().unwrap();
        let before = disk.writes();
        for far in [3 + GAP_MAX + 1, 4 << 20, 900 << 20] {
            // the seek alone stays allowed, and says where it is
            assert_eq!(v.seek(cap, h, SeekFrom::Start(far)), Ok(far), "{path}");
            assert_eq!(v.write(cap, h, b"d"), Err(FsError::TooFar), "{path} {far}");
            // again: the refusal is not a one-off
            assert_eq!(v.write(cap, h, b"d"), Err(FsError::TooFar), "{path} {far}");
            assert_eq!(v.seek(cap, h, SeekFrom::Current(0)), Ok(far), "the position is where it was");
        }
        assert_eq!(disk.writes(), before, "{path}");
        // the handle still works
        assert_eq!(v.seek(cap, h, SeekFrom::End(0)), Ok(3));
        assert_eq!(v.write(cap, h, b"d"), Ok(1));
        v.close(cap, h).unwrap();
        assert_eq!(size(v, cap, path), 4);
    });
}

#[test]
fn a_gap_up_to_the_limit_reads_as_zeros() {
    on_both(|v, cap, _, path| {
        let h = v.open(cap, path, OpenMode::Create).unwrap();
        v.write(cap, h, b"abc").unwrap();
        v.seek(cap, h, SeekFrom::Current(GAP_MAX as i64)).unwrap();
        assert_eq!(v.write(cap, h, b"d"), Ok(1), "{path}");
        v.close(cap, h).unwrap();
        assert_eq!(size(v, cap, path), 3 + GAP_MAX + 1);
        let h = v.open(cap, path, OpenMode::Read).unwrap();
        let mut buf = [1u8; 8];
        assert_eq!(v.read(cap, h, &mut buf), Ok(8));
        assert_eq!(&buf, b"abc\0\0\0\0\0");
    });
}

/// LittleFS fills the gap on an append handle too when its position is past the end.
#[test]
fn an_append_handle_has_the_same_limit() {
    on_both(|v, cap, _, path| {
        let h = v.open(cap, path, OpenMode::Append).unwrap();
        v.write(cap, h, b"abc").unwrap();
        v.seek(cap, h, SeekFrom::Start(900 << 20)).unwrap();
        assert_eq!(v.write(cap, h, b"d"), Err(FsError::TooFar), "{path}");
        v.seek(cap, h, SeekFrom::Start(0)).unwrap();
        assert_eq!(v.write(cap, h, b"d"), Ok(1), "{path}");
        v.close(cap, h).unwrap();
        assert_eq!(size(v, cap, path), 4, "before the end it appends");
    });
}

/// A second handle empties the file the first is far into: on FAT they share the size, on LittleFS each handle has its own
/// until it closes.
#[test]
fn a_file_emptied_through_another_handle_counts_as_a_gap() {
    on_both(|v, cap, disk, path| {
        let far = v.open(cap, path, OpenMode::Create).unwrap();
        let n = 4 * GAP_MAX;
        for _ in 0..n / 1024 {
            v.write(cap, far, &[7; 1024]).unwrap();
        }
        let other = v.open(cap, path, OpenMode::Create).unwrap();
        // LittleFS: the handle still has its 256 KiB, so there is no gap and nothing to fill
        let want = if path == "/x" { Err(FsError::TooFar) } else { Ok(1) };
        let before = disk.writes();
        assert_eq!(v.write(cap, far, b"d"), want, "{path}");
        assert_eq!(disk.writes(), before, "{path}: the byte waits in a buffer, no zeros went out");
        v.close(cap, other).unwrap();
    });
}

#[test]
fn a_file_cut_short_behind_the_position_counts_as_a_gap() {
    on_both(|v, cap, _, path| {
        let h = v.open(cap, path, OpenMode::Create).unwrap();
        for _ in 0..=GAP_MAX / 1024 {
            v.write(cap, h, &[7; 1024]).unwrap();
        }
        v.truncate(cap, h, 0).unwrap();
        let at = v.seek(cap, h, SeekFrom::Current(0)).unwrap();
        // an engine may take the position back with the size: then there is no gap
        let want = if at > GAP_MAX { Err(FsError::TooFar) } else { Ok(1) };
        assert_eq!(v.write(cap, h, b"d"), want, "{path} {at}");
    });
}
mod steps;
