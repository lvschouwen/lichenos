//! `deploy` and `recover` (#661): write a v3 layout, or bring the badge back to a known-good state.
//!
//! A layout manifest is a text file, one write per line, paths relative to the manifest:
//!
//! ```text
//! # kind  where   file
//! stage   0x2000  stage.bin              # the v3 boot stage (#615), <= 24 KB, an ESP image for the P4
//! table   0x8000  partition-table.bin    # validated as a table (MD5, nothing below 0x9000, no overlap)
//! blank   bootstate  -                   # a data partition erased to 0xFF (bootstate: no record = UNKNOWN, bootable)
//! slot    kernel_a  kernel.bin           # an app partition by name, from the manifest's table if it has one
//! slot    kernel_b  kernel.bin
//! ```
//!
//! That is the v3 Foundation layout of #616 (stage 0x2000, table 0x8000, one bootstate partition of two sectors,
//! kernel_a/kernel_b); the first cutover from v2 is the same manifest with `--erase-all`. The table file comes from
//! boot-core's layout generator (`v3/boot/boot-core` `layout::table_bytes`, `cargo run --example layout_table`):
//! lichen-bench takes every offset and name from that table, never from constants of its own, so it follows the
//! layout without a change here.
//!
//! Everything is planned and checked before the first byte is written: every file read once, the table parsed,
//! every slot placed and its image verified with the stage's own parser (boot-core: magic, chip id, checksum,
//! appended SHA-256, fits the partition) and the RAM window of `check-image`. Then the writes go in manifest order
//! through `write-region` (each re-checked against the table on the badge at that moment), with no hard reset until
//! the last one is verified: the badge never boots a half-written layout. `--erase-all` erases the whole chip first;
//! it needs a whole layout (stage, table and at least one slot) and is the only path to esptool's chip erase.
//!
//! Data partitions (deploy `blank` lines, the data partitions of a backup) need `--force-data`; without it the
//! whole deploy is refused while it is planned, before the first write, never halfway (see `region`). A table
//! deploy without `--erase-all` reads the badge's current table and guards its data partitions; when that table is
//! unusable (erased, corrupt, or parsed without its MD5) it is refused unless `--force-data`: an erased 0x8000 can be
//! a table write cut after its erase, with the old data intact behind it (#673).
//!
//! `recover --image <known-good> [--slot ota_0]` writes a known-good slot image. `recover --backup <file>` restores a
//! whole-flash backup (`badge.sh backup`) after its `.sha256` matched: from 0x2000 (0x0-0x1FFF is never written),
//! the boot area first, then each partition of the backup's own table.
use crate::error::{bench, refused, usage, BenchError, Result};
use crate::esptool::{After, EraseAllConfirmed, Invocation, Op};
use crate::ops::{self, released, require_p4, write_region_inner, Written};
use crate::region::{self, Allow, BOOT_END, BOOT_WRITABLE, TABLE_OFFSET};
use crate::remote::{Remote, PORT_REFUSED};
use crate::transport::Transport;
use crate::{bundle, image};
use boot_core::flash::{FlashError, FlashRead};
use boot_core::image::{verify, VerifyOpts, CHIP_ID_ESP32P4};
use boot_core::partition::{Table, TYPE_APP};
use std::path::Path;

/// The ROM reads the stage from 0x2000..0x7FFF.
pub const STAGE_LIMIT: usize = 0x6000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Where {
    Offset(u32),
    Slot(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Stage,
    Table,
    /// A data partition erased to 0xFF (the file column is `-`).
    Blank,
    Slot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub at: Where,
    pub file: String,
    pub line: usize,
}

/// Parse a manifest. File names are plain relative paths (no `..`, not absolute).
pub fn parse_manifest(text: &str) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let w: Vec<&str> = line.split_whitespace().collect();
        let [kind, at, file] = w[..] else {
            return usage(format!("manifest line {}: expected '<stage|table|blank|slot> <where> <file>'", n + 1));
        };
        if kind == "blank" {
            if file != "-" {
                return usage(format!("manifest line {}: a blank line takes '-' as its file", n + 1));
            }
            out.push(Entry { kind: Kind::Blank, at: Where::Slot(at.to_string()), file: "-".into(), line: n + 1 });
            continue;
        }
        if file.starts_with('/') || file.split('/').any(|p| p == ".." || p.is_empty()) {
            return usage(format!(
                "manifest line {}: '{file}' must be a relative path inside the manifest's directory",
                n + 1
            ));
        }
        let num = |s: &str| {
            crate::cli::parse_u32(s)
                .map_err(|e| crate::error::BenchError::Usage(format!("manifest line {}: {e}", n + 1)))
        };
        let (kind, at) = match kind {
            "stage" => (Kind::Stage, Where::Offset(num(at)?)),
            "table" => (Kind::Table, Where::Offset(num(at)?)),
            "slot" => (Kind::Slot, Where::Slot(at.to_string())),
            k => return usage(format!("manifest line {}: unknown kind '{k}'", n + 1)),
        };
        match (&kind, &at) {
            (Kind::Stage, Where::Offset(o)) if *o != BOOT_WRITABLE => {
                return usage(format!("manifest line {}: the stage goes at 0x2000", n + 1))
            }
            (Kind::Table, Where::Offset(o)) if *o != TABLE_OFFSET => {
                return usage(format!("manifest line {}: the table goes at 0x8000", n + 1))
            }
            _ => {}
        }
        out.push(Entry { kind, at, file: file.to_string(), line: n + 1 });
    }
    if out.is_empty() {
        return usage("the manifest names nothing to write");
    }
    Ok(out)
}

struct Bytes<'a>(&'a [u8]);
impl FlashRead for Bytes<'_> {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> std::result::Result<(), FlashError> {
        let o = offset as usize;
        buf.copy_from_slice(self.0.get(o..o + buf.len()).ok_or(FlashError)?);
        Ok(())
    }
}

/// The stage's own acceptance of an ESP image of at most `max_len` bytes (chip id, checksum, appended SHA-256).
pub fn verify_esp_image(data: &[u8], max_len: u32, what: &str) -> Result<()> {
    esp_image_sha256(data, max_len, what).map(|_| ())
}

