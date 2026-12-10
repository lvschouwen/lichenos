//! Format interop with upstream C littlefs v2.11.3 (#840): the Rust backend and the C implementation read and write
//! each other's volumes. Host-only and ignored by default: it needs the C tool built by `tools/lfs-oracle/run.sh`
//! (`LICHEN_LFS_ORACLE=<binary>`). The image is a sparse file of 1 GiB (the size class of the system partition).
//!
//! Rust writes, C verifies; C mutates, Rust verifies; Rust mutates again, C verifies; C formats and populates a fresh
//! image, Rust verifies; and a negative control: a manifest that is wrong in one byte of content must fail in C.

use crate::{Backend, BlockDevice, BlockError, DirEntry, FileKind, LfsBackend, MountToken, OpenMode, SECTOR};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;
use std::{format, println};

const BLOCKS: u64 = 262_144; // 1 GiB of 4096-byte blocks

struct FileDisk(File);

impl BlockDevice for FileDisk {
    fn sector_count(&self) -> u64 {
        BLOCKS * 8
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_exact_at(buf, lba * SECTOR as u64).map_err(|_| BlockError::Io)
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        self.0.write_all_at(buf, lba * SECTOR as u64).map_err(|_| BlockError::Io)
    }
}

/// The content of a file, a function of (seed, offset): the same pattern as `oracle.c`.
fn pat(seed: u8, off: u64) -> u8 {
    (((off & 255) * 31 + u64::from(seed) + (off >> 8)) & 255) as u8
}

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Dir,
    File { size: u64, seed: u8 },
}
type Model = BTreeMap<String, Entry>;

