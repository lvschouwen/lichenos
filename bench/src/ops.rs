//! The badge operations behind `write-region`, `read-region` and `run`, over any [`Transport`]. The caller holds the
//! bench lock and has validated the port.
use crate::benchlog;
use crate::error::{bench, refused, BenchError, Result};
use crate::esptool::{After, Invocation, Op};
use crate::logparse;
use crate::region::{self, Allow, Target};
use crate::remote::{Capture, CaptureMode, Remote, RemoteFile, PORT_REFUSED, PORT_REFUSED_MSG, TIMED_OUT};
use crate::transport::{Output, Transport};
use boot_core::partition::Table;
use sha2::{Digest, Sha256};

pub const CAPTURE_PY: &str = include_str!("../remote/capture.py");

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn esptool(t: &mut dyn Transport, port: &str, op: Op, after: After, what: &str) -> Result<Output> {
    let out = t.run(&Remote::Esptool(Invocation::new(port, op, after)))?;
    match out.code {
        0 => Ok(out),
        PORT_REFUSED => refused(PORT_REFUSED_MSG),
        TIMED_OUT => bench(format!("{what}: cut off by its time limit on the flash host")),
        c => bench(format!("{what}: esptool exit {c}: {}", last_line(&out.text()))),
    }
}

fn last_line(s: &str) -> String {
    s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string()
}

/// The chip type esptool reports, as one lowercase word (`esp32p4`), from `chip-id` output.
pub fn chip_of(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.split_once("Chip type:").map(|(_, r)| r.trim().to_string()))?;
    let word: String = line.split_whitespace().next()?.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    (!word.is_empty()).then(|| word.to_ascii_lowercase())
}

/// Refuse unless the chip on the port answers esp32p4.
pub fn require_p4(t: &mut dyn Transport, port: &str) -> Result<()> {
    let out = t.run(&Remote::Esptool(Invocation::new(port, Op::ChipId, After::NoReset)))?;
    if out.code == PORT_REFUSED {
        return refused(PORT_REFUSED_MSG);
    }
    match chip_of(&out.text()) {
        Some(c) if c == "esp32p4" && out.code == 0 => Ok(()),
        Some(c) => refused(format!("the chip on {port} is {c}, not esp32p4")),
        None => refused(format!("no chip answer on {port} (exit {}): {}", out.code, last_line(&out.text()))),
    }
}

/// Read the badge's partition table from 0x8000; the error is why it is unusable.
pub fn read_table(t: &mut dyn Transport, port: &str) -> Result<std::result::Result<Table, String>> {
    let op = Op::ReadFlash { offset: region::TABLE_OFFSET, len: region::TABLE_READ_LEN, file: RemoteFile::Table };
    esptool(t, port, op, After::NoReset, "read the partition table")?;
    let bytes = t.get(RemoteFile::Table)?;
    if bytes.len() != region::TABLE_READ_LEN as usize {
        return bench(format!("partition table read returned {} bytes", bytes.len()));
    }
    if bytes.iter().all(|&b| b == 0xFF) {
        return Ok(Err(region::TABLE_ERASED.into()));
    }
    // #673 L9b: a table that parses but is not sane (above all: without its MD5 entry, as a write cut between its
    // two 256-byte pages leaves it) is no table to trust: nothing is placed by it and no guard reads it
    Ok(region::parse_table(&bytes).and_then(|t| match region::table_sane(&t) {
        Ok(()) => Ok(t),
        Err(why) => Err(format!("{why} (a half-written table?)")),
    }))
}