/// The same acceptance, and the image's SHA-256 as the stage computes it (the appended digest it just verified): the
/// value the bootstate record binds (first 8 bytes).
pub fn esp_image_sha256(data: &[u8], max_len: u32, what: &str) -> Result<[u8; 32]> {
    let opts = VerifyOpts { chip_id: CHIP_ID_ESP32P4, require_hash: true };
    match verify(&mut Bytes(data), 0, max_len.min(data.len() as u32), opts, &mut || {}) {
        Ok(v) => Ok(v.sha256),
        Err(e) => refused(format!("{what} is not an image the v3 stage accepts: {e:?}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub offset: u32,
    pub data: Vec<u8>,
    pub boot_region: bool,
    /// A data partition, allowed by `--force-data` when the step was planned.
    pub force_data: bool,
    /// An unpartitioned gap above 0x9000, only a whole-flash backup restore writes one.
    pub gap: bool,
    pub what: String,
}

impl Step {
    fn allow(&self) -> Allow {
        Allow { boot_region: self.boot_region, force_data: self.force_data, gap: self.gap, ..Allow::NONE }
    }
}

fn rank(k: &Kind) -> u8 {
    match k {
        Kind::Stage => 0,
        Kind::Table => 1,
        Kind::Blank => 2,
        Kind::Slot => 3,
    }
}

fn describe(e: &Entry) -> String {
    let at = match &e.at {
        Where::Offset(o) => format!("0x{o:x}"),
        Where::Slot(s) => s.clone(),
    };
    format!("line {} ({} {at})", e.line, e.file)
}

/// A slot image: an app partition by name, an image the stage accepts, inside the v3 RAM window and the partition.
fn slot_step(t: std::result::Result<&Table, &str>, name: &str, data: &[u8], what: String) -> Result<Step> {
    let t = t.map_err(|why| BenchError::Refused(format!("{what}: no table to find '{name}' in: {why}")))?;
    let Some(p) = region::find_by_name(t, name) else {
        return refused(format!("{what}: no partition '{name}'"));
    };
    if p.ptype != TYPE_APP {
        return refused(format!("{what}: '{name}' is not an app partition"));
    }
    check_known_good(data, p.size, &what)?;
    // a kernel-only image also erases the bundle header, so no older bundle stays behind it (#782)
    let data = bundle::prepare(data, p.size)?;
    region::check(Ok(t), p.offset, data.len() as u64, false)?;
    Ok(Step { offset: p.offset, data, boot_region: false, force_data: false, gap: false, what })
}

/// A data partition erased to 0xFF (written as 0xFF bytes and verified like any other write).
fn blank_step(t: std::result::Result<&Table, &str>, name: &str, what: String, force_data: bool) -> Result<Step> {
    let t = t.map_err(|why| BenchError::Refused(format!("{what}: no table to find '{name}' in: {why}")))?;
    let Some(p) = region::find_by_name(t, name) else {
        return refused(format!("{what}: no partition '{name}'"));
    };
    if p.ptype == TYPE_APP {
        return refused(format!("{what}: '{name}' is an app slot: blank takes data partitions only"));
    }
    if p.size > 0x10_0000 {
        return refused(format!("{what}: '{name}' is {} bytes: blank is for small records (at most 1 MB)", p.size));
    }
    region::check_allow(Ok(t), p.offset, p.size as u64, Allow { force_data, ..Allow::NONE })
        .map_err(|e| BenchError::Refused(format!("{what}: {}", e.to_string().trim_start_matches("refusing: "))))?;
    Ok(Step { offset: p.offset, data: vec![0xFF; p.size as usize], boot_region: false, force_data, gap: false, what })
}

/// What a slot image (and a known-good image for recovery) must be: an ESP image the v3 stage accepts within
/// `max_len`, every segment inside the v3 RAM window (`check-image`). A v2 app image is not one.
pub fn check_known_good(data: &[u8], max_len: u32, what: &str) -> Result<()> {
    // with a bundle (#782) the ESP image must end before the bundle offset
    let esp_max = match bundle::shape(data, max_len)? {
        bundle::Shape::KernelOnly => max_len,
        bundle::Shape::Bundled { .. } => bundle::OFFSET as u32,
    };
    verify_esp_image(data, esp_max, what)?;
    let errs = image::check_bin(data).map_err(|e| BenchError::Refused(format!("{what}: {e}")))?;
    if !errs.is_empty() {
        return refused(format!("{what}: outside the v3 RAM window: {}", errs.join("; ")));
    }
    Ok(())
}

/// Check everything and turn the manifest into writes, in the order stage, table, slots whatever the manifest's order
/// (a slot is placed by the table that will be on the badge when it is written). `badge_table` is the table on the
/// badge now (used for slots when the manifest has no table).
pub fn plan(
    entries: &[Entry],
    files: &[Vec<u8>],
    badge_table: std::result::Result<&Table, &str>,
    erase_all: bool,
    force_data: bool,
) -> Result<Vec<Step>> {
    let count = |k: Kind| entries.iter().filter(|e| e.kind == k).count();
    if count(Kind::Stage) > 1 || count(Kind::Table) > 1 {
        return refused("a manifest has at most one stage and one table");
    }
    if erase_all && (count(Kind::Stage) == 0 || count(Kind::Table) == 0 || count(Kind::Slot) == 0) {
        return refused("--erase-all needs a whole layout: a stage, a table and at least one slot");
    }
    let new_table = match entries.iter().position(|e| e.kind == Kind::Table) {
        Some(i) => Some(region::validate_table_image(&files[i])?),
        None => None,
    };
    let table: std::result::Result<&Table, &str> = match &new_table {
        Some(t) => Ok(t),
        None if erase_all => Err("erased"),
        None => badge_table,
    };
    let mut order: Vec<(&Entry, &Vec<u8>)> = entries.iter().zip(files).collect();
    order.sort_by_key(|(e, _)| rank(&e.kind));
    let mut steps = Vec::new();
    for (e, data) in order {
        let what = describe(e);
        let step = match (&e.kind, &e.at) {
            (Kind::Stage, Where::Offset(o)) => {
                if data.len() > STAGE_LIMIT {
                    return refused(format!(
                        "{what}: the stage is {} bytes, the ROM reads at most {STAGE_LIMIT}",
                        data.len()
                    ));
                }
                verify_esp_image(data, STAGE_LIMIT as u32, &what)?;
                Step { offset: *o, data: data.clone(), boot_region: true, force_data: false, gap: false, what }
            }
            (Kind::Table, Where::Offset(o)) => {
                Step { offset: *o, data: data.clone(), boot_region: true, force_data, gap: false, what }
            }
            (Kind::Slot, Where::Slot(name)) => slot_step(table, name, data, what)?,
            (Kind::Blank, Where::Slot(name)) => blank_step(table, name, what, force_data)?,
            _ => return usage(format!("{what}: kind and place do not match")),
        };
        if step.boot_region {
            region::check(Err("not needed"), step.offset, step.data.len() as u64, true)?;
        }
        steps.push(step);
    }
    Ok(steps)
}

/// Write the planned steps; only the last one ends in a hard reset. Once anything was written (the erase included), a
/// refusal is no longer "nothing written": it becomes a bench error and the badge stays in download mode.
pub fn execute(
    t: &mut dyn Transport,
    port: &str,
    steps: &[Step],
    erase: Option<EraseAllConfirmed>,
) -> Result<Vec<Written>> {
    require_p4(t, port)?;
    if let Some(c) = erase {
        eprintln!("deploy: erasing the whole chip (--erase-all)");
        let out = t.run(&Remote::Esptool(Invocation::new(port, Op::EraseAll(c), After::NoReset)))?;
        match out.code {
            0 => {}
            PORT_REFUSED => return refused("the serial logger did not release the port"),
            c => return bench(format!("chip erase failed: esptool exit {c}")),
        }
        crate::benchlog::log(t, "whole chip erased (deploy cutover)");
    }
    let mut done = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        let after = if i + 1 == steps.len() { After::HardReset } else { After::NoReset };
        eprintln!("deploy: {}", s.what);
        let allow = Allow { chip_erased: erase.is_some(), ..s.allow() };
        match write_region_inner(t, port, s.offset, &s.data, allow, after) {
            Ok(w) => done.push(w),
            Err(BenchError::Refused(m)) if i > 0 || erase.is_some() => {
                return bench(format!("stopped after {i} of {} writes, the layout is incomplete: {m}", steps.len()))
            }
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Read a manifest and its files, plan against the badge's table, write. A refusal before the first write
/// hard-resets the badge back into its image.
pub fn deploy(
    t: &mut dyn Transport,
    port: &str,
    manifest: &Path,
    erase_all: bool,
    force_data: bool,
) -> Result<Vec<Written>> {
    let text =
        std::fs::read_to_string(manifest).map_err(|e| BenchError::Usage(format!("{}: {e}", manifest.display())))?;
    let entries = parse_manifest(&text)?;
    let dir = manifest.parent().unwrap_or(Path::new("."));
    let files = entries
        .iter()
        .map(|e| if e.kind == Kind::Blank { Ok(Vec::new()) } else { crate::cli::read_file(&dir.join(&e.file)) })
        .collect::<Result<Vec<_>>>()?;
    if erase_all {
        // the chip is erased first: there is no current data to protect, everything is checked against the manifest
        let steps = plan(&entries, &files, Err("not read"), true, force_data)?;
        let r = execute(t, port, &steps, EraseAllConfirmed::from_deploy_flag(true));
        return released(t, port, r);
    }
    if let Some(i) = entries.iter().position(|e| e.kind == Kind::Table) {
        // a new table without --erase-all: its writes are placed by it, but the data under them is the CURRENT
        // table's (review-661 H1), so that table is read and guarded before the first write
        let r = (|| {
            let steps = plan(&entries, &files, Err("not read"), false, force_data)?;
            require_p4(t, port)?;
            match ops::read_table(t, port)? {
                Ok(cur) if !force_data => guard_current_data(&cur, &files[i], &steps)?,
                Ok(_) => {}
                Err(_) if force_data => {}
                // #673 L9a: an erased 0x8000 may be a cut table write over intact data: never "empty" by itself
                Err(why) => {
                    return refused(format!(
                        "the badge's table at 0x8000 is unusable ({why}): the data behind it cannot be guarded: \
                         needs --force-data or --erase-all"
                    ))
                }
            }
            execute(t, port, &steps, None)
        })();
        return released(t, port, r);
    }
    let r = (|| {
        require_p4(t, port)?;
        let badge = ops::read_table(t, port)?;
        let steps = plan(&entries, &files, badge.as_ref().map_err(|e| e.as_str()), false, force_data)?;
        execute(t, port, &steps, None)
    })();
    released(t, port, r)
}

/// Refuse a new table that reshapes the current table's data partitions, and any step that overlaps one of them.
fn guard_current_data(cur: &Table, new_table: &[u8], steps: &[Step]) -> Result<()> {
    let new = region::validate_table_image(new_table)?;
    let mut hit = region::reshaped_data(cur, &new);
    for s in steps.iter().filter(|s| !s.boot_region) {
        // review-661 N3: esptool erases whole sectors, so the range is the sector-rounded one (as region::span)
        let len = (s.data.len() as u64).div_ceil(region::SECTOR as u64) * region::SECTOR as u64;
        let end = (s.offset as u64 + len).min(region::FLASH_SIZE as u64) as u32;
        hit.extend(region::data_overlaps(cur, s.offset, end));
    }
    hit.sort();
    hit.dedup();
    if hit.is_empty() {
        return Ok(());
    }
    refused(format!(
        "the new layout overlaps the badge's current data partitions {}: needs --force-data or --erase-all",
        hit.join(", ")
    ))
}

/// `recover --image`: a known-good slot image into `slot` (checked like a deploy slot), hard-reset into it.
pub fn recover_image(t: &mut dyn Transport, port: &str, data: &[u8], slot: &str) -> Result<Written> {
    let r = (|| {
        require_p4(t, port)?;
        let table = ops::read_table(t, port)?;
        let e = Entry { kind: Kind::Slot, at: Where::Slot(slot.into()), file: "known-good".into(), line: 0 };
        let table = table.as_ref().map_err(|e| e.as_str());
        let steps = plan(std::slice::from_ref(&e), &[data.to_vec()], table, false, false)?;
        Ok(execute(t, port, &steps, None)?.remove(0))
    })();
    released(t, port, r)
}

/// The writes that restore a whole-flash backup: the boot area from 0x2000 with its table, then every partition of
/// the backup's own table, then every unpartitioned gap above 0x9000 (review-616 L4: a restore is byte-identical
/// only when the gaps are written too, v3 bytes would stay there). Each is checked against that table here, before
/// anything is written. 0x0-0x1FFF is never written.
pub fn backup_steps(data: &[u8], force_data: bool) -> Result<Vec<Step>> {
    if data.len() != region::FLASH_SIZE as usize {
        return refused(format!("a whole-flash backup is {} bytes, this one is {}", region::FLASH_SIZE, data.len()));
    }
    let t = region::validate_table_image(
        &data[TABLE_OFFSET as usize..TABLE_OFFSET as usize + region::TABLE_READ_LEN as usize],
    )?;
    let mut steps = vec![Step {
        offset: BOOT_WRITABLE,
        data: data[BOOT_WRITABLE as usize..BOOT_END as usize].to_vec(),
        boot_region: true,
        // review-661 N1: the boot area carries the backup's table, which replaces the badge's: the same
        // --force-data that allows its data partitions allows that (a v2 restore over the #616 layout)
        force_data,
        gap: false,
        what: "boot area".into(),
    }];
    for e in t.entries() {
        let (o, n) = (e.offset as usize, e.size as usize);
        steps.push(Step {
            offset: e.offset,
            data: data[o..o + n].to_vec(),
            boot_region: false,
            force_data,
            gap: false,
            what: format!("partition {}", region::entry_name(e)),
        });
    }
    let mut parts: Vec<(usize, usize)> =
        t.entries().iter().map(|e| (e.offset as usize, (e.offset + e.size) as usize)).collect();
    parts.sort_unstable();
    let mut at = BOOT_END as usize;
    for (o, end) in parts.into_iter().chain([(region::FLASH_SIZE as usize, region::FLASH_SIZE as usize)]) {
        if o > at {
            steps.push(Step {
                offset: at as u32,
                data: data[at..o].to_vec(),
                boot_region: false,
                force_data: false,
                gap: true,
                what: format!("gap 0x{at:x}..0x{o:x}"),
            });
        }
        at = at.max(end);
    }
    for s in &steps {
        region::check_allow(Ok(&t), s.offset, s.data.len() as u64, s.allow())?;
    }
    Ok(steps)
}

/// `recover --backup`: the `.sha256` next to the file must match, and the backup must be an esp32p4 one by name.
pub fn recover_backup(t: &mut dyn Transport, port: &str, path: &Path, force_data: bool) -> Result<Vec<Written>> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !name.starts_with("badge-esp32p4-") {
        return refused(format!("{name} is not named as an esp32p4 backup (badge-esp32p4-...)"));
    }
    let data = crate::cli::read_file(path)?;
    let sha_path = path.with_file_name(format!("{name}.sha256"));
    let sha = std::fs::read_to_string(&sha_path)
        .map_err(|_| BenchError::Refused(format!("no {} to verify the backup with", sha_path.display())))?;
    if sha.split_whitespace().next() != Some(ops::sha256_hex(&data).as_str()) {
        return refused(format!("{name} does not match its .sha256"));
    }
    let steps = backup_steps(&data, force_data)?;
    let r = execute(t, port, &steps, None);
    released(t, port, r)
}

#[cfg(test)]
pub mod tests_support {
    use boot_core::image::CHIP_ID_ESP32P4;
    use sha2::{Digest, Sha256};

    /// A P4 ESP image with one segment at `addr`, checksum and appended SHA-256, as elf2image writes it.
    pub fn esp_image(addr: u32, len: usize) -> Vec<u8> {
        let mut d = vec![0xE9, 1, 0x02, 0x00];
        d.extend_from_slice(&addr.to_le_bytes());
        d.extend_from_slice(&[0xEE, 0, 0, 0]);
        d.extend_from_slice(&CHIP_ID_ESP32P4.to_le_bytes());
        d.extend_from_slice(&[0; 9]);
        d.push(1); // hash appended
        d.extend_from_slice(&addr.to_le_bytes());
        d.extend_from_slice(&(len as u32).to_le_bytes());
        let body: Vec<u8> = (0..len).map(|i| i as u8).collect();
        d.extend_from_slice(&body);
        let mut ck = 0xEFu8;
        for b in &body {
            ck ^= b;
        }
        while d.len() % 16 != 15 {
            d.push(0);
        }
        d.push(ck);
        let h = Sha256::digest(&d);
        d.extend_from_slice(&h);
        d
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::esp_image;
    use super::*;
    use crate::region::tests::{badge_table, foundation_table};
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";

    #[test]
    fn the_test_image_is_one_the_stage_accepts() {
        verify_esp_image(&esp_image(0x4FF10000, 64), 0x10000, "t").unwrap();
        let mut bad = esp_image(0x4FF10000, 64);
        bad[40] ^= 1;
        assert!(verify_esp_image(&bad, 0x10000, "t").is_err());
    }

    #[test]
    fn manifest_parsing() {
        let m =
            parse_manifest("# layout\nstage 0x2000 stage.bin\ntable 0x8000 pt.bin # c\nslot ota_0 k.bin\n").unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(m[2].at, Where::Slot("ota_0".into()));
        for bad in [
            "stage 0x3000 s.bin",
            "table 0x9000 t.bin",
            "slot ota_0 /etc/passwd",
            "slot ota_0 ../k.bin",
            "blob 0 x",
            "slot ota_0",
            "",
        ] {
            assert!(parse_manifest(bad).is_err(), "{bad:?}");
        }
    }

    fn whole() -> (Vec<Entry>, Vec<Vec<u8>>) {
        let m = parse_manifest("stage 0x2000 s.bin\ntable 0x8000 t.bin\nslot ota_0 k.bin\nslot ota_1 k.bin\n").unwrap();
        let k = esp_image(0x4FF10000, 0x100);
        (m, vec![esp_image(0x4FF28ED0, 0x200), badge_table(), k.clone(), k])
    }

    #[test]
    fn a_whole_layout_writes_in_order_with_one_reset_at_the_end() {
        let (m, f) = whole();
        let mut b = FakeBadge::new(&[0xFF; 0xC00]);
        // an erased 0x8000 without a chip erase by this job: the owner says the data may go (#673)
        let steps = plan(&m, &f, Err("erased"), false, true).unwrap();
        execute(&mut b, P, &steps, None).unwrap();
        assert_eq!(&b.flash[0x2000..0x2000 + f[0].len()], &f[0][..]);
        assert_eq!(&b.flash[0x8000..0x8C00], &f[1][..]);
        assert_eq!(&b.flash[0x42_0000..0x42_0000 + f[3].len()], &f[3][..]);
        assert_eq!(b.resets, 1, "no hard reset into a half-written layout");
    }

    #[test]
    fn the_foundation_cutover_writes_stage_table_blank_bootstate_and_both_kernels() {
        let m = parse_manifest(
            "stage 0x2000 s.bin\ntable 0x8000 t.bin\nblank bootstate -\nslot kernel_a k.bin\nslot kernel_b k.bin\n",
        )
        .unwrap();
        let k = esp_image(0x4FF10000, 0x100);
        let f = vec![esp_image(0x4FF28ED0, 0x200), foundation_table(), vec![], k.clone(), k.clone()];
        let e = plan(&m, &f, Err("erased"), true, false).unwrap_err().to_string();
        assert!(e.contains("bootstate") && e.contains("--force-data"), "{e}");
        let steps = plan(&m, &f, Err("erased"), true, true).unwrap();
        assert_eq!(steps.iter().map(|s| s.offset).collect::<Vec<_>>(), [0x2000, 0x8000, 0x9000, 0x10000, 0x21_0000]);
        let mut b = FakeBadge::new(&badge_table());
        b.flash[0x9000] = 0x12; // an old record in each sector: one blank covers both
        b.flash[0xA000] = 0x34;
        execute(&mut b, P, &steps, EraseAllConfirmed::from_deploy_flag(true)).unwrap();
        assert!(b.flash[0x9000..0xB000].iter().all(|&x| x == 0xFF), "no bootstate record: both slots UNKNOWN");
        assert_eq!(&b.flash[0x21_0000..0x21_0000 + k.len()], &k[..]);
        assert_eq!(b.resets, 1);
        let bad = parse_manifest("table 0x8000 t.bin\nblank kernel_a -\n").unwrap();
        assert!(plan(&bad, &[foundation_table(), vec![]], Err("x"), false, false).is_err(), "blank never wipes a slot");
        assert!(parse_manifest("blank bootstate file.bin\n").is_err());
    }

    /// H1: the Foundation layout over the v2 table without --erase-all or --force-data is refused before anything
    /// is written; the current table is what is guarded, not the new one.
    #[test]
    fn a_new_table_over_current_data_needs_force_data_or_erase_all() {
        use crate::region::tests::v2_table;
        let dir = crate::lock::tests::tmpdir("deploy-h1");
        let k = esp_image(0x4FF10000, 0x100);
        std::fs::write(dir.join("s.bin"), esp_image(0x4FF28ED0, 0x200)).unwrap();
        std::fs::write(dir.join("t.bin"), foundation_table()).unwrap();
        std::fs::write(dir.join("v2.bin"), v2_table()).unwrap();
        std::fs::write(dir.join("k.bin"), &k).unwrap();
        let m = dir.join("foundation.txt");
        std::fs::write(&m, "stage 0x2000 s.bin\ntable 0x8000 t.bin\nslot kernel_a k.bin\nslot kernel_b k.bin\n")
            .unwrap();
        let mut b = FakeBadge::new(&v2_table());
        let e = deploy(&mut b, P, &m, false, false).unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        for name in ["nvs", "otadata", "phy_init"] {
            assert!(e.to_string().contains(name), "{name}: {e}");
        }
        assert!(!b.wrote(), "nothing written");
        let mut b = FakeBadge::new(&v2_table());
        deploy(&mut b, P, &m, false, true).unwrap();
        assert_eq!(&b.flash[0x10000..0x10000 + k.len()], &k[..], "with --force-data");
        // the same table again with a slot: nothing of the current data is touched, no flag needed
        let same = dir.join("same.txt");
        std::fs::write(&same, "table 0x8000 v2.bin\nslot ota_1 k.bin\n").unwrap();
        let mut b = FakeBadge::new(&v2_table());
        deploy(&mut b, P, &same, false, false).unwrap();
        assert_eq!(b.flash[0x42_0000], 0xE9);
    }

    /// N1: the #616 rollback path. A v2 backup over a badge in the Foundation layout: refused without --force-data
    /// (nothing written), restored byte for byte from 0x2000 with it.
    #[test]
    fn a_v2_backup_restores_over_the_foundation_layout_with_force_data() {
        use crate::region::tests::v2_table;
        let mut img: Vec<u8> = (0..region::FLASH_SIZE).map(|i| (i % 251) as u8).collect();
        img[0x2000] = 0xE9;
        let t = v2_table();
        img[0x8000..0x9000].fill(0xFF);
        img[0x8000..0x8000 + t.len()].copy_from_slice(&t);
        img[0x12000..0x20000].fill(0xFF); // the v2 gap: a backup of it holds whatever is there; erased here
        let dir = crate::lock::tests::tmpdir("backup-n1");
        let p = dir.join("badge-esp32p4-n1.bin");
        std::fs::write(&p, &img).unwrap();
        std::fs::write(dir.join("badge-esp32p4-n1.bin.sha256"), format!("{}  x\n", ops::sha256_hex(&img))).unwrap();
        let mut b = FakeBadge::new(&foundation_table());
        let e = recover_backup(&mut b, P, &p, false).unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        assert!(!b.wrote(), "nothing written");
        let mut b = FakeBadge::new(&foundation_table());
        recover_backup(&mut b, P, &p, true).unwrap();
        assert!(b.flash[0x2000..] == img[0x2000..], "restored byte for byte from 0x2000");
        assert!(b.flash[..0x2000].iter().all(|&x| x == 0xFF), "0x0-0x1FFF never written");
    }

    /// A v2 badge whose table write was cut (#673 L9): 0x8000 erased, or only its first 256-byte page programmed,
    /// with the v2 data partitions still intact behind it.
    fn v2_data_with_table(table: &[u8]) -> FakeBadge {
        use crate::region::tests::v2_table;
        let mut b = FakeBadge::new(&v2_table());
        for (o, n) in [(0x9000, 0x6000), (0xF000, 0x2000), (0x11000, 0x1000)] {
            b.flash[o..o + n].fill(0x5A); // nvs, otadata, phy_init
        }
        b.flash[0x8000..0x9000].fill(0xFF);
        b.flash[0x8000..0x8000 + table.len()].copy_from_slice(table);
        b
    }

    fn half_written_foundation_table() -> Vec<u8> {
        let mut t = foundation_table();
        t[0x100..].fill(0xFF); // page 1 (entry 8 and the MD5 entry) never programmed
        assert!(region::parse_table(&t).is_ok_and(|p| !p.md5_checked), "parses, without its MD5");
        t
    }

    fn foundation_manifest(dir: &Path, with_stage: bool) -> std::path::PathBuf {
        std::fs::write(dir.join("s.bin"), esp_image(0x4FF28ED0, 0x200)).unwrap();
        std::fs::write(dir.join("t.bin"), foundation_table()).unwrap();
        std::fs::write(dir.join("k.bin"), esp_image(0x4FF10000, 0x100)).unwrap();
        let m = dir.join("foundation.txt");
        let stage = if with_stage { "stage 0x2000 s.bin\n" } else { "" };
        std::fs::write(&m, format!("{stage}table 0x8000 t.bin\nslot kernel_a k.bin\n")).unwrap();
        m
    }

    #[test]
    fn an_erased_table_over_intact_data_refuses_a_table_deploy() {
        let dir = crate::lock::tests::tmpdir("deploy-673a");
        let m = foundation_manifest(&dir, true);
        let mut b = v2_data_with_table(&[]);
        let e = deploy(&mut b, P, &m, false, false).unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        assert!(e.to_string().contains("--force-data or --erase-all"), "{e}");
        assert!(!b.wrote(), "kernel_a never lands on nvs/otadata/phy_init");
        assert!(b.flash[0x11000..0x12000].iter().all(|&x| x == 0x5A));
        let mut b = v2_data_with_table(&[]);
        deploy(&mut b, P, &m, true, false).unwrap();
        assert_eq!(b.flash[0x10000], 0xE9, "--erase-all");
        let mut b = v2_data_with_table(&[]);
        deploy(&mut b, P, &m, false, true).unwrap();
        assert_eq!(b.flash[0x10000], 0xE9, "--force-data");
    }

    #[test]
    fn a_half_written_table_is_not_trusted_by_the_data_guard() {
        let dir = crate::lock::tests::tmpdir("deploy-673b");
        let m = foundation_manifest(&dir, false);
        let mut b = v2_data_with_table(&half_written_foundation_table());
        let e = deploy(&mut b, P, &m, false, false).unwrap_err();
        assert_eq!(e.exit_code(), 3, "{e}");
        assert!(e.to_string().contains("MD5"), "{e}");
        assert!(!b.wrote());
        let mut b = v2_data_with_table(&half_written_foundation_table());
        deploy(&mut b, P, &m, false, true).unwrap();
        assert_eq!(b.flash[0x10000], 0xE9);
    }

    #[test]
    fn write_region_of_a_table_over_an_erased_or_half_written_one_needs_force_data() {
        use crate::region::Allow;
        for cur in [Vec::new(), half_written_foundation_table()] {
            let mut b = v2_data_with_table(&cur);
            let e =
                ops::write_region(&mut b, P, 0x8000, &foundation_table(), Allow::BOOT, After::HardReset).unwrap_err();
            assert_eq!(e.exit_code(), 3, "{e}");
            assert!(!b.wrote());
            let forced = Allow { force_data: true, ..Allow::BOOT };
            ops::write_region(&mut b, P, 0x8000, &foundation_table(), forced, After::HardReset).unwrap();
        }
    }

    #[test]
    fn a_corrupt_current_table_refuses_a_table_deploy_unless_forced() {
        let dir = crate::lock::tests::tmpdir("deploy-n2");
        std::fs::write(dir.join("t.bin"), badge_table()).unwrap();
        std::fs::write(dir.join("k.bin"), esp_image(0x4FF10000, 0x40)).unwrap();
        let m = dir.join("m.txt");
        std::fs::write(&m, "table 0x8000 t.bin\nslot ota_1 k.bin\n").unwrap();
        let mut corrupt = badge_table();
        corrupt[4] ^= 1;
        let mut b = FakeBadge::new(&corrupt);
        let e = deploy(&mut b, P, &m, false, false).unwrap_err();
        assert!(e.to_string().contains("is unusable (the MD5 entry does not match)"), "{e}");
        assert!(!b.wrote());
        let mut b = FakeBadge::new(&corrupt);
        deploy(&mut b, P, &m, false, true).unwrap();
        // #673: an erased table is no proof of an empty chip any more
        let mut b = FakeBadge::new(&[0xFF; 0xC00]);
        assert!(deploy(&mut b, P, &m, false, false).is_err());
        assert!(!b.wrote());
        deploy(&mut b, P, &m, false, true).unwrap();
        assert_eq!(b.flash[0x42_0000], 0xE9, "with --force-data");
    }

    /// N3: the guard sees the sector-rounded range esptool erases, not just the bytes.
    #[test]
    fn the_data_guard_rounds_a_step_up_to_whole_sectors() {
        use crate::region::tests::{entry, table_bytes};
        let cur_bytes =
            table_bytes(&[entry(0, 0x10, 0x20000, 0xC00, "a", 0), entry(1, 0x82, 0x20C00, 0x400, "d", 0)], true);
        let cur = region::parse_table(&cur_bytes).unwrap();
        let step = Step {
            offset: 0x20000,
            data: vec![1; 0x800],
            boot_region: false,
            force_data: false,
            gap: false,
            what: "s".into(),
        };
        let e = guard_current_data(&cur, &cur_bytes, &[step]).unwrap_err();
        assert!(e.to_string().contains(" d:"), "0x20000..0x21000 erases d at 0x20C00: {e}");
    }

    #[test]
    fn write_region_of_a_table_guards_the_current_data_partitions() {
        use crate::region::tests::v2_table;
        use crate::region::Allow;
        let mut b = FakeBadge::new(&v2_table());
        let e = ops::write_region(&mut b, P, 0x8000, &foundation_table(), Allow::BOOT, After::HardReset).unwrap_err();
        assert!(e.to_string().contains("--force-data") && e.to_string().contains("phy_init"), "{e}");
        assert!(!b.wrote());
        ops::write_region(&mut b, P, 0x8000, &v2_table(), Allow::BOOT, After::HardReset).unwrap();
        let forced = Allow { force_data: true, ..Allow::BOOT };
        ops::write_region(&mut b, P, 0x8000, &foundation_table(), forced, After::HardReset).unwrap();
        assert_eq!(&b.flash[0x8000..0x8C00], &foundation_table()[..]);
    }

    #[test]
    fn a_slot_before_its_table_is_written_after_it() {
        let m = parse_manifest("slot ota_1 k.bin\ntable 0x8000 t.bin\nstage 0x2000 s.bin\n").unwrap();
        let f = vec![esp_image(0x4FF10000, 0x100), badge_table(), esp_image(0x4FF28ED0, 0x200)];
        let steps = plan(&m, &f, Err("erased"), true, false).unwrap();
        assert_eq!(steps.iter().map(|s| s.offset).collect::<Vec<_>>(), [0x2000, 0x8000, 0x42_0000]);
        let mut b = FakeBadge::new(&badge_table());
        execute(&mut b, P, &steps, EraseAllConfirmed::from_deploy_flag(true)).unwrap();
        assert_eq!(b.flash[0x42_0000], 0xE9);
        let two = parse_manifest("table 0x8000 t.bin\ntable 0x8000 t.bin\n").unwrap();
        assert!(plan(&two, &[badge_table(), badge_table()], Err("x"), false, false).is_err());
    }

    #[test]
    fn a_refusal_halfway_is_a_bench_error_and_leaves_the_badge_down() {
        let m = parse_manifest("slot ota_0 k.bin\nslot ota_1 k.bin\n").unwrap();
        let k = esp_image(0x4FF10000, 0x100);
        let t = region::parse_table(&badge_table()).unwrap();
        let steps = plan(&m, &[k.clone(), k], Ok(&t), false, false).unwrap();
        let mut b = FakeBadge::new(&badge_table());
        b.chip_after_writes = Some((1, "ESP32-C6".into()));
        let e = execute(&mut b, P, &steps, None).unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e}");
        assert!(e.to_string().contains("stopped after 1 of 2 writes"), "{e}");
        assert_eq!(b.resets, 0);
    }

    #[test]
    fn everything_is_checked_before_the_first_write() {
        let (m, mut f) = whole();
        let last = f.len() - 1;
        f[last][30] ^= 1; // the last slot image is damaged
        assert!(plan(&m, &f, Err("erased"), false, false).is_err());
        let (m, mut f) = whole();
        f[0] = vec![0xE9; STAGE_LIMIT + 1];
        assert!(plan(&m, &f, Err("erased"), false, false).is_err(), "a stage past 0x7FFF");
        let (m, mut f) = whole();
        f[2] = esp_image(0x4200_0000, 0x100);
        assert!(plan(&m, &f, Err("erased"), false, false).is_err(), "a slot image outside the RAM window");
    }

    #[test]
    fn slots_without_a_table_in_the_manifest_use_the_badges() {
        let m = parse_manifest("slot ota_1 k.bin\n").unwrap();
        let f = vec![esp_image(0x4FF10000, 0x100)];
        let t = region::parse_table(&badge_table()).unwrap();
        assert_eq!(plan(&m, &f, Ok(&t), false, false).unwrap()[0].offset, 0x42_0000);
        assert!(plan(&m, &f, Err("unreadable"), false, false).is_err());
        let m = parse_manifest("slot storage k.bin\n").unwrap();
        assert!(plan(&m, &f, Ok(&t), false, false).is_err(), "a data partition is no slot");
    }

    #[test]
    fn erase_all_needs_a_whole_layout_and_is_the_only_chip_erase() {
        let m = parse_manifest("slot ota_0 k.bin\n").unwrap();
        let t = region::parse_table(&badge_table()).unwrap();
        assert!(plan(&m, &[esp_image(0x4FF10000, 16)], Ok(&t), true, false).is_err());
        let (m, f) = whole();
        let mut b = FakeBadge::new(&badge_table());
        b.flash[0x80_0000] = 0;
        let steps = plan(&m, &f, Err("erased"), true, false).unwrap();
        execute(&mut b, P, &steps, EraseAllConfirmed::from_deploy_flag(true)).unwrap();
        assert_eq!(b.flash[0x80_0000], 0xFF, "erased");
        assert!(b.log.iter().filter(|s| s.contains("erase-flash")).count() == 1);
        let mut b = FakeBadge::new(&badge_table());
        execute(&mut b, P, &steps, EraseAllConfirmed::from_deploy_flag(false)).unwrap();
        assert!(!b.log.iter().any(|s| s.contains("erase-flash")));
    }

    #[test]
    fn recover_writes_a_checked_known_good_slot() {
        let mut b = FakeBadge::new(&badge_table());
        let k = esp_image(0x4FF10000, 0x80);
        recover_image(&mut b, P, &k, "ota_0").unwrap();
        assert_eq!(&b.flash[0x20000..0x20000 + k.len()], &k[..]);
        assert!(recover_image(&mut FakeBadge::new(&badge_table()), P, &[0xE9; 64], "ota_0").is_err());
    }

    #[test]
    fn recover_writes_a_slot_image_with_its_bundle() {
        let mut b = FakeBadge::new(&badge_table());
        let k = esp_image(0x4FF10000, 0x80);
        let img = crate::bundle::tests::with_bundle(&k, 2);
        recover_image(&mut b, P, &img, "ota_0").unwrap();
        assert_eq!(&b.flash[0x20000..0x20000 + img.len()], &img[..]);
        assert_eq!(&b.flash[0x20000 + 0x4_0000..][..4], b"LSYB");
    }

    #[test]
    fn a_kernel_only_write_leaves_no_older_bundle_header() {
        let mut b = FakeBadge::new(&badge_table());
        let k = esp_image(0x4FF10000, 0x80);
        let bundled = crate::bundle::tests::with_bundle(&k, 2);
        recover_image(&mut b, P, &bundled, "ota_0").unwrap();
        // the same slot again, kernel only: the header block is erased, so no bundle verifies
        recover_image(&mut b, P, &k, "ota_0").unwrap();
        let hdr = &b.flash[0x20000 + 0x4_0000..][..0x1000];
        assert!(hdr.iter().all(|&x| x == 0xFF), "the old bundle header must be gone");
        assert_eq!(&b.flash[0x20000..0x20000 + k.len()], &k[..]);
    }

    #[test]
    fn a_bundle_that_does_not_fit_the_slot_or_hides_in_the_kernel_is_refused() {
        let k = esp_image(0x4FF10000, 0x80);
        // the slot is 4 MB in the test table: two images of 0x1E0000 end past it
        let big = crate::bundle::tests::sized(&k, 2, 0x1E_0000);
        assert!(big.len() > 0x40_0000, "the case needs an image past the slot");
        let mut b = FakeBadge::new(&badge_table());
        assert!(recover_image(&mut b, P, &big, "ota_0").is_err());
        assert!(!b.wrote());
        // a kernel image that runs past the bundle offset (no header there) is no slot image
        let mut long = esp_image(0x4FF10000, 0x4_1000);
        long.resize(0x4_2000, 0xFF);
        assert!(recover_image(&mut FakeBadge::new(&badge_table()), P, &long, "ota_0").is_err());
    }

    #[test]
    fn a_backup_restores_from_0x2000_partition_by_partition() {
        let mut img = vec![0xFFu8; region::FLASH_SIZE as usize];
        img[0..4].copy_from_slice(b"ROM!");
        img[0x2000] = 0xE9;
        let t = badge_table();
        img[0x8000..0x8000 + t.len()].copy_from_slice(&t);
        img[0x9000] = 0x42; // nvs
        img[0x11000] = 0x77; // a gap: restored too (review-616 L4)
        assert!(backup_steps(&img, false).is_err(), "nvs, storage: a backup restores data only with --force-data");
        let steps = backup_steps(&img, true).unwrap();
        assert_eq!(steps[0].offset, 0x2000);
        // badge_table: gaps below ota_0, between ota_1 and storage, and the 16 MB tail after storage
        let gaps: Vec<(u32, usize)> = steps.iter().filter(|s| s.gap).map(|s| (s.offset, s.data.len())).collect();
        assert_eq!(gaps, [(0x11000, 0xF000), (0x82_0000, 0x32_0000), (0xFF_0000, 0x1_0000)]);
        assert_eq!(steps.len(), 1 + 5 + 3);
        let mut b = FakeBadge::new(&[0xFF; 0xC00]);
        b.flash[0x11000] = 0x33; // v3 bytes in the gap
        b.flash[0..4].copy_from_slice(b"keep");
        execute(&mut b, P, &steps, None).unwrap();
        assert_eq!(&b.flash[0..4], b"keep", "0x0-0x1FFF is never written");
        assert_eq!(
            (b.flash[0x2000], b.flash[0x9000], b.flash[0x11000]),
            (0xE9, 0x42, 0x77),
            "the gap is byte-identical"
        );
        assert!(backup_steps(&img[..0x10000], true).is_err());
    }

    #[test]
    fn a_backup_with_entries_out_of_order_still_finds_every_gap() {
        use crate::region::tests::{entry, table_bytes};
        // ota_1 and ota_0 before nvs and otadata; the last entry by offset ends at 0x820000, the tail gap follows
        let t = table_bytes(
            &[
                entry(0, 0x11, 0x42_0000, 0x40_0000, "ota_1", 0),
                entry(0, 0x10, 0x20000, 0x40_0000, "ota_0", 0),
                entry(1, 0x00, 0xF000, 0x2000, "otadata", 0),
                entry(1, 0x02, 0x9000, 0x6000, "nvs", 0),
            ],
            true,
        );
        let mut img = vec![0xFFu8; region::FLASH_SIZE as usize];
        img[0x8000..0x8000 + t.len()].copy_from_slice(&t);
        img[0x82_0000] = 0x55; // the tail gap
        let steps = backup_steps(&img, true).unwrap();
        let gaps: Vec<(u32, usize)> = steps.iter().filter(|s| s.gap).map(|s| (s.offset, s.data.len())).collect();
        assert_eq!(gaps, [(0x11000, 0xF000), (0x82_0000, 0x7E_0000)]);
        assert_eq!(steps.len(), 1 + 4 + 2);
    }

    #[test]
    fn a_backup_needs_its_sha256_and_a_p4_name() {
        let d = crate::lock::tests::tmpdir("backup");
        let p = d.join("badge-esp32p4-x.bin");
        std::fs::write(&p, b"short").unwrap();
        let mut b = FakeBadge::new(&badge_table());
        assert!(recover_backup(&mut b, P, &p, true).is_err(), "no .sha256");
        std::fs::write(d.join("badge-esp32p4-x.bin.sha256"), "00  badge-esp32p4-x.bin\n").unwrap();
        assert!(recover_backup(&mut b, P, &p, true).is_err(), "mismatch");
        let c6 = d.join("badge-esp32c6-x.bin");
        std::fs::write(&c6, b"x").unwrap();
        assert!(recover_backup(&mut b, P, &c6, true).is_err());
        assert!(!b.wrote());
    }
}
