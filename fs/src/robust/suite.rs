//! The volume facade, the scenarios and the properties. Backend-agnostic: everything goes through [`Kind`] and the
//! `Backend` seam; nothing here names an engine.

use super::disk::Disk;
use crate::{Backend, Capability, FileKind, FsError, FsService, MountError, OpenMode, Rights};
use crate::{DirEntry, SeekFrom, SECTOR};
use std::collections::BTreeMap;
use std::format;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

/// The medium size of every case: FAT16 for the FAT run, small enough that cloning it per fault point is cheap.
pub const SECTORS: usize = 8192;

/// A backend under test.
pub trait Kind {
    /// The mount token's type, apart from `B<'m>` so it cannot mention the mount's lifetime.
    type Tok: Default + 'static;
    type B<'m>: Backend<'m, 4, Dev = Disk, Token = Self::Tok>;
    fn format(disk: Disk) -> Result<(), FsError>;
}

/// What a case does to a mounted volume (always as the whole-volume capability).
pub trait Ops {
    fn put(&mut self, path: &str, data: &[u8]) -> Result<(), FsError>;
    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), FsError>;
    fn overwrite(&mut self, path: &str, at: u64, data: &[u8]) -> Result<(), FsError>;
    fn truncate(&mut self, path: &str, len: u64) -> Result<(), FsError>;
    fn get(&mut self, path: &str) -> Result<Vec<u8>, FsError>;
    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError>;
    fn remove(&mut self, path: &str) -> Result<(), FsError>;
    fn mkdir(&mut self, path: &str) -> Result<(), FsError>;
    fn list(&mut self, path: &str) -> Result<Vec<(String, FileKind, u64)>, FsError>;
    fn sync(&mut self) -> Result<(), FsError>;
    /// The read-only Check (#836): must not write.
    fn check(&mut self, deep: bool) -> crate::CheckReport;
}

struct Vol<'a, 'm, B: Backend<'m, 4>> {
    fs: &'a mut FsService<'m, B, 4>,
    cap: Capability,
}

/// Bytes moved per request: more than a sector, less than a cluster boundary-friendly size.
const CHUNK: usize = 700;
/// Requests of one loop before the facade calls it a loop.
const LOOP_CAP: usize = 100_000;

impl<'m, B: Backend<'m, 4>> Vol<'_, 'm, B> {
    fn write_all(&mut self, h: crate::FileHandle, data: &[u8]) -> Result<(), FsError> {
        for part in data.chunks(CHUNK) {
            let mut left = part;
            let mut guard = 0;
            while !left.is_empty() {
                let n = self.fs.write(&self.cap, h, left)?;
                guard += 1;
                if n == 0 || n > left.len() || guard > LOOP_CAP {
                    return Err(FsError::Io);
                }
                left = &left[n..];
            }
        }
        Ok(())
    }

    /// Opens, runs `f`, and always closes (a failed op must not leak the slot); the first error wins.
    fn with_file(
        &mut self,
        path: &str,
        mode: OpenMode,
        f: impl FnOnce(&mut Self, crate::FileHandle) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        let h = self.fs.open(&self.cap, path, mode)?;
        let r = f(self, h);
        let c = self.fs.close(&self.cap, h);
        r.and(c)
    }
}

