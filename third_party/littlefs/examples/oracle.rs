//! Raw-image CLI and benchmarks with the same interface as
//! `tools/lfs_baseline.c`, so `tools/compare.py` / `compare_io.py` can drive it.
use littlefs::{Attribute, Error, Filesystem, OpenFlags, SeekFrom, Storage, ram::RamStorage};
use std::{env, fs, process, time::Instant};

const BLOCK: u32 = 512;
type Flash<'a, const B: u32 = BLOCK, const NAMES: u32 = 255> = RamStorage<'a, B, 16, 16, 64, 32, 500, NAMES>;
type Lfs<'s, 'a> = Filesystem<'s, Flash<'a>, 4>;
type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

fn pattern(buf: &mut [u8], seed: u32) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ((i as u32).wrapping_mul(131).wrapping_add(seed.wrapping_mul(17)).wrapping_add(i as u32 >> 3) & 255) as u8;
    }
}

fn put<S: Storage>(fs: &Filesystem<'_, S>, path: &str, data: &[u8], append: bool) -> littlefs::Result<()> {
    let mode = if append { OpenFlags::APPEND } else { OpenFlags::TRUNC };
    let mut f = fs.open(path, OpenFlags::WRITE | OpenFlags::CREATE | mode)?;
    if f.write(data)? != data.len() {
        return Err(Error::Io);
    }
    f.close()
}

fn verify<S: Storage>(fs: &Filesystem<'_, S>, path: &str, expect: &[u8]) -> littlefs::Result<()> {
    let mut f = fs.open(path, OpenFlags::READ)?;
    verify_contents(expect, |buf| f.read(buf))?;
    f.close()
}

fn verify_contents(expect: &[u8], mut read: impl FnMut(&mut [u8]) -> littlefs::Result<usize>) -> littlefs::Result<()> {
    let mut buf = [0u8; 1024];
    let mut off = 0;
    while off < expect.len() {
        let n = buf.len().min(expect.len() - off);
        if read(&mut buf[..n])? != n || buf[..n] != expect[off..off + n] {
            return Err(Error::Corrupt);
        }
        off += n;
    }
    if read(&mut buf[..1])? != 0 {
        return Err(Error::Corrupt);
    }
    Ok(())
}

struct Totals {
    reads: u64,
    read_bytes: u64,
    progs: u64,
    prog_bytes: u64,
    erases: u64,
    syncs: u64,
}

impl Totals {
    fn new() -> Self {
        Totals { reads: 0, read_bytes: 0, progs: 0, prog_bytes: 0, erases: 0, syncs: 0 }
    }
    fn add(&mut self, s: littlefs::ram::Stats) {
        self.reads += s.reads;
        self.read_bytes += s.read_bytes;
        self.progs += s.progs;
        self.prog_bytes += s.prog_bytes;
        self.erases += s.erases;
        self.syncs += s.syncs;
    }
    fn json(&self) -> String {
        format!(
            "\"read_calls\":{},\"read_bytes\":{},\"prog_calls\":{},\"prog_bytes\":{},\"erase_calls\":{},\"erased_bytes\":{},\"sync_calls\":{}",
            self.reads,
            self.read_bytes,
            self.progs,
            self.prog_bytes,
            self.erases,
            self.erases * BLOCK as u64,
            self.syncs
        )
    }
}

fn bench(count: u32, iterations: u32, image: Option<&str>) -> AnyResult<()> {
    let mut img = vec![0u8; (BLOCK * count) as usize];
    let mut data = vec![0u8; 8192];
    let mut elapsed = 0.0;
    let mut total = Totals::new();
    let mut blocks = 0;
    for _ in 0..iterations {
        let mut flash = Flash::new(&mut img);
        let start = Instant::now();
        Lfs::format(&mut flash)?;
        {
            let fs = Lfs::mount(&mut flash)?;
            fs.create_dir("/data")?;
            for i in 0..32 {
                pattern(&mut data[..32], i);
                put(&fs, &format!("/data/small-{i:02}"), &data[..32], false)?;
            }
            for i in 0..4 {
                let path = format!("/data/large-{i}");
                pattern(&mut data, i + 100);
                put(&fs, &path, &data, false)?;
                verify(&fs, &path, &data)?;
            }
            for i in 0..32 {
                pattern(&mut data[..32], i);
                verify(&fs, &format!("/data/small-{i:02}"), &data[..32])?;
            }
            for i in 0..16 {
                fs.remove(&format!("/data/small-{i:02}"))?;
            }
            fs.rename("/data/large-0", "/renamed")?;
        }
        let fs = Lfs::mount(&mut flash)?;
        pattern(&mut data, 100);
        verify(&fs, "/renamed", &data)?;
        elapsed += start.elapsed().as_secs_f64();
        let flash = fs.unmount();
        let measured = flash.stats;
        let fs = Lfs::mount(flash)?;
        blocks = fs.used_blocks()?;
        fs.unmount();
        total.add(measured);
    }
    if let Some(path) = image {
        fs::write(path, &img)?;
    }
    println!(
        "{{\"implementation\":\"littlefs-rewrite\",\"workload\":\"v1\",\"iterations\":{iterations},\"block_size\":{BLOCK},\"block_count\":{count},\"read_size\":16,\"prog_size\":16,\"cache_size\":64,\"seconds\":{elapsed:.9},{},\"allocated_blocks\":{blocks},\"allocated_bytes\":{},\"sizeof_lfs\":{},\"sizeof_file\":{}}}",
        total.json(),
        blocks as u64 * BLOCK as u64,
        std::mem::size_of::<Lfs>(),
        std::mem::size_of::<littlefs::File<'static, 'static, Flash<'static>, 4>>()
    );
    Ok(())
}