#[derive(Clone)]
enum Op {
    Mkdir(&'static str),
    Put(String, u64, u8),
    Append(&'static str, u64, u8),
    Rm(&'static str),
    Mv(&'static str, &'static str),
}

fn script(ops: &[Op]) -> String {
    ops.iter()
        .map(|o| match o {
            Op::Mkdir(p) => format!("mkdir {p}\n"),
            Op::Put(p, n, s) => format!("put {p} {n} {s}\n"),
            Op::Append(p, n, s) => format!("append {p} {n} {s}\n"),
            Op::Rm(p) => format!("rm {p}\n"),
            Op::Mv(a, b) => format!("mv {a} {b}\n"),
        })
        .collect()
}

fn manifest(m: &Model) -> String {
    m.iter()
        .map(|(p, e)| match e {
            Entry::Dir => format!("d {p}\n"),
            Entry::File { size, seed } => format!("f {p} {size} {seed}\n"),
        })
        .collect()
}

/// An append continues the pattern of its seed from the current size; the model keeps one seed per file, so an append
/// must use the file's own seed.
fn model_apply(m: &mut Model, op: &Op) {
    match op {
        Op::Mkdir(p) => {
            m.insert((*p).into(), Entry::Dir);
        }
        Op::Put(p, size, seed) => {
            m.insert(p.clone(), Entry::File { size: *size, seed: *seed });
        }
        Op::Append(p, n, seed) => match m.get_mut(*p) {
            Some(Entry::File { size, seed: s }) => {
                assert_eq!(*s, *seed, "an append keeps the file's seed");
                *size += n;
            }
            other => panic!("append to {p}: {other:?}"),
        },
        Op::Rm(p) => {
            m.remove(*p);
        }
        Op::Mv(a, b) => {
            let moved: Vec<_> = m.keys().filter(|k| *k == a || k.starts_with(&format!("{a}/"))).cloned().collect();
            for k in moved {
                let e = m.remove(&k).unwrap();
                m.insert(format!("{b}{}", &k[a.len()..]), e);
            }
        }
    }
}

fn write_pattern(b: &mut LfsBackend<'_, FileDisk, 4>, path: &str, from: u64, size: u64, seed: u8, mode: OpenMode) {
    let f = b.open(path, mode).unwrap();
    let mut done = 0u64;
    while done < size {
        let n = (size - done).min(3000);
        let chunk: Vec<u8> = (0..n).map(|i| pat(seed, from + done + i)).collect();
        assert_eq!(b.write(&f, &chunk).unwrap() as u64, n);
        done += n;
    }
    b.close(f).unwrap();
}

fn rust_apply(b: &mut LfsBackend<'_, FileDisk, 4>, m: &Model, op: &Op) {
    match op {
        Op::Mkdir(p) => b.mkdir(p).unwrap(),
        Op::Put(p, n, s) => write_pattern(b, p, 0, *n, *s, OpenMode::Create),
        Op::Append(p, n, s) => {
            let Some(Entry::File { size, .. }) = m.get(*p) else { panic!("append to {p}") };
            write_pattern(b, p, *size, *n, *s, OpenMode::Append);
        }
        Op::Rm(p) => b.remove(p).unwrap(),
        Op::Mv(a, c) => b.rename(a, c).unwrap(),
    }
}

/// The tree on the volume against the model: same paths, kinds, sizes and bytes.
fn rust_verify(b: &mut LfsBackend<'_, FileDisk, 4>, want: &Model) -> Result<(), String> {
    let mut seen: Model = Model::new();
    let mut todo = vec![String::from("/")];
    while let Some(dir) = todo.pop() {
        let mut cursor = 0;
        loop {
            let mut out = [DirEntry::EMPTY; 16];
            let r = b.readdir(&dir, cursor, &mut out).map_err(|e| format!("readdir {dir}: {e:?}"))?;
            for e in &out[..r.count] {
                let path = if dir == "/" { format!("/{}", e.name()) } else { format!("{dir}/{}", e.name()) };
                if e.kind == FileKind::Dir {
                    todo.push(path.clone());
                    seen.insert(path, Entry::Dir);
                } else {
                    seen.insert(path.clone(), file_entry(b, &path, e.size, want)?);
                }
            }
            match r.next {
                Some(n) => cursor = n,
                None => break,
            }
        }
    }
    if &seen != want {
        return Err(format!("tree differs\n got  {seen:?}\n want {want:?}"));
    }
    Ok(())
}

fn file_entry(b: &mut LfsBackend<'_, FileDisk, 4>, path: &str, size: u64, want: &Model) -> Result<Entry, String> {
    let Some(Entry::File { seed, .. }) = want.get(path) else { return Ok(Entry::File { size, seed: 0 }) };
    let f = b.open(path, OpenMode::Read).map_err(|e| format!("open {path}: {e:?}"))?;
    let (mut off, mut buf) = (0u64, vec![0u8; 3000]);
    loop {
        let n = b.read(&f, &mut buf).map_err(|e| format!("read {path}: {e:?}"))?;
        if n == 0 {
            break;
        }
        if let Some(i) = (0..n).find(|&i| buf[i] != pat(*seed, off + i as u64)) {
            return Err(format!("{path}: byte {} differs", off + i as u64));
        }
        off += n as u64;
    }
    b.close(f).unwrap();
    if off != size {
        return Err(format!("{path}: listed {size}, read {off}"));
    }
    Ok(Entry::File { size, seed: *seed })
}

fn c_tool(img: &Path, verb: &str, input: &str) -> (bool, String) {
    let tool = std::env::var("LICHEN_LFS_ORACLE").expect("LICHEN_LFS_ORACLE: run tools/lfs-oracle/run.sh");
    let mut child = Command::new(tool)
        .args([img.to_str().unwrap(), &BLOCKS.to_string(), verb])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("oracle runs");
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let o = child.wait_with_output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    (o.status.success(), text)
}

fn rust_session(img: &Path, f: impl FnOnce(&mut LfsBackend<'_, FileDisk, 4>)) {
    let dev = FileDisk(std::fs::OpenOptions::new().read(true).write(true).open(img).unwrap());
    let mut token = MountToken::new();
    let mut b = LfsBackend::<FileDisk, 4>::mount(dev, &mut token).expect("Rust mounts the image");
    f(&mut b);
    b.unmount().expect("unmount");
}

fn sparse_image(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("lichen-lfs-oracle-{}-{name}.img", std::process::id()));
    File::create(&path).unwrap().set_len(BLOCKS * 4096).unwrap();
    path
}

fn first() -> Vec<Op> {
    let long = format!("/a/{}", "n".repeat(100));
    vec![
        Op::Mkdir("/a"),
        Op::Mkdir("/a/b"),
        Op::Mkdir("/c"),
        Op::Put("/a/tiny".into(), 10, 1),
        Op::Put("/a/empty".into(), 0, 2),
        Op::Put("/a/b/mid".into(), 5000, 3),
        Op::Put("/c/big".into(), 70_000, 4),
        Op::Put(long, 600, 5),
        Op::Put("/top".into(), 513, 6),
    ]
}

/// What the C side does to a volume Rust wrote: removes, appends, a directory rename, a new nested tree, a 200 KB file.
fn second() -> Vec<Op> {
    vec![
        Op::Rm("/a/tiny"),
        Op::Append("/c/big", 30_000, 4),
        Op::Append("/top", 5000, 6),
        Op::Mv("/a/b", "/c/moved"),
        Op::Mkdir("/c/n1"),
        Op::Mkdir("/c/n1/n2"),
        Op::Put("/c/n1/n2/deep".into(), 1200, 7),
        Op::Put("/c/huge".into(), 200_000, 8),
        Op::Mv("/top", "/c/top2"),
    ]
}

fn third() -> Vec<Op> {
    vec![
        Op::Rm("/c/huge"),
        Op::Put("/a/again".into(), 9000, 9),
        Op::Append("/c/top2", 700, 6),
        Op::Mkdir("/z"),
        Op::Mv("/a/again", "/z/again"),
    ]
}

#[test]
#[ignore = "needs the C oracle: tools/lfs-oracle/run.sh"]
fn lfs_c_oracle() {
    let img = sparse_image("a");
    crate::format_lfs(FileDisk(File::options().read(true).write(true).open(&img).unwrap())).unwrap();
    let mut model = Model::new();

    // 1. Rust writes, C verifies.
    rust_session(&img, |b| {
        for op in first() {
            rust_apply(b, &model, &op);
            model_apply(&mut model, &op);
        }
    });
    let (ok, text) = c_tool(&img, "verify", &manifest(&model));
    assert!(ok, "C rejects the Rust-written volume:\n{text}");
    println!("1. {}", text.trim());

    // Negative control: a manifest with one wrong seed must be refused.
    let mut wrong = model.clone();
    wrong.insert("/c/big".into(), Entry::File { size: 70_000, seed: 99 });
    let (ok, text) = c_tool(&img, "verify", &manifest(&wrong));
    assert!(!ok && text.contains("MISMATCH /c/big"), "the oracle accepted a wrong manifest:\n{text}");

    // 2. C mutates, Rust verifies.
    let (ok, text) = c_tool(&img, "apply", &script(&second()));
    assert!(ok, "C could not apply the script to the Rust-written volume:\n{text}");
    for op in second() {
        model_apply(&mut model, &op);
    }
    rust_session(&img, |b| rust_verify(b, &model).unwrap_or_else(|e| panic!("Rust rejects the C-mutated volume: {e}")));
    println!("2. Rust reads what C changed: {} entries", model.len());

    // 3. Rust mutates again, C verifies.
    rust_session(&img, |b| {
        for op in third() {
            rust_apply(b, &model, &op);
            model_apply(&mut model, &op);
        }
    });
    let (ok, text) = c_tool(&img, "verify", &manifest(&model));
    assert!(ok, "C rejects the volume after Rust's second round:\n{text}");
    println!("3. {}", text.trim());

    // 4. C formats and populates a fresh image, Rust verifies.
    let fresh = sparse_image("b");
    let (ok, text) = c_tool(&fresh, "format", "");
    assert!(ok, "{text}");
    let (ok, text) = c_tool(&fresh, "apply", &script(&first()));
    assert!(ok, "{text}");
    let mut fresh_model = Model::new();
    for op in first() {
        model_apply(&mut fresh_model, &op);
    }
    rust_session(&fresh, |b| rust_verify(b, &fresh_model).unwrap_or_else(|e| panic!("Rust rejects the C volume: {e}")));
    println!("4. Rust reads a C-formatted volume: {} entries", fresh_model.len());
    std::fs::remove_file(&img).unwrap();
    std::fs::remove_file(&fresh).unwrap();
}