impl<'m, B: Backend<'m, 4>> Ops for Vol<'_, 'm, B> {
    fn put(&mut self, path: &str, data: &[u8]) -> Result<(), FsError> {
        self.with_file(path, OpenMode::Create, |v, h| v.write_all(h, data))
    }
    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), FsError> {
        self.with_file(path, OpenMode::Append, |v, h| v.write_all(h, data))
    }
    fn overwrite(&mut self, path: &str, at: u64, data: &[u8]) -> Result<(), FsError> {
        self.with_file(path, OpenMode::Update, |v, h| {
            v.fs.seek(&v.cap, h, SeekFrom::Start(at))?;
            v.write_all(h, data)
        })
    }
    fn truncate(&mut self, path: &str, len: u64) -> Result<(), FsError> {
        self.with_file(path, OpenMode::Update, |v, h| v.fs.truncate(&v.cap, h, len))
    }
    fn get(&mut self, path: &str) -> Result<Vec<u8>, FsError> {
        let size = self.fs.stat(&self.cap, path)?.size;
        let mut out = Vec::new();
        self.with_file(path, OpenMode::Read, |v, h| {
            let mut buf = [0u8; CHUNK];
            for _ in 0..LOOP_CAP {
                let n = v.fs.read(&v.cap, h, &mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                out.extend_from_slice(&buf[..n.min(CHUNK)]);
            }
            Err(FsError::Io)
        })?;
        if out.len() as u64 != size {
            return Err(FsError::Corrupt); // stat and the bytes disagree
        }
        Ok(out)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        self.fs.rename(&self.cap, from, to)
    }
    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        self.fs.remove(&self.cap, path)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        self.fs.mkdir(&self.cap, path)
    }
    fn list(&mut self, path: &str) -> Result<Vec<(String, FileKind, u64)>, FsError> {
        let (mut out, mut cursor) = (Vec::new(), 0u64);
        let mut buf = [DirEntry::EMPTY; 4];
        for _ in 0..LOOP_CAP {
            let r = self.fs.readdir(&self.cap, path, cursor, &mut buf)?;
            out.extend(buf[..r.count].iter().map(|e| (e.name().to_string(), e.kind, e.size)));
            match r.next {
                Some(c) => cursor = c,
                None => return Ok(out),
            }
        }
        Err(FsError::Io)
    }
    fn sync(&mut self) -> Result<(), FsError> {
        self.fs.sync()
    }
    fn check(&mut self, deep: bool) -> crate::CheckReport {
        self.fs.check(deep)
    }
}

/// Mounts `disk` (a handle, so its bytes stay visible), runs `f` on the volume and drops it WITHOUT unmounting: the
/// power goes with the session. A failed mount reports why and `f` never runs.
pub fn session<K: Kind, R>(disk: &Disk, f: impl FnOnce(&mut dyn Ops) -> R) -> Result<R, MountError> {
    let mut token = K::Tok::default();
    let mut fs = FsService::<K::B<'_>, 4>::mount(disk.clone(), &mut token)?;
    let cap = fs.grant("/", Rights::READ_WRITE).map_err(MountError::Failed)?;
    let mut vol = Vol { fs: &mut fs, cap };
    Ok(f(&mut vol))
}

/// A node of a dumped tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Dir,
    File(Vec<u8>),
}
pub type Tree = BTreeMap<String, Node>;

/// Every path of the volume with its bytes. An error is a volume that mounts but cannot be read through.
pub fn dump(o: &mut dyn Ops) -> Result<Tree, String> {
    let mut tree = Tree::new();
    let mut todo = vec![String::from("/")];
    let mut seen = 0;
    while let Some(dir) = todo.pop() {
        seen += 1;
        if seen > 10_000 {
            return Err("directory walk does not end".into());
        }
        for (name, kind, size) in o.list(&dir).map_err(|e| format!("list {dir}: {e:?}"))? {
            let path = if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") };
            let node = match kind {
                FileKind::Dir => {
                    todo.push(path.clone());
                    Node::Dir
                }
                FileKind::File => {
                    let data = o.get(&path).map_err(|e| format!("read {path}: {e:?}"))?;
                    if data.len() as u64 != size {
                        return Err(format!("{path}: listed {size} bytes, read {}", data.len()));
                    }
                    Node::File(data)
                }
            };
            if tree.insert(path.clone(), node).is_some() {
                return Err(format!("{path} listed twice"));
            }
        }
    }
    Ok(tree)
}

pub fn pat(seed: u8, n: usize) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed).wrapping_add((i >> 8) as u8)).collect()
}