fn random_word(s: &mut u32) -> u32 {
    *s ^= *s << 13;
    *s ^= *s >> 17;
    *s ^= *s << 5;
    *s
}

fn sample_reads(
    expect: &[u8], random: bool, mut read: impl FnMut(Option<u32>, &mut [u8]) -> littlefs::Result<()>,
) -> littlefs::Result<()> {
    let mut sample = [0; 32];
    let sample = &mut sample[..if random { 32 } else { 8 }];
    let mut rng = 0x12345678;
    for pos in (0..expect.len()).step_by(sample.len()) {
        let offset = if random { random_word(&mut rng) as usize % (expect.len() - sample.len() + 1) } else { pos };
        read(random.then_some(offset as u32), sample)?;
        if sample != &expect[offset..offset + sample.len()] { return Err(Error::Corrupt); }
    }
    Ok(())
}

fn bench_io(count: u32, iterations: u32, case: &str, image: Option<&str>) -> AnyResult<()> {
    let immutable = matches!(case, "immutable-sequential-read-8" | "immutable-random-read-32");
    let sequential_read = matches!(case, "sequential-read-8" | "immutable-sequential-read-8");
    let random_read = matches!(case, "random-read-32" | "immutable-random-read-32");
    let reading = sequential_read || random_read;
    let fragmented = case == "fragmented-64-buffered";
    let four = case == "four-writers-256-durable";
    let file_attrs = case == "file-attrs-256-durable";
    let names = ["/file", "/b", "/c", "/d"];
    let inline = case == "inline-overwrite-8-buffered";
    let overwrite = inline || case == "overwrite-64-buffered";
    let durable = matches!(case, "sequential-64-durable" | "append-256-durable");
    let append = matches!(case, "append-256-buffered" | "append-256-durable");
    if !reading && !fragmented && !four && !file_attrs && !overwrite && !durable && !append && case != "sequential-64-buffered" {
        return Err("unknown bench-io case".into());
    }
    let mut img = vec![0u8; (BLOCK * count) as usize];
    let mut expected = vec![0u8; if inline { 64 } else { 32768 }];
    let mut patch = [0u8; 64];
    let patch = &mut patch[..if inline { 8 } else { 64 }];
    let stride = if inline { 1 } else { 16 };
    let mut total = Totals::new();
    let mut elapsed = 0.0;
    let mut blocks = 0;
    for _ in 0..iterations {
        pattern(&mut expected, 17);
        let mut flash = Flash::new(&mut img);
        Lfs::format(&mut flash)?;
        {
            let fs = Lfs::mount(&mut flash)?;
            if fragmented {
                for i in 0..192 {
                    put(&fs, &format!("/s{i:03}"), &[i as u8; 128], false)?;
                }
                for i in (0..192).step_by(2) { fs.remove(&format!("/s{i:03}"))?; }
            } else if overwrite || reading {
                put(&fs, "/file", &expected, false)?;
            }
        }
        flash.stats = Default::default();
        let start = Instant::now();
        if immutable {
            let fs = littlefs::ReadOnlyFilesystem::mount(&mut flash)?;
            let mut file = fs.open("/file")?;
            sample_reads(&expected, random_read, |pos, buf| {
                if let Some(pos) = pos { file.seek(SeekFrom::Start(pos))?; }
                file.read_exact(buf)
            })?;
            let fs = littlefs::ReadOnlyFilesystem::mount(fs.unmount())?;
            let mut file = fs.open("/file")?;
            verify_contents(&expected, |buf| file.read(buf))?;
            elapsed += start.elapsed().as_secs_f64();
            let flash = fs.unmount();
            total.add(flash.stats);
            blocks = littlefs::ReadOnlyFilesystem::mount(flash)?.used_blocks()?;
            continue;
        }
        {
            let fs = Lfs::mount(&mut flash)?;
            if reading {
                let mut f = fs.open("/file", OpenFlags::READ)?;
                sample_reads(&expected, random_read, |pos, buf| {
                    if let Some(pos) = pos { f.seek(SeekFrom::Start(pos))?; }
                    f.read_exact(buf)
                })?;
                f.close()?;
            } else if overwrite {
                let mut f = fs.open("/file", OpenFlags::RDWR)?;
                let mut r = 0x12345678;
                for i in 0..64 {
                    let offsets = (expected.len() - patch.len()) / stride + 1;
                    let off = random_word(&mut r) as usize % offsets * stride;
                    pattern(patch, 1000 + i);
                    f.seek(SeekFrom::Start(off as u32))?;
                    f.write(patch)?;
                    expected[off..off + patch.len()].copy_from_slice(patch);
                }
                f.close()?;
            } else if file_attrs {
                let mut calibration = [0x37; 96];
                let mut sequence = [0u8];
                let mut label = [0x64; 40];
                let mut attrs = [
                    Attribute { ty: 1, buf: &mut calibration },
                    Attribute { ty: 2, buf: &mut sequence },
                    Attribute { ty: 255, buf: &mut label },
                ];
                let mut f = fs.open_with_attributes("/file", OpenFlags::WRITE | OpenFlags::CREATE, &mut attrs)?;
                for (i, chunk) in expected.chunks_exact(256).enumerate() {
                    f.attributes()[1].buf[0] = i as u8;
                    f.write(chunk)?;
                    f.sync()?;
                }
                f.close()?;
            } else if four {
                let mode = OpenFlags::WRITE | OpenFlags::CREATE;
                let [a, b, c, d] = names.map(|path| fs.open(path, mode));
                let mut files = [a?, b?, c?, d?];
                for off in (0..8192).step_by(256) {
                    for (f, part) in files.iter_mut().zip(expected.chunks_exact(8192)) {
                        f.write(&part[off..off + 256])?;
                        f.sync()?;
                    }
                }
                for file in files { file.close()?; }
            } else if durable {
                let chunk = if append { 256 } else { 64 };
                for c in expected.chunks(chunk) {
                    put(&fs, "/file", c, true)?;
                }
            } else {
                let mode = if append { OpenFlags::APPEND } else { OpenFlags::TRUNC };
                let mut f = fs.open("/file", OpenFlags::WRITE | OpenFlags::CREATE | mode)?;
                for c in expected.chunks(if append { 256 } else { 64 }) {
                    f.write(c)?;
                }
                f.close()?;
            }
        }
        let fs = Lfs::mount(&mut flash)?;
        if four {
            for (path, part) in names.iter().zip(expected.chunks_exact(8192)) {
                verify(&fs, path, part)?;
            }
        } else { verify(&fs, "/file", &expected)?; }
        elapsed += start.elapsed().as_secs_f64();
        let flash = fs.unmount();
        let measured = flash.stats;
        let fs = Lfs::mount(flash)?;
        blocks = fs.used_blocks()?;
        fs.unmount();
        total.add(measured);
    }
    if let Some(path) = image {
        fs::write(path, &img)?;
    }
    println!(
        "{{\"implementation\":\"littlefs-rewrite\",\"workload\":\"io-v2\",\"case\":\"{case}\",\"iterations\":{iterations},\"block_size\":{BLOCK},\"block_count\":{count},\"seconds\":{elapsed:.9},{},\"allocated_blocks\":{blocks},\"allocated_bytes\":{}}}",
        total.json(),
        blocks as u64 * BLOCK as u64
    );
    Ok(())
}