/// Upload `data` and check the flash host has exactly those bytes.
pub fn upload_checked(t: &mut dyn Transport, data: &[u8], f: RemoteFile) -> Result<()> {
    t.put(data, f)?;
    let out = t.run(&Remote::Sha256(f))?;
    let got = out.text().split_whitespace().next().unwrap_or("").to_string();
    if out.code != 0 || got != sha256_hex(data) {
        return bench(format!("{} arrived damaged on the flash host (sha256 {got})", f.name()));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub target: Target,
    pub bytes: usize,
    pub sha256: String,
}

/// Leave the ROM download mode the checks put the badge in: a hard reset back into its flashed image. Used after a
/// refusal, which by definition wrote nothing; after a failed write the badge is left in download mode on purpose, so
/// it never boots a half-written range.
pub fn release(t: &mut dyn Transport, port: &str) {
    match t.run(&Remote::Esptool(Invocation::new(port, Op::ChipId, After::HardReset))) {
        Ok(o) if o.code == 0 => {
            eprintln!("lichen-bench: nothing written; hard-reset (EN) back into the flashed image");
            benchlog::log(t, "refused, nothing written: hard-reset (EN)");
        }
        _ => eprintln!(
            "lichen-bench: nothing written; the hard-reset (EN) after the refusal failed too (badge may sit in download mode)"
        ),
    }
}

/// `r`, with a [`release`] when it is a refusal. Not when the flash host refused the port itself: then the release
/// would be refused as well, and the badge was never put in download mode by this job.
pub fn released<T>(t: &mut dyn Transport, port: &str, r: Result<T>) -> Result<T> {
    if matches!(&r, Err(BenchError::Refused(m)) if m == PORT_REFUSED_MSG) {
        eprintln!("lichen-bench: the flash host refused the port, so no reset was sent: the badge may still sit in download mode from an earlier step of this job");
    } else if matches!(r, Err(BenchError::Refused(_))) {
        release(t, port);
    } else if matches!(r, Err(BenchError::Bench(_))) {
        eprintln!("lichen-bench: the badge may be left in download mode after this error: write again or recover");
    }
    r
}

/// Write `data` at `offset` after every check (see `region`; `allow` is `--boot-region` and `--force-data`), then
/// verify it by reading it back. `after` is what the badge does once the verify is done. A refusal hard-resets (EN) the
/// badge back into its image.
pub fn write_region(
    t: &mut dyn Transport,
    port: &str,
    offset: u32,
    data: &[u8],
    allow: Allow,
    after: After,
) -> Result<Written> {
    let r = write_region_inner(t, port, offset, data, allow, after);
    released(t, port, r)
}

/// [`write_region`] without the release: a deploy decides itself what a refusal halfway means.
pub fn write_region_inner(
    t: &mut dyn Transport,
    port: &str,
    offset: u32,
    data: &[u8],
    allow: Allow,
    after: After,
) -> Result<Written> {
    require_p4(t, port)?;
    let table = read_table(t, port)?;
    let target = region::check_allow(table.as_ref().map_err(|e| e.as_str()), offset, data.len() as u64, allow)?;
    // a write over 0x8000 replaces the table: it must be one, and it must not lay new partitions over the data
    // partitions of the table on the badge now unless --force-data (review-661 H1)
    if offset <= region::TABLE_OFFSET && offset as u64 + data.len() as u64 > region::TABLE_OFFSET as u64 {
        let at = (region::TABLE_OFFSET - offset) as usize;
        let new = region::validate_table_image(&data[at..])?;
        match (&table, allow.force_data) {
            (_, true) => {}
            (Ok(cur), false) => {
                let hit = region::reshaped_data(cur, &new);
                if !hit.is_empty() {
                    return refused(format!(
                        "the new table lays partitions over the badge's data partitions {}: needs --force-data",
                        hit.join(", ")
                    ));
                }
            }
            // #673: an erased 0x8000 proves nothing (a cut table write) unless this job erased the chip
            (Err(_), false) if allow.chip_erased => {}
            // review-661 N2, #673: an erased, corrupt or half-written table may sit over data nobody can name
            (Err(why), false) => {
                return refused(format!(
                    "the badge's table at 0x8000 is unusable ({why}): the data behind it cannot be guarded, \
                     replacing it needs --force-data"
                ))
            }
        }
    }
    eprintln!("write-region: {} ({} bytes)", target.describe(), data.len());
    upload_checked(t, data, RemoteFile::Write)?;
    esptool(t, port, Op::WriteFlash { offset, file: RemoteFile::Write }, After::NoReset, "write")?;
    esptool(t, port, Op::VerifyFlash { offset, file: RemoteFile::Write }, after, "read-back verify")
        .map_err(|e| BenchError::Bench(format!("the written range does not read back: {e}")))?;
    eprintln!("write-region: read back and verified");
    let reset = if after == After::HardReset { ", hard-reset (EN)" } else { "" };
    let part = match &target {
        Target::Partition { name, .. } => format!(" ({name})"),
        Target::Boot { .. } => " (boot area)".into(),
        Target::Gap { .. } => " (gap)".into(),
    };
    benchlog::log(t, &format!("write-region 0x{offset:x} {} B verified{part}{reset}", data.len()));
    Ok(Written { target, bytes: data.len(), sha256: sha256_hex(data) })
}

/// Read `len` bytes at `offset` (anywhere in the 16 MB flash).
pub fn read_region(t: &mut dyn Transport, port: &str, offset: u32, len: u32) -> Result<Vec<u8>> {
    // an argument refusal touches nothing, so there is nothing to release
    if len == 0 || offset as u64 + len as u64 > region::FLASH_SIZE as u64 {
        return refused(format!("0x{offset:x}+0x{len:x} is not inside the 16 MB flash"));
    }
    let r = read_region_inner(t, port, offset, len);
    released(t, port, r)
}

fn read_region_inner(t: &mut dyn Transport, port: &str, offset: u32, len: u32) -> Result<Vec<u8>> {
    require_p4(t, port)?;
    esptool(t, port, Op::ReadFlash { offset, len, file: RemoteFile::Readback }, After::HardReset, "read")?;
    let data = t.get(RemoteFile::Readback)?;
    if data.len() != len as usize {
        return bench(format!("read returned {} bytes, asked for {len}", data.len()));
    }
    benchlog::log(t, &format!("read-region 0x{offset:x} {len} B, hard-reset (EN)"));
    Ok(data)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOpts {
    /// Image to write first, into the named partition; None = `--reset-only`.
    pub image: Option<(Vec<u8>, String)>,
    pub secs: u32,
    pub boot_secs: u32,
    pub console_baud: u32,
    pub follow: bool,
    pub required: Vec<String>,
    /// Prod profile (#659): pass on `kernel ready` and then this many seconds without a crash or reset; None = the
    /// check profile, which ends at END.
    pub prod_settle: Option<u32>,
    /// Diag console words sent once `kernel ready` shows (#797, as load-ram's `--send`), and each one's reply timeout.
    pub send: Vec<String>,
    pub reply_secs: u32,
    /// The file an `fs upload <path>` or `c6up upload` word sends (#836, #734).
    pub upload: Option<Vec<u8>>,
}

/// `fs upload` or `c6up upload` words and `--upload` come together: one word, one file of at most `UPLOAD_MAX`.
pub fn upload_ok(send: &[String], upload: Option<&[u8]>) -> std::result::Result<(), String> {
    let words = send.iter().filter(|w| w.starts_with("fs upload ") || *w == "c6up upload").count();
    match upload {
        None if words == 0 => Ok(()),
        None => Err("an `fs upload` word needs --upload <file>".into()),
        Some(_) if words != 1 => Err("--upload needs exactly one `--send \"fs upload <path>\"`".into()),
        Some(d) if d.is_empty() || d.len() > crate::remote::UPLOAD_MAX => {
            Err(format!("--upload: 1..={} bytes, not {}", crate::remote::UPLOAD_MAX, d.len()))
        }
        Some(_) => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub log: String,
    pub report: logparse::Report,
    pub problems: Vec<String>,
    pub written: Option<Written>,
    pub capture_code: i32,
    /// From the reset (or the RAM load) to the `lichen-v3 ` banner and to `kernel ready`, as the helper timed them.
    pub banner_ms: Option<u32>,
    pub ready_ms: Option<u32>,
}

impl RunResult {
    pub fn pass(&self) -> bool {
        self.problems.is_empty()
    }
    pub fn verdict(&self) -> &'static str {
        logparse::verdict_code(&self.problems)
    }
    /// ` boot 412 ms` (to `kernel ready` when there is one, else to the banner), or empty.
    pub fn boot_note(&self) -> String {
        self.ready_ms.or(self.banner_ms).map_or(String::new(), |ms| format!(" boot {ms} ms"))
    }
}

/// The helper's last line: `--- capture banner_ms=<n|-> ready_ms=<n|->`.
pub fn capture_times(log: &str) -> (Option<u32>, Option<u32>) {
    let Some(l) = log.lines().rev().find(|l| l.starts_with("--- capture ")) else { return (None, None) };
    let get = |k: &str| l.split_whitespace().find_map(|w| w.strip_prefix(k)).and_then(|v| v.parse().ok());
    (get("banner_ms="), get("ready_ms="))
}

/// Write a kernel image into the named app slot (no reset): the chip, the table and the slot checked first, the image
/// bounds-checked against the slot, and a kernel-only image erases an older bundle's header (#782).
pub fn write_slot(t: &mut dyn Transport, port: &str, data: &[u8], slot: &str) -> Result<Written> {
    require_p4(t, port)?;
    let table = match read_table(t, port)? {
        Ok(tb) => tb,
        Err(why) => return refused(format!("no usable partition table to find slot '{slot}': {why}")),
    };
    let Some(e) = region::find_by_name(&table, slot) else {
        return refused(format!("the badge has no partition '{slot}'"));
    };
    if e.ptype != boot_core::partition::TYPE_APP {
        return refused(format!("partition '{slot}' is not an app slot"));
    }
    let offset = e.offset;
    let data = crate::bundle::prepare(data, e.size)?;
    write_region_inner(t, port, offset, &data, Allow::NONE, After::NoReset)
}

/// Write the image into its slot (unless reset-only), hard-reset into it and judge its boot log. Which slot the stage
/// then boots is the stage's choice (otadata): the verdict is about whatever booted.
pub fn run(t: &mut dyn Transport, port: &str, o: &RunOpts) -> Result<RunResult> {
    let r = run_inner(t, port, o);
    released(t, port, r)
}

fn run_inner(t: &mut dyn Transport, port: &str, o: &RunOpts) -> Result<RunResult> {
    if let Err(why) = upload_ok(&o.send, o.upload.as_deref()) {
        return refused(why);
    }
    let written = match &o.image {
        Some((data, slot)) => Some(write_slot(t, port, data, slot)?),
        None => None,
    };
    t.put_helper(CAPTURE_PY.as_bytes())?;
    if let Some(data) = &o.upload {
        t.put(data, RemoteFile::Upload)?;
    }
    let cap = Capture {
        port: port.to_string(),
        mode: CaptureMode::Reset,
        secs: o.secs,
        boot_secs: o.boot_secs,
        baud: crate::esptool::BAUD,
        console_baud: o.console_baud,
        follow: o.follow,
        ready_secs: o.prod_settle.unwrap_or(0),
        send: o.send.clone(),
        reply_secs: if o.send.is_empty() { 0 } else { o.reply_secs },
    };
    let j = Judge { required: o.required.clone(), follow: o.follow, need_banner: true, prod: o.prod_settle.is_some() };
    let had_write = written.is_some();
    let judged = judge(t.run(&Remote::Capture(cap))?, &j, written).map(|mut r| {
        // an unanswered or refused word fails the run, as on load-ram
        r.problems.extend(crate::loadram::send_problems(&crate::loadram::send_replies(&r.log, &o.send)));
        r.problems.extend(crate::loadram::pace_problems(&r.log));
        r
    });
    match judged {
        // the slot was written: a refusal now is no longer "nothing written"
        Err(BenchError::Refused(m)) if had_write => {
            bench(format!("the slot was written, then the capture was refused: {m}"))
        }
        r => r,
    }
}

/// How a capture is judged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Judge {
    pub required: Vec<String>,
    /// The run was followed to its time limit: a missing END is expected.
    pub follow: bool,
    /// A missing `lichen-v3 ` banner is a problem (a probe may have none: load-ram).
    pub need_banner: bool,
    /// Prod profile: no END is expected, `kernel ready` is required.
    pub prod: bool,
}

/// Turn a capture's output into a verdict. Only the helper's own outcomes (0 END or followed, 3 no END, 5 no banner)
/// are a verdict on the firmware; anything else (esptool could not connect, no python, a crash of the helper) is a
/// bench error, so it can never trigger a recovery write.
pub fn judge(out: Output, j: &Judge, written: Option<Written>) -> Result<RunResult> {
    match out.code {
        0 | 3 | 5 => {}
        PORT_REFUSED => return refused(PORT_REFUSED_MSG),
        4 => return refused("the capture helper says the chip is not an ESP32-P4"),
        2 => return bench("the capture helper refused its arguments"),
        6 => return bench("the capture helper lost its caller (stdin closed)"),
        TIMED_OUT => return bench("the capture was cut off by its time limit on the flash host"),
        c => return bench(format!("the capture helper failed (exit {c}): {}", last_line(&out.text()))),
    }
    let log = out.text();
    let report = logparse::parse(&log);
    let mut problems = logparse::verdict(&report, &j.required);
    if out.code == 5 && !problems.iter().any(|p| p == "no banner") {
        problems.insert(0, "no banner within the boot timeout".into());
    }
    problems.retain(|p| (j.need_banner || p != "no banner") && !((j.follow || j.prod) && p.starts_with("no END")));
    if j.prod && !report.ready {
        problems.push("no kernel ready".into());
    }
    let (banner_ms, ready_ms) = capture_times(&log);
    Ok(RunResult { log, report, problems, written, capture_code: out.code, banner_ms, ready_ms })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::tests::badge_table;
    use crate::transport::fake::FakeBadge;

    const P: &str = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0";
    const RUN_OK: &str = include_str!("../../tools/fixtures/run-ok.log");

    fn badge() -> FakeBadge {
        FakeBadge::new(&badge_table())
    }

    #[test]
    fn chip_of_reads_esptool_output() {
        assert_eq!(
            chip_of("Connecting...\nChip type:          ESP32-P4 (revision v1.0)\n").as_deref(),
            Some("esp32p4")
        );
        assert_eq!(chip_of("Chip type: ESP32-C6 (QFN40)").as_deref(), Some("esp32c6"));
        assert_eq!(chip_of("nothing"), None);
    }

    #[test]
    fn a_write_inside_a_partition_lands_and_is_verified() {
        let mut b = badge();
        let data = vec![0x5A; 0x1800];
        let w = write_region(&mut b, P, 0x20000, &data, Allow::NONE, After::HardReset).unwrap();
        assert_eq!(&b.flash[0x20000..0x21800], &data[..]);
        assert!(matches!(w.target, Target::Partition { ref name, .. } if name == "ota_0"));
        assert_eq!(b.resets, 1, "one hard-reset, at the end of the verify");
        let ops: Vec<String> = b.log.iter().map(|s| s.split(" --after ").nth(1).unwrap_or("").to_string()).collect();
        assert!(ops.iter().any(|s| s.contains("verify-flash")), "{ops:?}");
    }

    #[test]
    fn a_refusal_hard_resets_and_a_failed_write_leaves_the_badge_down() {
        let mut b = badge();
        assert!(write_region(&mut b, P, 0x11000, &[1; 16], Allow::NONE, After::HardReset).is_err());
        assert_eq!(b.resets, 1, "the refusal released the download mode");
        let mut b = badge();
        b.corrupt_write = true;
        assert!(write_region(&mut b, P, 0x20000, &[1; 16], Allow::NONE, After::HardReset).is_err());
        assert_eq!(b.resets, 0, "never boot a range that did not read back");
    }

    #[test]
    fn a_helper_failure_is_a_bench_error_not_a_verdict() {
        for code in [1, 127, 255, 6] {
            let out = Output { code, stdout: b"Traceback ...".to_vec() };
            let e = judge(out, &Judge::default(), None).unwrap_err();
            assert_eq!(e.exit_code(), 4, "exit {code}");
        }
        for code in [0, 3, 5] {
            assert!(judge(Output { code, stdout: Vec::new() }, &Judge::default(), None).is_ok(), "exit {code}");
        }
    }

    #[test]
    fn another_chip_is_refused_before_anything_is_written() {
        let mut b = badge();
        b.chip = "ESP32-C6".into();
        assert!(matches!(
            write_region(&mut b, P, 0x20000, &[1; 16], Allow::NONE, After::HardReset),
            Err(crate::error::BenchError::Refused(_))
        ));
        assert!(!b.wrote());
    }

    #[test]
    fn a_range_outside_the_table_is_refused_before_upload() {
        let mut b = badge();
        assert!(write_region(&mut b, P, 0x11000, &[1; 16], Allow::NONE, After::HardReset).is_err());
        assert!(write_region(&mut b, P, 0x2000, &[1; 16], Allow::NONE, After::HardReset).is_err());
        assert!(!b.wrote());
        assert!(!b.files.contains_key(&RemoteFile::Write));
    }

    #[test]
    fn an_erased_table_refuses_partition_writes_but_not_boot_region_writes() {
        let mut b = FakeBadge::new(&[0xFF; 0xC00]);
        assert!(write_region(&mut b, P, 0x20000, &[1; 16], Allow::NONE, After::HardReset).is_err());
        assert!(!b.wrote());
        write_region(&mut b, P, 0x2000, &[1; 16], Allow::BOOT, After::HardReset).unwrap();
        assert_eq!(b.flash[0x2000], 1);
    }

    #[test]
    fn a_new_partition_table_must_be_valid() {
        let mut b = badge();
        let mut bad = badge_table();
        bad[4] ^= 1; // MD5 no longer matches
        assert!(write_region(&mut b, P, 0x8000, &bad, Allow::BOOT, After::HardReset).is_err());
        assert!(!b.wrote());
        write_region(&mut b, P, 0x8000, &badge_table(), Allow::BOOT, After::HardReset).unwrap();
        // a stage image that also covers 0x8000 is checked at the table's offset
        let mut both = vec![0u8; 0x6000];
        both.extend_from_slice(&bad);
        assert!(write_region(&mut b, P, 0x2000, &both, Allow::BOOT, After::HardReset).is_err());
    }

    #[test]
    fn a_data_partition_needs_force_data_and_nothing_is_written_without() {
        let mut b = FakeBadge::new(&crate::region::tests::v2_table());
        let e = write_region(&mut b, P, 0x11000, &[1; 16], Allow::NONE, After::HardReset).unwrap_err();
        assert!(e.to_string().contains("--force-data"), "{e}");
        assert!(!b.wrote(), "phy_init untouched");
        assert!(write_region(&mut b, P, 0x12000, &[1; 16], Allow::DATA, After::HardReset).is_err(), "the gap");
        assert!(!b.wrote());
        write_region(&mut b, P, 0x82_0000, &[1; 16], Allow::DATA, After::HardReset).unwrap();
        assert_eq!(b.flash[0x82_0000], 1, "coredump, with the flag");
    }

    /// Bench step 3 on the fake: the v2 gap refused without --gap (nothing written), then written, verified and
    /// restored to 0xFF with it.
    #[test]
    fn a_gap_pattern_is_refused_without_the_flag_and_round_trips_with_it() {
        let mut b = FakeBadge::new(&crate::region::tests::v2_table());
        let pat: Vec<u8> = (0..=255u8).cycle().take(0x1000).collect();
        assert!(write_region(&mut b, P, 0x12000, &pat, Allow::NONE, After::HardReset).is_err());
        assert!(!b.wrote());
        let w = write_region(&mut b, P, 0x12000, &pat, Allow::GAP, After::HardReset).unwrap();
        assert_eq!(w.target, Target::Gap { offset: 0x12000, end: 0x13000 });
        assert_eq!(read_region(&mut b, P, 0x12000, 0x1000).unwrap(), pat);
        write_region(&mut b, P, 0x12000, &[0xFF; 0x1000], Allow::GAP, After::HardReset).unwrap();
        assert!(b.flash[0x11000..0x20000].iter().all(|&x| x == 0xFF), "phy_init and the gap as they were");
    }

    #[test]
    fn a_corrupt_current_table_is_replaced_only_with_force_data() {
        let mut corrupt = crate::region::tests::v2_table();
        corrupt[4] ^= 1; // the MD5 no longer matches
        let mut b = FakeBadge::new(&corrupt);
        let e = write_region(&mut b, P, 0x8000, &badge_table(), Allow::BOOT, After::HardReset).unwrap_err();
        assert!(e.to_string().contains("is unusable (the MD5 entry does not match)"), "{e}");
        assert!(!b.wrote());
        let forced = Allow { force_data: true, ..Allow::BOOT };
        write_region(&mut b, P, 0x8000, &badge_table(), forced, After::HardReset).unwrap();
        // #673: an erased table needs the flag too (a cut table write leaves 0x8000 erased over intact data)
        let mut erased = FakeBadge::new(&[0xFF; 0xC00]);
        assert!(write_region(&mut erased, P, 0x8000, &badge_table(), Allow::BOOT, After::HardReset).is_err());
        assert!(!erased.wrote());
        write_region(&mut erased, P, 0x8000, &badge_table(), forced, After::HardReset).unwrap();
    }

    #[test]
    fn a_port_refusal_tries_nothing_more_on_the_port() {
        let mut b = badge();
        b.logger_stuck = true;
        let e = write_region(&mut b, P, 0x20000, &[7; 64], Allow::NONE, After::HardReset).unwrap_err();
        assert_eq!(e.to_string(), format!("refusing: {PORT_REFUSED_MSG}"));
        assert_eq!(b.ops.len(), 1, "no release reset after the port was refused");
    }

    #[test]
    fn a_timed_out_or_orphaned_capture_is_a_bench_error() {
        for code in [6, TIMED_OUT] {
            let e = judge(Output { code, stdout: Vec::new() }, &Judge::default(), None).unwrap_err();
            assert_eq!(e.exit_code(), 4, "exit {code}");
        }
    }

    #[test]
    fn a_bad_write_fails_the_read_back() {
        let mut b = badge();
        b.corrupt_write = true;
        let e = write_region(&mut b, P, 0x20000, &[7; 64], Allow::NONE, After::HardReset).unwrap_err();
        assert!(e.to_string().contains("does not read back"), "{e}");
        assert_eq!(e.exit_code(), 4);
    }

    #[test]
    fn a_damaged_upload_is_never_written() {
        let mut b = badge();
        b.corrupt_upload = true;
        assert!(write_region(&mut b, P, 0x20000, &[7; 64], Allow::NONE, After::HardReset).is_err());
        assert!(!b.wrote());
    }

    #[test]
    fn a_logger_that_keeps_the_port_refuses_the_run() {
        let mut b = badge();
        b.logger_stuck = true;
        let e = write_region(&mut b, P, 0x20000, &[7; 64], Allow::NONE, After::HardReset).unwrap_err();
        assert_eq!(e.exit_code(), 3);
        assert!(!b.wrote());
    }

    #[test]
    fn a_refusal_after_the_slot_write_is_a_bench_error() {
        let mut b = badge();
        b.chip_after_writes = Some((1, "ESP32-C6".into()));
        let e = run(&mut b, P, &opts(Some((vec![0xE9; 64], "ota_0".into())))).unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e}");
        assert!(b.wrote());
    }

    #[test]
    fn a_bad_read_range_never_contacts_the_badge() {
        let mut b = badge();
        assert!(read_region(&mut b, P, 0xFFFFFF, 2).is_err());
        assert!(read_region(&mut b, P, 0, 0).is_err());
        assert!(b.ops.is_empty());
    }

    #[test]
    fn the_serial_log_gets_a_line_per_esptool_step_without_the_port() {
        let mut b = badge();
        write_region(&mut b, P, 0x42_0000, &[7; 92416], Allow::NONE, After::HardReset).unwrap();
        assert_eq!(b.serial_log, ["--- lichen-bench write-region 0x420000 92416 B verified (ota_1), hard-reset (EN)"]);
        read_region(&mut b, P, 0x8000, 0x1000).unwrap();
        assert!(write_region(&mut b, P, 0x11000, &[1; 4], Allow::NONE, After::HardReset).is_err());
        assert_eq!(
            b.serial_log[1..],
            [
                "--- lichen-bench read-region 0x8000 4096 B, hard-reset (EN)",
                "--- lichen-bench refused, nothing written: hard-reset (EN)"
            ]
        );
        assert!(b.serial_log.iter().all(|l| !l.contains("/dev/")));
    }

    #[test]
    fn prod_passes_on_kernel_ready_without_end() {
        let out = |s: &str| Output { code: 0, stdout: s.as_bytes().to_vec() };
        let prod = Judge { need_banner: true, prod: true, ..Judge::default() };
        let ok = judge(
            out("lichen-v3 abc platform esp32p4\nkernel ready\n--- capture banner_ms=120 ready_ms=412\n"),
            &prod,
            None,
        )
        .unwrap();
        assert!(ok.pass(), "{:?}", ok.problems);
        assert_eq!((ok.banner_ms, ok.ready_ms, ok.boot_note().as_str()), (Some(120), Some(412), " boot 412 ms"));
        // #725: the rule keys on the line start only; prod's zero-app boot must pass.
        let zero = judge(out("lichen-v3 abc platform esp32p4\nkernel ready: 0 apps on core 1\n"), &prod, None).unwrap();
        assert!(zero.pass(), "{:?}", zero.problems);
        let none = judge(out("lichen-v3 abc platform esp32p4\n"), &prod, None).unwrap();
        assert_eq!(none.problems, ["no kernel ready"]);
        let crashed = judge(out("lichen-v3 abc platform esp32p4\nkernel ready\npanicked at x\n"), &prod, None).unwrap();
        assert_eq!(crashed.verdict(), "crash");
        let reset = judge(out("lichen-v3 abc platform esp32p4\nkernel ready\nrst:0x7 (USB)\n"), &prod, None).unwrap();
        assert_eq!(reset.verdict(), "reset");
    }

    #[test]
    fn read_region_reads_what_is_there() {
        let mut b = badge();
        b.flash[0x20000..0x20004].copy_from_slice(b"LICH");
        assert_eq!(read_region(&mut b, P, 0x20000, 4).unwrap(), b"LICH");
        assert!(read_region(&mut b, P, 0xFFFFFF, 2).is_err());
    }

    #[test]
    fn an_upload_and_its_word_come_together() {
        let word = |w: &str| vec![w.to_string()];
        let up = word("fs upload /apps/a/app.elf");
        assert!(upload_ok(&word("fs check"), None).is_ok());
        assert!(upload_ok(&up, Some(b"x")).is_ok());
        assert!(upload_ok(&up, None).is_err());
        assert!(upload_ok(&word("fs check"), Some(b"x")).is_err());
        assert!(upload_ok(&[up[0].clone(), up[0].clone()], Some(b"x")).is_err());
        assert!(upload_ok(&up, Some(b"")).is_err());
        assert!(upload_ok(&up, Some(&vec![0; crate::remote::UPLOAD_MAX + 1])).is_err());
        // #734: a C6 bundle over USB is the other upload word
        let c6 = word("c6up upload");
        assert!(upload_ok(&c6, Some(b"x")).is_ok() && upload_ok(&c6, None).is_err());
        assert!(upload_ok(&[c6[0].clone(), up[0].clone()], Some(b"x")).is_err());
    }

    fn opts(image: Option<(Vec<u8>, String)>) -> RunOpts {
        RunOpts {
            upload: None,
            image,
            secs: 20,
            boot_secs: 10,
            console_baud: 115200,
            follow: false,
            required: logparse::default_required(),
            prod_settle: None,
            send: Vec::new(),
            reply_secs: 3,
        }
    }

    #[test]
    fn run_writes_the_slot_resets_and_passes_a_clean_log() {
        let mut b = badge();
        b.capture_output = RUN_OK.as_bytes().to_vec();
        let r = run(&mut b, P, &opts(Some((vec![0xE9; 100], "ota_1".into())))).unwrap();
        assert!(r.pass(), "{:?}", r.problems);
        assert_eq!(b.flash[0x42_0000], 0xE9);
        assert_eq!(b.files.get(&RemoteFile::Capture).map(|v| v.as_slice()), Some(CAPTURE_PY.as_bytes()));
        assert!(b.log.last().unwrap().contains("capture.py reset"));
    }

    #[test]
    fn run_sends_its_words_and_a_refused_one_fails_the_run() {
        let o = RunOpts { send: vec!["svckill 4".into()], reply_secs: 7, ..opts(None) };
        let mut b = badge();
        b.capture_output =
            format!("{RUN_OK}--- send svckill 4\n--- got svckill service=4 state=requested\n--- reply svckill 4 ok\n")
                .into_bytes();
        let r = run(&mut b, P, &o).unwrap();
        assert!(r.pass(), "{:?}", r.problems);
        assert!(b.log.last().unwrap().ends_with("send 7 'svckill 4'"), "{:?}", b.log.last());
        // an err reply and a word that never got its markers both fail the verdict
        b.capture_output =
            format!("{RUN_OK}--- send svckill 4\n--- got svckill err reason=busy\n--- reply svckill 4 err\n")
                .into_bytes();
        assert!(run(&mut b, P, &o).unwrap().problems.iter().any(|p| p.starts_with("send svckill 4")));
        b.capture_output = RUN_OK.as_bytes().to_vec();
        assert!(run(&mut b, P, &o).unwrap().problems.iter().any(|p| p.contains("not_sent")));
    }

    #[test]
    fn run_erases_an_older_bundle_for_a_kernel_only_image_and_refuses_one_past_the_slot() {
        let mut b = badge();
        b.capture_output = RUN_OK.as_bytes().to_vec();
        let with = crate::bundle::tests::bundled(100, 1);
        run(&mut b, P, &opts(Some((with, "ota_1".into())))).unwrap();
        assert_eq!(&b.flash[0x42_0000 + crate::bundle::OFFSET..][..4], b"LSYB");
        run(&mut b, P, &opts(Some((vec![0xE9; 100], "ota_1".into())))).unwrap();
        assert!(b.flash[0x42_0000 + crate::bundle::OFFSET..][..0x1000].iter().all(|&x| x == 0xFF));
        let mut c = badge();
        let big = crate::bundle::tests::sized(&[0xE9; 100], 2, 0x1E_0000);
        assert!(run(&mut c, P, &opts(Some((big, "ota_1".into())))).is_err());
        assert!(!c.wrote());
    }

    #[test]
    fn run_refuses_a_data_partition_or_an_unknown_slot() {
        let mut b = badge();
        assert!(run(&mut b, P, &opts(Some((vec![1; 4], "storage".into())))).is_err());
        assert!(run(&mut b, P, &opts(Some((vec![1; 4], "nope".into())))).is_err());
        assert!(!b.wrote());
    }

    #[test]
    fn reset_only_writes_nothing_and_a_hang_fails() {
        let mut b = badge();
        b.capture_output = RUN_OK.split("BEGIN l2").next().unwrap().as_bytes().to_vec();
        b.capture_code = 3;
        let r = run(&mut b, P, &opts(None)).unwrap();
        assert!(!b.wrote());
        assert!(!r.pass());
        assert!(r.problems.iter().any(|p| p.contains("no END")));
    }

    #[test]
    fn no_banner_within_the_boot_timeout_fails() {
        let out = Output { code: 5, stdout: b"ESP-ROM:esp32p4\n".to_vec() };
        let r = judge(out, &Judge { need_banner: true, ..Judge::default() }, None).unwrap();
        assert!(r.problems.iter().any(|p| p.contains("no banner")));
    }

    #[test]
    fn every_rendered_command_is_valid_shell() {
        let mut b = badge();
        b.capture_output = RUN_OK.as_bytes().to_vec();
        run(&mut b, P, &opts(Some((vec![0xE9; 100], "ota_0".into())))).unwrap();
        for s in &b.log {
            let ok =
                std::process::Command::new("sh").args(["-n", "-c", s]).status().map(|s| s.success()).unwrap_or(true);
            assert!(ok, "sh -n refuses: {s}");
        }
    }

    /// L5: what `remote::render` passes is exactly what the helper's own argument check accepts, for both modes,
    /// with the image path expanded the way the remote shell expands it.
    #[test]
    fn the_rendered_capture_argv_is_what_the_helper_accepts() {
        let has_py = std::process::Command::new("python3").arg("-V").output().is_ok_and(|o| o.status.success());
        if !has_py {
            return;
        }
        let home = crate::lock::tests::tmpdir("contract");
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/remote");
        let check = format!(
            "import sys; sys.path.insert(0, {dir:?}); import capture; sp = capture.split_send(sys.argv[1:]); \
             a = sp and capture.parse_args(sp[0]); print(a, sp); sys.exit(0 if a else 1)"
        );
        for (mode, follow, ready, send) in [
            (CaptureMode::Reset, false, 0, vec![]),
            (CaptureMode::LoadRam, true, 0, vec![]),
            (CaptureMode::Reset, false, 10, vec![]),
            (CaptureMode::LoadRam, true, 0, vec!["ver".to_string(), "run heartbeat".into()]),
        ] {
            let c = Capture {
                port: P.into(),
                mode,
                secs: 30,
                boot_secs: 10,
                baud: 460800,
                console_baud: 115200,
                follow,
                ready_secs: ready,
                reply_secs: if send.is_empty() { 0 } else { 3 },
                send,
            };
            let s = crate::remote::render(&Remote::Capture(c)).unwrap();
            let args = s.split("capture.py ").nth(1).unwrap();
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("python3 -I -c {} {args}", crate::port::shell_quote(&check)))
                .env("HOME", &*home)
                .output()
                .unwrap();
            assert!(out.status.success(), "{mode:?}: the helper refuses {args}: {out:?}");
        }
    }

    #[test]
    fn the_flash_host_helper_uses_only_three_esptool_calls() {
        let imports: Vec<&str> = CAPTURE_PY.lines().filter(|l| l.contains("import") && l.contains("esptool")).collect();
        assert_eq!(imports, ["    from esptool.cmds import detect_chip, load_ram"]);
        let code: String = CAPTURE_PY.split("\"\"\"").enumerate().filter(|(i, _)| i % 2 == 0).map(|(_, s)| s).collect();
        for word in [
            "efuse",
            "write_flash",
            "erase",
            "burn",
            "secure",
            "encrypt",
            "subprocess",
            "os.system",
            "esptool.main",
            "run_stub",
        ] {
            assert!(!code.contains(word), "capture.py mentions {word}");
        }
        let esp_calls: Vec<&str> =
            code.match_indices("esp.").map(|(i, _)| &code[i..i + 14.min(code.len() - i)]).collect();
        assert!(
            esp_calls.iter().all(|c| c.starts_with("esp.hard_reset")
                || c.starts_with("esp._port")
                || c.starts_with("esp.CHIP_NAME")),
            "{esp_calls:?}"
        );
    }
}