/// A named operation on a prepared volume. `op` does not sync; the harness does (the op's commit point).
pub struct Scenario {
    pub name: &'static str,
    pub setup: fn(&mut dyn Ops),
    pub op: fn(&mut dyn Ops),
    /// Groups of paths of which at least one must exist afterwards (an operation may not lose the data it moves).
    pub keep_one_of: &'static [&'static [&'static str]],
}

fn base(o: &mut dyn Ops) {
    let _ = o.put("/keep.txt", &pat(1, 1200));
    let _ = o.mkdir("/d");
    let _ = o.put("/d/x.bin", &pat(2, 2500));
    let _ = o.sync();
}

fn dir_full(o: &mut dyn Ops) {
    base(o);
    for i in 0..15 {
        let _ = o.put(&format!("/d/f{i:02}.txt"), &pat(i as u8, 40));
    }
    let _ = o.sync();
}

fn with(o: &mut dyn Ops, path: &str, n: usize, seed: u8) {
    base(o);
    let _ = o.put(path, &pat(seed, n));
    let _ = o.sync();
}

macro_rules! scenario {
    ($name:literal, $setup:expr, $op:expr) => {
        scenario!($name, $setup, $op, &[])
    };
    ($name:literal, $setup:expr, $op:expr, $keep:expr) => {
        Scenario { name: $name, setup: $setup, op: $op, keep_one_of: $keep }
    };
}

pub const SCENARIOS: &[Scenario] = &[
    scenario!("create-small", base, |o| {
        let _ = o.put("/new.txt", &pat(9, 100));
    }),
    scenario!("create-multi-cluster", base, |o| {
        let _ = o.put("/big.bin", &pat(9, 30_000));
    }),
    scenario!("create-in-subdir", base, |o| {
        let _ = o.put("/d/new.txt", &pat(9, 3000));
    }),
    scenario!("dir-grows-past-a-sector", dir_full, |o| {
        for i in 0..4 {
            let _ = o.put(&format!("/d/g{i}.txt"), &pat(i, 40));
        }
    }),
    scenario!("overwrite-in-place", |o| with(o, "/f.bin", 3000, 3), |o| {
        let _ = o.overwrite("/f.bin", 1000, &pat(77, 1400));
    }),
    scenario!("replace-file", |o| with(o, "/f.bin", 5000, 3), |o| {
        let _ = o.put("/f.bin", &pat(78, 7000));
    }),
    scenario!("append", |o| with(o, "/log.txt", 2000, 4), |o| {
        let _ = o.append("/log.txt", &pat(79, 1500));
    }),
    scenario!("truncate-shrink", |o| with(o, "/f.bin", 10_000, 5), |o| {
        let _ = o.truncate("/f.bin", 100);
    }),
    scenario!(
        "rename-same-dir",
        |o| with(o, "/a.txt", 1500, 6),
        |o| {
            let _ = o.rename("/a.txt", "/b.txt");
        },
        &[&["/a.txt", "/b.txt"]]
    ),
    scenario!(
        "rename-across-dirs",
        |o| with(o, "/a.txt", 1500, 6),
        |o| {
            let _ = o.rename("/a.txt", "/d/a.txt");
        },
        &[&["/a.txt", "/d/a.txt"]]
    ),
    scenario!(
        "rename-over-existing",
        |o| {
            with(o, "/a.txt", 1500, 6);
            let _ = o.put("/b.txt", &pat(7, 900));
            let _ = o.sync();
        },
        |o| {
            let _ = o.rename("/a.txt", "/b.txt");
        },
        &[&["/b.txt"]]
    ),
    scenario!("remove-file", |o| with(o, "/f.bin", 4000, 8), |o| {
        let _ = o.remove("/f.bin");
    }),
    scenario!("mkdir", base, |o| {
        let _ = o.mkdir("/e");
    }),
    scenario!(
        "remove-empty-dir",
        |o| {
            base(o);
            let _ = o.mkdir("/e");
            let _ = o.sync();
        },
        |o| {
            let _ = o.remove("/e");
        }
    ),
];

/// What a power cycle may leave of `old -> new`: per path, exactly the old or the new node, nothing else.
pub fn old_or_new(old: &Tree, new: &Tree, got: &Tree, keep: &[&[&str]]) -> Result<(), String> {
    for (p, node) in got {
        let (o, n) = (old.get(p), new.get(p));
        if Some(node) != o && Some(node) != n {
            return Err(match node {
                Node::Dir => format!("{p}: a directory that was neither before nor after"),
                Node::File(d) => format!("{p}: {} bytes that are neither the old nor the new content", d.len()),
            });
        }
    }
    for p in old.keys().filter(|p| new.contains_key(*p)) {
        if !got.contains_key(p) {
            return Err(format!("{p}: untouched by the operation but gone"));
        }
    }
    for group in keep {
        if !group.iter().any(|p| got.contains_key(*p)) {
            return Err(format!("the data of {group:?} is in none of those paths"));
        }
    }
    Ok(())
}

/// Runs `f`, turning a panic into an error string.
pub fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|p| {
        let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_string()));
        format!("panicked: {}", msg.unwrap_or_default())
    })
}