fn kind(dir: bool) -> char {
    if dir { 'd' } else { 'f' }
}

struct WearFlash<'a> {
    ram: Flash<'a>,
    erases: Vec<u64>,
}

impl Storage for WearFlash<'_> {
    const BLOCK_SIZE: u32 = <Flash<'static> as Storage>::BLOCK_SIZE;
    const READ_SIZE: u32 = <Flash<'static> as Storage>::READ_SIZE;
    const PROG_SIZE: u32 = <Flash<'static> as Storage>::PROG_SIZE;
    const BLOCK_CYCLES: u32 = <Flash<'static> as Storage>::BLOCK_CYCLES;
    type Cache = <Flash<'static> as Storage>::Cache;
    type Lookahead = <Flash<'static> as Storage>::Lookahead;

    fn block_count(&self) -> u32 { self.ram.block_count() }
    fn read(&mut self, block: u32, off: u32, dst: &mut [u8]) -> littlefs::Result<()> {
        self.ram.read(block, off, dst)
    }
    fn prog(&mut self, block: u32, off: u32, src: &[u8]) -> littlefs::Result<()> {
        self.ram.prog(block, off, src)
    }
    fn erase(&mut self, block: u32) -> littlefs::Result<()> {
        self.ram.erase(block)?;
        self.erases[block as usize] += 1;
        Ok(())
    }
    fn sync(&mut self) -> littlefs::Result<()> { self.ram.sync() }
}

fn bench_wear(count: u32, writes: u32, remount_every: u32, image: Option<&str>) -> AnyResult<()> {
    if writes == 0 { return Err("bench-wear needs at least one write".into()); }
    let bytes = (BLOCK as usize).checked_mul(count as usize).ok_or("image too large")?;
    let mut img = vec![0; bytes];
    let mut flash = WearFlash { ram: Flash::new(&mut img), erases: vec![0; count as usize] };
    Filesystem::<_>::format(&mut flash)?;
    Filesystem::<_>::mount(&mut flash)?.unmount();
    let setup = flash.erases.clone();
    flash.ram.stats = Default::default();
    let mut data = [0; 32];
    let start = Instant::now();
    let mut fs = Filesystem::<_>::mount(&mut flash)?;
    let mut remounts = 0u32;
    for i in 0..writes {
        if remount_every != 0 && i != 0 && i % remount_every == 0 {
            fs = Filesystem::<_>::mount(fs.unmount())?;
            remounts += 1;
        }
        pattern(&mut data, i);
        put(&fs, "/file", &data, false)?;
    }
    let seconds = start.elapsed().as_secs_f64();
    let flash = fs.unmount();
    let stats = flash.ram.stats;
    let fs = Filesystem::<_>::mount(flash)?;
    verify(&fs, "/file", &data)?;
    let blocks = fs.used_blocks()?;
    let flash = fs.unmount();
    let total = &flash.erases;
    let workload: Vec<_> = total.iter().zip(setup).map(|(now, before)| now - before).collect();
    println!(concat!(
        "{{\"implementation\":\"littlefs-rewrite\",\"workload\":\"wear-v1\",\"writes\":{},\"file_bytes\":32,",
        "\"block_size\":{},\"block_count\":{},\"block_cycles\":{},\"remount_every\":{},\"remounts\":{},",
        "\"seconds\":{:.9},\"read_bytes\":{},",
        "\"prog_bytes\":{},\"erase_calls\":{},\"sync_calls\":{},\"allocated_blocks\":{},",
        "\"erase_histogram_total\":{:?},\"erase_histogram_workload\":{:?}}}"
    ), writes, BLOCK, count, WearFlash::BLOCK_CYCLES, remount_every, remounts, seconds, stats.read_bytes,
        stats.prog_bytes, stats.erases, stats.syncs, blocks, total, workload);
    if let Some(path) = image { fs::write(path, &img)?; }
    Ok(())
}