/// `n` points of `0..total`, all of them with `LICHEN_FS_FULL_SWEEP`, else the first and last few and an even spread.
pub fn points(total: usize, cap: usize) -> Vec<usize> {
    if total <= cap || std::env::var_os("LICHEN_FS_FULL_SWEEP").is_some() {
        return (0..total).collect();
    }
    let mut v: Vec<usize> =
        (0..3).chain(total - 3..total).chain((0..cap - 6).map(|i| 3 + i * (total - 6) / (cap - 6))).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// One fault applied to a fresh copy of the prepared volume.
pub enum Fault {
    Cut(usize),
    /// A cut that leaves any part of the run it falls in: the write, and a seed.
    CutInRun(usize, u64),
    Tear(usize),
    ReadErr(usize),
    Flip(usize),
}

impl Fault {
    pub fn apply(&self, d: &Disk) {
        match *self {
            Self::Cut(n) => d.cut_after(n),
            Self::CutInRun(n, seed) => d.cut_in_run(n, seed),
            Self::Tear(n) => d.tear_at(n),
            Self::ReadErr(n) => d.fail_read(n),
            Self::Flip(n) => d.flip_on_read(n, n * 37 + 11, 1 << (n % 8)),
        }
    }
    pub fn label(&self) -> String {
        match self {
            Self::Cut(n) => format!("cut after write {n}"),
            Self::CutInRun(n, seed) => format!("cut in the run of write {n}, seed {seed}"),
            Self::Tear(n) => format!("tear write {n}"),
            Self::ReadErr(n) => format!("read {n} fails"),
            Self::Flip(n) => format!("bit flip in read {n}"),
        }
    }
}

/// The two verdicts of one fault point (the two properties are reported apart).
pub struct Point {
    /// Mount reports ok or corruption, never panics or loops, and a failed mount leaves the bytes alone.
    pub mounts: Result<(), String>,
    /// Committed data survives; the uncommitted operation is old or new, never garbage.
    pub data: Result<(), String>,
}

/// A formatted volume with the scenario's setup committed, and the trees before and after its operation.
pub struct Prepared {
    pub image: Disk,
    pub old: Tree,
    pub new: Tree,
    /// Sector writes and reads of the fault-free `op` session (mount, op, sync).
    pub writes: usize,
    pub reads: usize,
}

pub fn prepare<K: Kind>(sc: &Scenario) -> Prepared {
    let image = Disk::blank(SECTORS);
    K::format(image.clone()).expect("format");
    session::<K, _>(&image, |o| (sc.setup)(o)).expect("setup mounts");
    let old = session::<K, _>(&image, |o| dump(o)).expect("mounts").expect("dumps");
    let run = image.fork();
    session::<K, _>(&run, |o| {
        (sc.op)(o);
        let _ = o.sync();
    })
    .expect("op session mounts");
    let new = session::<K, _>(&run, |o| dump(o)).expect("mounts").expect("dumps");
    Prepared { image, old, new, writes: run.writes(), reads: run.reads() }
}

/// Applies `fault`, runs the operation, cuts the power, mounts again and judges.
pub fn point<K: Kind>(sc: &Scenario, p: &Prepared, fault: &Fault) -> Point {
    point_by::<K>(sc, p, fault, |t| old_or_new(&p.old, &p.new, t, sc.keep_one_of))
}

/// `point` with a verdict of its own on what is there afterwards.
pub fn point_by<K: Kind>(
    sc: &Scenario,
    p: &Prepared,
    fault: &Fault,
    verdict: impl FnOnce(&Tree) -> Result<(), String>,
) -> Point {
    let disk = p.image.fork();
    fault.apply(&disk);
    let ran = guarded(|| {
        let _ = session::<K, _>(&disk, |o| {
            (sc.op)(o);
            let _ = o.sync();
        });
    });
    if let Err(e) = ran {
        return Point { mounts: Err(format!("during the operation: {e}")), data: Ok(()) };
    }
    if disk.runaway() {
        return Point { mounts: Err("the operation does not end (runaway device traffic)".into()), data: Ok(()) };
    }
    let after = disk.fork(); // the power cycle: bytes stay, faults go
    let before = after.image();
    let got = guarded(|| session::<K, _>(&after, |o| dump(o)));
    if after.runaway() {
        return Point { mounts: Err("the mount does not end (runaway device traffic)".into()), data: Ok(()) };
    }
    judge(got, &after, &before, verdict)
}

/// The verdicts for a mount-and-dump result.
pub fn judge(
    got: Result<Result<Result<Tree, String>, MountError>, String>,
    disk: &Disk,
    before: &[u8],
    verdict: impl FnOnce(&Tree) -> Result<(), String>,
) -> Point {
    match got {
        Err(panic) => Point { mounts: Err(panic.clone()), data: Err(panic) },
        Ok(Err(MountError::Corrupt | MountError::Blank | MountError::Foreign)) => Point {
            mounts: if disk.image() == before { Ok(()) } else { Err("a failed mount wrote to the volume".into()) },
            data: Err("the volume no longer mounts (reported corrupt)".into()),
        },
        Ok(Err(MountError::Failed(e))) => Point {
            mounts: Err(format!("mount failed with {e:?}, not a corruption report")),
            data: Err(format!("mount failed: {e:?}")),
        },
        Ok(Ok(Err(e))) => Point { mounts: Ok(()), data: Err(format!("mounts but cannot be read through: {e}")) },
        Ok(Ok(Ok(tree))) => Point { mounts: Ok(()), data: verdict(&tree) },
    }
}

/// Collects the points of one sweep into one verdict: the first failure and how many.
#[derive(Default)]
pub struct Sweep {
    total: usize,
    fails: Vec<String>,
}

impl Sweep {
    pub fn add(&mut self, label: &str, r: Result<(), String>) {
        self.total += 1;
        if let Err(e) = r {
            self.fails.push(format!("{label}: {e}"));
        }
    }
    pub fn verdict(self) -> Result<(), String> {
        match self.fails.first() {
            None => Ok(()),
            Some(first) => Err(format!("{}/{} points; first: {first}", self.fails.len(), self.total)),
        }
    }
}

/// A case's name and outcome.
pub type Result1 = (String, Result<(), String>);

/// Cut, torn-sector, read-error and bit-flip sweeps of every scenario: two verdicts each.
pub fn sweeps<K: Kind>(out: &mut Vec<Result1>) {
    for sc in SCENARIOS {
        let p = prepare::<K>(sc);
        let kinds: [(&str, Vec<Fault>); 4] = [
            ("power-cut", points(p.writes + 1, 40).into_iter().map(Fault::Cut).collect()),
            ("torn-sector", points(p.writes, 40).into_iter().map(Fault::Tear).collect()),
            ("read-error", points(p.reads, 40).into_iter().map(Fault::ReadErr).collect()),
            ("bit-flip", points(p.reads, 40).into_iter().map(Fault::Flip).collect()),
        ];
        for (kind, faults) in kinds {
            let (mut m, mut d) = (Sweep::default(), Sweep::default());
            for f in &faults {
                let r = point::<K>(sc, &p, f);
                m.add(&f.label(), r.mounts);
                d.add(&f.label(), r.data);
            }
            out.push((format!("{}/{kind}/mount", sc.name), m.verdict()));
            out.push((format!("{}/{kind}/data", sc.name), d.verdict()));
        }
    }
}

/// An unsynced operation followed by a reset: old or new, and the volume mounts.
pub fn reset_unsynced<K: Kind>(out: &mut Vec<Result1>) {
    let (mut m, mut d) = (Sweep::default(), Sweep::default());
    for sc in SCENARIOS {
        let p = prepare::<K>(sc);
        let disk = p.image.fork();
        let ran = guarded(|| {
            let _ = session::<K, _>(&disk, |o| (sc.op)(o));
        });
        let after = disk.fork();
        let before = after.image();
        let got = ran.and_then(|()| guarded(|| session::<K, _>(&after, |o| dump(o))));
        let r = judge(got, &after, &before, |t| old_or_new(&p.old, &p.new, t, sc.keep_one_of));
        m.add(sc.name, r.mounts);
        d.add(sc.name, r.data);
    }
    out.push(("reset-unsynced/mount".into(), m.verdict()));
    out.push(("reset-unsynced/data".into(), d.verdict()));
}

type Step = (&'static str, fn(&mut dyn Ops));

/// The chain's operations in order, for tests that need a populated volume.
pub const CHAIN_STEPS: [fn(&mut dyn Ops); 8] = {
    let mut v: [fn(&mut dyn Ops); 8] = [|_| (); 8];
    let mut i = 0;
    while i < 8 {
        v[i] = CHAIN[i].1;
        i += 1;
    }
    v
};

pub const CHAIN: &[Step] = &[
    ("mkdir", |o| {
        let _ = o.mkdir("/d");
    }),
    ("put", |o| {
        let _ = o.put("/d/a", &pat(1, 3000));
    }),
    ("put-second", |o| {
        let _ = o.put("/b", &pat(2, 700));
    }),
    ("rename-into-dir", |o| {
        let _ = o.rename("/b", "/d/b");
    }),
    ("append", |o| {
        let _ = o.append("/d/a", &pat(3, 600));
    }),
    ("truncate", |o| {
        let _ = o.truncate("/d/a", 100);
    }),
    ("remove", |o| {
        let _ = o.remove("/d/b");
    }),
    ("replace", |o| {
        let _ = o.put("/d/a", &pat(4, 4000));
    }),
];

/// A reset after every synced operation: the volume equals the fault-free model exactly.
pub fn reset_between_ops<K: Kind>(out: &mut Vec<Result1>) {
    let disk = Disk::blank(SECTORS);
    K::format(disk.clone()).expect("format");
    let model = disk.fork();
    let mut sweep = Sweep::default();
    for (name, step) in CHAIN {
        session::<K, _>(&model, |o| {
            step(o);
            let _ = o.sync();
        })
        .expect("model mounts");
        let want = session::<K, _>(&model, |o| dump(o)).expect("mounts").expect("dumps");
        let r = guarded(|| {
            session::<K, _>(&disk, |o| {
                step(o);
                let _ = o.sync();
            })
        })
        .and_then(|m| m.map_err(|e| format!("mount: {e:?}")))
        .and_then(|()| guarded(|| session::<K, _>(&disk, |o| dump(o))))
        .and_then(|m| m.map_err(|e| format!("remount: {e:?}")))
        .and_then(|t| t)
        .and_then(|got| if got == want { Ok(()) } else { Err("the volume differs from the model".to_string()) });
        sweep.add(name, r);
    }
    out.push(("reset-between-ops/synced-equals-model".into(), sweep.verdict()));
}

/// Metadata damage and unknown media: mount never panics or loops, a failed mount leaves the bytes untouched
/// (no auto-format, #836), and a volume that mounts can be walked and written without a panic.
pub fn metadata_damage<K: Kind>(out: &mut Vec<Result1>) {
    let base = Disk::blank(SECTORS);
    K::format(base.clone()).expect("format");
    session::<K, _>(&base, |o| {
        for (_, step) in CHAIN {
            step(o);
        }
        let _ = o.sync();
    })
    .expect("mounts");
    let mut seed = 0x1234_5678_9ABC_DEF1u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let (mut mounts, mut untouched) = (Sweep::default(), Sweep::default());
    for sector in points(96, 96) {
        for how in 0..5 {
            let victim = base.fork();
            let junk: Vec<u8> = (0..SECTOR).map(|_| next() as u8).collect();
            victim.poke(sector * SECTOR, |s| match how {
                0 => s.fill(0),
                1 => s.fill(0xFF),
                2 => s[(junk[0] as usize) % SECTOR] ^= 1 << (junk[1] % 8),
                3 => s.copy_from_slice(&junk[..s.len()]),
                _ => s[..SECTOR / 2].fill(0),
            });
            let before = victim.image();
            let label = format!("sector {sector} damage {how}");
            let r = guarded(|| {
                session::<K, _>(&victim, |o| {
                    let _ = dump(o);
                    let _ = o.put("/probe.bin", &pat(5, 3000));
                    let _ = o.get("/probe.bin");
                    let _ = o.mkdir("/probe-dir");
                    let _ = o.rename("/probe.bin", "/probe-dir/p");
                    let _ = o.remove("/d/a");
                    let _ = o.sync();
                })
            });
            match r {
                Err(e) => mounts.add(&label, Err(e)),
                Ok(m) => {
                    mounts.add(&label, if victim.runaway() { Err("runaway device traffic".into()) } else { Ok(()) });
                    if m.is_err() {
                        untouched.add(
                            &label,
                            if victim.image() == before { Ok(()) } else { Err("a failed mount wrote".into()) },
                        );
                    }
                }
            }
        }
    }
    out.push(("metadata-damage/mount-never-panics-or-loops".into(), mounts.verdict()));
    out.push(("metadata-damage/failed-mount-writes-nothing".into(), untouched.verdict()));
    unknown_media::<K>(out);
}

/// A blank or foreign medium reports `Blank` / `Foreign` and is not formatted by the mount.
fn unknown_media<K: Kind>(out: &mut Vec<Result1>) {
    let mut sweep = Sweep::default();
    let foreign = Disk::blank(SECTORS);
    foreign.poke(0, |s| s.copy_from_slice(&pat(9, SECTOR)));
    foreign.poke(SECTOR * 10, |s| s.fill(0xA5));
    for (name, disk, want) in
        [("blank", Disk::blank(SECTORS), MountError::Blank), ("foreign", foreign, MountError::Foreign)]
    {
        let before = disk.image();
        let r = guarded(|| session::<K, _>(&disk, |_| ()));
        let verdict = match r {
            Err(e) => Err(e),
            Ok(Ok(())) => Err("a blank or foreign medium mounted".to_string()),
            Ok(Err(e)) if e == want && disk.image() == before => Ok(()),
            Ok(Err(e)) if e == want => Err("the mount wrote to the medium".to_string()),
            Ok(Err(other)) => Err(format!("reported {other:?}, not {want:?}")),
        };
        sweep.add(name, verdict);
    }
    out.push(("unknown-media/reported-and-untouched".into(), sweep.verdict()));
}