fn command<const B: u32, const NAMES: u32>(cmd: &str, args: &[String], count: u32, iterations: u32) -> AnyResult<()> {
    let image = args.first().ok_or("missing IMAGE")?;
    let bytes = (B as usize).checked_mul(count as usize).ok_or("image too large")?;
    if cmd == "format" {
        let mut img = vec![0u8; bytes];
        Filesystem::<_>::format(&mut Flash::<B, NAMES>::new(&mut img))?;
        fs::write(image, &img)?;
        return Ok(());
    }
    let mut img = fs::read(image)?;
    if img.len() != bytes {
        return Err("image size must equal block_size * block_count".into());
    }
    let mut flash = Flash::<B, NAMES>::from_image(&mut img);
    let mut modified = true;
    {
        let fs = Filesystem::<_>::mount(&mut flash)?;
        let arg = |i: usize| args.get(i).map(String::as_str).ok_or("missing argument");
        match cmd {
            "mkdir" => fs.create_dir(arg(1)?)?,
            "remove" => fs.remove(arg(1)?)?,
            "rename" => fs.rename(arg(1)?, arg(2)?)?,
            "write" | "append" => put(&fs, arg(1)?, &fs::read(arg(2)?)?, cmd == "append")?,
            "read" => {
                modified = false;
                let mut f = fs.open(arg(1)?, OpenFlags::READ)?;
                let mut out = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                fs::write(arg(2)?, out)?;
            }
            "traverse" if args.len() == 1 => {
                modified = false;
                fs.traverse(|block| {
                    println!("{block}");
                    Ok(())
                })?;
            }
            "list" => {
                modified = false;
                for entry in fs.read_dir(args.get(1).map_or("/", String::as_str))? {
                    let i = entry?;
                    println!("{}\t{}\t{}", kind(i.is_dir()), i.size(), String::from_utf8_lossy(i.name_bytes()));
                }
            }
            "stat" => {
                modified = false;
                let i = fs.stat(arg(1)?)?;
                println!("{}\t{}\t{}", kind(i.is_dir()), i.size(), String::from_utf8_lossy(i.name_bytes()));
            }
            "bench-stat" => {
                if args.len() != 2 || iterations == 0 { return Err("bench-stat IMAGE PATH needs a positive iteration count".into()); }
                modified = false;
                let path = arg(1)?;
                let mut checksum = 0u32;
                let start = Instant::now();
                for _ in 0..iterations {
                    let info = fs.stat(path)?;
                    checksum = checksum.wrapping_add(if info.is_dir() { u32::MAX } else { info.size() });
                }
                let seconds = start.elapsed().as_secs_f64();
                println!("{{\"iterations\":{iterations},\"seconds\":{seconds:.9},\"checksum\":{checksum}}}");
            }
            "fsstat" => {
                modified = false;
                let i = fs.info()?;
                println!(
                    "{{\"disk_version\":{},\"block_size\":{},\"block_count\":{},\"allocated_blocks\":{}}}",
                    i.disk_version,
                    i.block_size,
                    i.block_count,
                    fs.used_blocks()?
                );
            }
            "setattr" => fs.set_attribute(arg(1)?, arg(2)?.parse()?, &fs::read(arg(3)?)?)?,
            "getattr" => {
                modified = false;
                let mut buf = [0u8; 1022];
                let n = fs.attribute(arg(1)?, arg(2)?.parse()?, &mut buf)?;
                fs::write(arg(3)?, &buf[..n.min(buf.len())])?;
            }
            "removeattr" => fs.remove_attribute(arg(1)?, arg(2)?.parse()?)?,
            _ => return Err(format!("unknown command {cmd}").into()),
        }
    }
    if modified {
        fs::write(image, &img)?;
    }
    Ok(())
}

fn main() {
    let argv: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = argv.first().cloned() else {
        eprintln!("usage: oracle COMMAND [IMAGE [ARGS]] [--block-count N] [--iterations N] [--remount-every N]");
        process::exit(2);
    };
    let mut count = 256;
    let mut block = BLOCK;
    let mut iterations = 10;
    let mut remount_every = 0;
    let mut pos = Vec::new();
    let mut it = argv[1..].iter();
    while let Some(a) = it.next() {
        if let Some(opt) = a.strip_prefix("--") {
            let v: u32 = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
                eprintln!("bad value for {a}");
                process::exit(2)
            });
            let fixed = |want: u32| {
                if v != want {
                    eprintln!("--{opt} {v} unsupported (compiled for {want})");
                    process::exit(2)
                }
            };
            match opt {
                "block-count" => count = v,
                "iterations" => iterations = v,
                "remount-every" if cmd == "bench-wear" => remount_every = v,
                "block-size" => block = v,
                "read-size" | "prog-size" => fixed(16),
                "cache-size" => fixed(64),
                "lookahead-size" => fixed(32),
                "block-cycles" => fixed(500),
                _ => {
                    eprintln!("unknown option {a}");
                    process::exit(2)
                }
            }
        } else {
            pos.push(a.clone());
        }
    }
    let r = match cmd.as_str() {
        #[cfg(feature = "long-names")]
        c if block == 4096 && !matches!(c, "bench" | "bench-io" | "bench-wear") => command::<4096, 1022>(c, &pos, count, iterations),
        _ if block != BLOCK => Err(format!("unsupported block size {block} for {cmd}").into()),
        "bench" => bench(count, iterations, pos.first().map(String::as_str)),
        "bench-wear" if pos.len() <= 1 => bench_wear(count, iterations, remount_every, pos.first().map(String::as_str)),
        "bench-wear" => Err("bench-wear [IMAGE] [--remount-every N]".into()),
        "bench-io" => match pos.first() {
            Some(case) => bench_io(count, iterations, case, pos.get(1).map(String::as_str)),
            None => Err("bench-io CASE [IMAGE]".into()),
        },
        _ => command::<BLOCK, 255>(&cmd, &pos, count, iterations),
    };
    if let Err(err) = r {
        eprintln!("{err}");
        process::exit(1);
    }
}
