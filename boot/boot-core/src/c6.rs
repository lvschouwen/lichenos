//! The ESP32-C6 boot contract (#735, C2 of the 2026-12-07 C6 directive on #642): the C6 flash layout, the RAM map the
//! stage loads the kernel into, the BootInfo the stage hands the kernel, and the UART ID line the P4 reads. Pure and
//! dependency-free, so the stage (`boot-esp32c6`), the C6 kernel (`v3/c6`) and the bench packer share one definition.
//!
//! C6-local A/B (#734, owner decision 2026-12-11, superseding the single slot of directive §2): the stage boots the slot
//! the selector names (`c6sel`) and never switches on its own. The P4 owns installing and recovering the C6 through its
//! ROM loader; the stage only verifies and loads.
use crate::console::Console;
use crate::crc::crc32_le;
use crate::mem::{MemoryMap, Range};

/// `esp_chip_id_t` ESP_CHIP_ID_ESP32C6, byte 12..14 of an ESP image header.
pub const CHIP_ID: u16 = 13;

// ---- flash ----
/// The C6 ROM loads the second stage from flash 0x0 (IDF `CONFIG_BOOTLOADER_OFFSET_IN_FLASH` for esp32c6). The stage
/// owns the first 32 KB, as IDF's bootloader does (its partition table follows at 0x8000).
pub const STAGE_AT: u32 = 0x0;
pub const STAGE_SLOT: u32 = 0x8000;
/// The kernel slots (#734, owner decision 2026-12-11: C6-local A/B): A at 0x10000 (where the single slot was) and B at
/// 0x400000, 4032 KiB each, every one an ESP image (chip id 13, SHA-256 appended) on a 64 KB MMU page. Which one boots
/// is the selector's (`c6sel`, records at 0x8000 and 0x9000); the stage never picks on its own.
pub use crate::c6sel::{SLOT_AT, SLOT_LEN};
const _: () = assert!(STAGE_AT + STAGE_SLOT <= crate::c6sel::RECORD_AT[0]);

/// Kernel slot `slot` (0 = A, 1 = B; anything else is B's neighbour bit masked off) as a flash range.
pub const fn slot_range(slot: u8) -> Range {
    let at = SLOT_AT[(slot & 1) as usize];
    Range::new(at, at + SLOT_LEN)
}

/// The slot letter for lines and logs.
pub const fn slot_name(slot: u8) -> &'static str {
    if slot & 1 == 0 {
        "a"
    } else {
        "b"
    }
}

// ---- RAM (ESP32-C6 TRM, chapter "System and Memory", internal memory: HP SRAM 512 KB at 0x4080_0000..0x4088_0000, one address for
// instruction and data) ----
pub const SRAM: Range = Range::new(0x4080_0000, 0x4088_0000);
/// The ROM's data and stack while it boots and while its flash routines run: everything from IDF's
/// `bootloader_usable_dram_end` (0x4087C610, esp32c6 bootloader.memory.ld.in) up. The stage calls the ROM's
/// esp_rom_spiflash_read, so nothing it loads may touch this.
pub const ROM_RESERVED: Range = Range::new(0x4087_C610, 0x4088_0000);
/// Where the ROM loads the stage: IDF's iram_loader_seg + dram_seg + stack overhead (0x4086E610..0x4087C610, the same
/// file's ASSERT pins the start). The stage's image, bss and stack all live here.
pub const STAGE_RAM: Range = Range::new(0x4086_E610, 0x4087_C610);
/// The kernel's load window: SRAM below the stage. The stage copies verified segments straight into it (no staging,
/// no trampoline: the two never overlap).
pub const KERNEL_WINDOW: Range = Range::new(0x4080_0000, 0x4086_E610);
const _: () = assert!(KERNEL_WINDOW.end <= STAGE_RAM.start && STAGE_RAM.end <= ROM_RESERVED.start);
/// The flash-mapped windows (TRM "System and Memory", external memory through the cache: 0x4200_0000.., 16 MB). A kernel
/// segment there runs from flash: the stage maps it through the MMU instead of copying it (XIP, `c6xip`).
pub const MAPPED: [Range; 1] = [Range::new(0x4200_0000, 0x4300_0000)];

const WINDOW: [Range; 1] = [KERNEL_WINDOW];
const FORBIDDEN: [Range; 2] = [STAGE_RAM, ROM_RESERVED];
/// What the stage may load a kernel segment into.
pub const KERNEL_MAP: MemoryMap<'static> = MemoryMap { ram: &WINDOW, forbidden: &FORBIDDEN, mapped: &MAPPED };

// ---- BootInfo: stage -> kernel ----
/// a0 at the kernel's entry; a1 is the address of the BootInfo bytes (in the stage's RAM, which the kernel's window
/// never covers, so they stay valid until the kernel reuses that RAM on purpose).
pub const ENTRY_MAGIC: u32 = 0x4C43_3642; // "LC6B"
/// 2 (#734): the slot the stage booted and the selector record that named it. A kernel still reads a version-1
/// BootInfo (an older stage), slot and record unknown.
pub const BOOTINFO_VERSION: u16 = 2;
pub const BOOTINFO_LEN: usize = 52;
const BOOTINFO_V1_LEN: usize = 48;
/// The longest BootInfo a kernel accepts (a newer stage's, append-only); it lives in the stage's RAM.
pub const MAX_BOOTINFO_LEN: usize = 256;

/// Why the flash stayed on DIO (directive §4: never fall back silently). `Qio` is the only success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FlashReason {
    Qio = 0,
    /// Three RDID reads did not agree, or the ID is all zeros or ones: the part cannot be trusted with a status write.
    IdUnstable = 1,
    /// The JEDEC ID is not on the quad-enable allowlist (`c6flash::QE_PARTS`).
    UnknownPart = 2,
    /// The quad-enable bit did not read back set after the status write.
    QeWriteFailed = 3,
    /// The kernel failed its SHA-256 over QIO reads and passed over DIO: the quad lines do not work on this board.
    QioReadBad = 4,
    /// The stage was built with `dio` (a bench comparison build).
    Forced = 5,
    /// The ROM's QIO read-mode call returned an error (QE is set; the mode was put back to DIO).
    QioModeFailed = 6,
    /// The CPU/MSPI clock switch failed, so the flash is not at a known 80 MHz with the 80 MHz dummy fix: no status
    /// write at an unproven read timing (rev-735 M1).
    ClockFailed = 7,
    /// QE is clear and this is not a cold boot: the status write is tried on a power-on/EN reset only, so a crash loop
    /// cannot wear the status register out (rev-735 L3).
    QeNotCold = 8,
    /// QE reads clear on a part whose QE the stage may only read (`c6flash::QeMethod::Sr2Bit1ReadOnly`).
    QeClearReadOnly = 9,
    /// The kernel verified over QIO, but its flash-mapped segments read wrong through the cache over QIO and right
    /// over DIO (`c6xip`): the stage put the flash back to DIO before the jump.
    XipQioBad = 10,
}

impl FlashReason {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Qio,
            1 => Self::IdUnstable,
            2 => Self::UnknownPart,
            3 => Self::QeWriteFailed,
            4 => Self::QioReadBad,
            5 => Self::Forced,
            6 => Self::QioModeFailed,
            7 => Self::ClockFailed,
            8 => Self::QeNotCold,
            9 => Self::QeClearReadOnly,
            10 => Self::XipQioBad,
            _ => return None,
        })
    }
    /// The `reason=` word of the diag line.
    pub fn word(self) -> &'static str {
        match self {
            Self::Qio => "ok",
            Self::IdUnstable => "id-unstable",
            Self::UnknownPart => "unknown-part",
            Self::QeWriteFailed => "qe-write-failed",
            Self::QioReadBad => "qio-verify-failed",
            Self::Forced => "forced",
            Self::QioModeFailed => "qio-mode-failed",
            Self::ClockFailed => "clock-failed",
            Self::QeNotCold => "qe-not-cold-boot",
            Self::QeClearReadOnly => "qe-clear-read-only",
            Self::XipQioBad => "xip-qio-failed",
        }
    }
}

/// What the stage found and did. Little-endian, `BOOTINFO_LEN` bytes, CRC-32 (`crc32_le`) over the bytes before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootInfo {
    /// The commit the stage was built from (8 hex digits as a number).
    pub stage_build: u32,
    /// ROM `rtc_get_reset_reason(0)` (soc/reset_reasons.h numbering).
    pub reset_reason: u32,
    /// manufacturer << 16 | type << 8 | capacity; 0 when the reads did not agree.
    pub jedec: u32,
    /// SR1 | SR2 << 8 | SR3 << 16 as read before any write.
    pub status: u32,
    pub qio: bool,
    pub flash_mhz: u8,
    pub reason: FlashReason,
    pub cpu_mhz: u8,
    /// SYSTIMER microseconds since the chip reset (the counter starts at reset): stage entry, and just before the jump.
    pub t_entry_us: u32,
    pub t_jump_us: u32,
    /// Image bytes read, and the microseconds the read + SHA-256 + copy took.
    pub kernel_len: u32,
    pub load_us: u32,
    /// The kernel slot booted (0 = A, 1 = B); None from a version-1 stage.
    pub slot: Option<u8>,
    /// The selector record that named it (0 or 1); None when no record named it (both absent: slot A) or from a
    /// version-1 stage.
    pub selector: Option<u8>,
    /// The selector's state for that slot (true: TRIAL, a pair the P4 has not confirmed); None from a version-1 stage.
    pub trial: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootInfoError {
    Short,
    Magic,
    Version,
    Crc,
    Reason,
}

impl BootInfo {
    pub fn to_bytes(&self) -> [u8; BOOTINFO_LEN] {
        let mut b = [0u8; BOOTINFO_LEN];
        b[0..4].copy_from_slice(&ENTRY_MAGIC.to_le_bytes());
        b[4..6].copy_from_slice(&BOOTINFO_VERSION.to_le_bytes());
        b[6..8].copy_from_slice(&(BOOTINFO_LEN as u16).to_le_bytes());
        for (i, w) in [self.stage_build, self.reset_reason, self.jedec, self.status].iter().enumerate() {
            b[8 + 4 * i..12 + 4 * i].copy_from_slice(&w.to_le_bytes());
        }
        b[24] = self.qio as u8;
        b[25] = self.flash_mhz;
        b[26] = self.reason as u8;
        b[27] = self.cpu_mhz;
        for (i, w) in [self.t_entry_us, self.t_jump_us, self.kernel_len, self.load_us].iter().enumerate() {
            b[28 + 4 * i..32 + 4 * i].copy_from_slice(&w.to_le_bytes());
        }
        // 0xFF: unknown (never written by a version-2 stage for the slot)
        b[44] = self.slot.unwrap_or(0xFF);
        b[45] = self.selector.unwrap_or(0xFF);
        b[46] = self.trial.map_or(0xFF, u8::from);
        let crc = crc32_le(0, &b[..BOOTINFO_LEN - 4]);
        b[BOOTINFO_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self, BootInfoError> {
        if b.len() < 8 {
            return Err(BootInfoError::Short);
        }
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        if w(0) != ENTRY_MAGIC {
            return Err(BootInfoError::Magic);
        }
        // From version 2 on the layout only grows at its end: a newer stage (one stage serves two kernel slots of
        // different builds, #734) hands an older kernel a longer BootInfo whose known prefix it still reads.
        let len = match (u16::from_le_bytes([b[4], b[5]]), u16::from_le_bytes([b[6], b[7]]) as usize) {
            (1, BOOTINFO_V1_LEN) => BOOTINFO_V1_LEN,
            (v, n) if v >= BOOTINFO_VERSION && (BOOTINFO_LEN..=MAX_BOOTINFO_LEN).contains(&n) => n,
            _ => return Err(BootInfoError::Version),
        };
        if b.len() < len {
            return Err(BootInfoError::Short);
        }
        if crc32_le(0, &b[..len - 4]) != w(len - 4) {
            return Err(BootInfoError::Crc);
        }
        let byte = |i: usize| (len >= BOOTINFO_LEN && b[i] <= 1).then_some(b[i]);
        Ok(BootInfo {
            stage_build: w(8),
            reset_reason: w(12),
            jedec: w(16),
            status: w(20),
            qio: b[24] != 0,
            flash_mhz: b[25],
            reason: FlashReason::from_u8(b[26]).ok_or(BootInfoError::Reason)?,
            cpu_mhz: b[27],
            t_entry_us: w(28),
            t_jump_us: w(32),
            kernel_len: w(36),
            load_us: w(40),
            slot: byte(44),
            selector: byte(45),
            trial: byte(46).map(|t| t == 1),
        })
    }
}

/// After a failed kernel load: retry over DIO when the load ran over QIO, whatever the error. The header is the first
/// QIO read, so broken quad lines show up as a bad magic or segment count as often as a bad hash; parking instead would
/// park on every boot, QE being set for good. Over DIO there is nothing left to try.
pub const fn dio_retry(qio: bool) -> Option<FlashReason> {
    if qio {
        Some(FlashReason::QioReadBad)
    } else {
        None
    }
}

// ---- the crash-loop record (rev-735 L5): LP SRAM, kept across system and watchdog resets ----
/// LP SRAM (TRM "System and Memory": 16 KB at 0x5000_0000, soc.h SOC_RTC_DRAM_LOW) survives every reset but power-on;
/// its top 16 bytes hold this record. Neither the ROM's boot path nor this firmware uses LP SRAM for anything else yet;
/// the LP core will get the rest. A power-on leaves junk, which the magic and CRC turn into "no record".
pub const BOOT_RECORD_AT: u32 = 0x5000_3FF0;
pub const BOOT_RECORD_LEN: usize = 16;
const RECORD_MAGIC: u32 = 0x5243_364C; // "L6CR"
/// Watchdog resets in a row after which the stage parks instead of starting the kernel again: a kernel that crashes
/// after its ID line must not look alive to the P4's boot check by printing that line every few seconds.
pub const CRASH_LIMIT: u32 = 3;

/// The reset reasons that are a watchdog (soc/esp32c6/include/soc/reset_reasons.h): MWDT0/1 and the RWDT on the core
/// or the CPU, the RWDT on the whole system, the super watchdog.
pub const fn is_watchdog_reset(reason: u32) -> bool {
    matches!(reason, 0x07 | 0x08 | 0x09 | 0x0B | 0x0D | 0x10 | 0x11 | 0x12)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BootRecord {
    /// Watchdog resets since the kernel last ran healthy.
    pub watchdog_resets: u32,
    pub last_reason: u32,
}

impl BootRecord {
    pub fn to_bytes(&self) -> [u8; BOOT_RECORD_LEN] {
        let mut b = [0u8; BOOT_RECORD_LEN];
        b[0..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&self.watchdog_resets.to_le_bytes());
        b[8..12].copy_from_slice(&self.last_reason.to_le_bytes());
        let crc = crc32_le(0, &b[..12]);
        b[12..16].copy_from_slice(&crc.to_le_bytes());
        b
    }
    /// `None` for junk (a power-on) or a torn write.
    pub fn from_bytes(b: &[u8; BOOT_RECORD_LEN]) -> Option<Self> {
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        (w(0) == RECORD_MAGIC && w(12) == crc32_le(0, &b[..12]))
            .then(|| BootRecord { watchdog_resets: w(4), last_reason: w(8) })
    }
}

/// What the stage does with this boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootDecision {
    Boot,
    /// `CRASH_LIMIT` watchdog resets in a row: park, no ID line, the P4 recovers the C6.
    CrashLoop,
}

/// The stage's step at entry: a watchdog reset counts, any other reset starts from zero (the kernel clears the count
/// itself once it has run healthy, `BootRecord::default()`).
pub fn next_boot(prev: Option<BootRecord>, reason: u32) -> (BootRecord, BootDecision) {
    let n = if is_watchdog_reset(reason) { prev.map_or(0, |r| r.watchdog_resets).saturating_add(1) } else { 0 };
    let rec = BootRecord { watchdog_resets: n, last_reason: reason };
    (rec, if n >= CRASH_LIMIT { BootDecision::CrashLoop } else { BootDecision::Boot })
}

// ---- the UART ID line (the P4's boot check, plan decision d step 2) ----
/// What the kernel reports about itself; the rest comes from the stage's BootInfo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ident {
    /// The C6 firmware id: the kernel build's commit (8 hex digits as a number). The link HELLO's build_id carries the
    /// same value, and c6img v2's fw_id (plan decision a).
    pub fw_id: u32,
    pub link_major: u8,
    pub link_minor: u8,
    /// The CPU clock the kernel measured (cycles against SYSTIMER), not the one the stage asked for.
    pub cpu_mhz: u32,
}

/// The line prefix the P4 matches. The line is one `\n`-terminated ASCII line of `key=value` words, the first four in
/// this order (#735): `lichen-c6 fw=<8 hex> link=<major>.<minor> rst=<n> flash=<qio|dio><MHz>`, then `cpu=<MHz>`,
/// `jedec=<6 hex>` and `boot_ms=<ms from reset to the jump>`.
pub const ID_PREFIX: &str = "lichen-c6 ";

pub fn write_id_line<C: Console>(c: &mut C, id: &Ident, b: Option<&BootInfo>) {
    c.puts(ID_PREFIX);
    c.puts("fw=");
    hex(c, id.fw_id, 8);
    c.puts(" link=");
    c.dec(id.link_major as u32);
    c.put(b'.');
    c.dec(id.link_minor as u32);
    c.puts(" rst=");
    match b {
        Some(b) => c.dec(b.reset_reason),
        None => c.put(b'?'),
    }
    c.puts(" flash=");
    match b {
        Some(b) => {
            c.puts(if b.qio { "qio" } else { "dio" });
            c.dec(b.flash_mhz as u32);
        }
        None => c.put(b'?'),
    }
    c.puts(" cpu=");
    c.dec(id.cpu_mhz);
    if let Some(b) = b {
        c.puts(" jedec=");
        hex(c, b.jedec, 6);
        c.puts(" boot_ms=");
        c.dec(b.t_jump_us / 1000);
        if let Some(s) = b.slot {
            c.puts(" slot=");
            c.puts(slot_name(s));
        }
        if let Some(t) = b.trial {
            c.puts(if t { " sel=trial" } else { " sel=good" });
        }
    }
    c.put(b'\n');
}

/// What the P4 reads from the ID line (#734: the manager's boot check). Fields it does not know are skipped; a field it
/// needs and cannot parse makes the line no ID line at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdLine {
    pub fw_id: u32,
    pub link_major: u8,
    /// None: `rst=?` (no BootInfo).
    pub reset_reason: Option<u32>,
    /// None: an older C6 that does not say.
    pub slot: Option<u8>,
    /// The selector's state for that slot (true: TRIAL); None: an older C6.
    pub trial: Option<bool>,
}

impl IdLine {
    /// The C6 came up from a watchdog reset: the image runs but keeps dying (rev-735 delta review on #734).
    pub fn watchdog(&self) -> bool {
        self.reset_reason.is_some_and(is_watchdog_reset)
    }
}

/// Parse one UART line (without or with its `\n`; leading bytes before the prefix are skipped, as the P4's log
/// stamps and a half-read previous line put them there).
pub fn parse_id_line(line: &[u8]) -> Option<IdLine> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let at = line.windows(ID_PREFIX.len()).position(|w| w == ID_PREFIX.as_bytes())?;
    let (mut fw, mut major, mut rst, mut slot, mut trial) = (None, None, None, None, None);
    for word in line[at + ID_PREFIX.len()..].split(|&b| b == b' ') {
        let Some(eq) = word.iter().position(|&b| b == b'=') else { continue };
        let (k, v) = (&word[..eq], &word[eq + 1..]);
        match k {
            b"fw" if v.len() == 8 => fw = parse_hex(v),
            b"link" => major = v.split(|&b| b == b'.').next().and_then(parse_dec).and_then(|m| u8::try_from(m).ok()),
            b"rst" => rst = parse_dec(v),
            b"sel" => {
                trial = match v {
                    b"trial" => Some(true),
                    b"good" => Some(false),
                    _ => None,
                }
            }
            b"slot" => {
                slot = match v {
                    b"a" => Some(0),
                    b"b" => Some(1),
                    _ => None,
                }
            }
            _ => {}
        }
    }
    Some(IdLine { fw_id: fw?, link_major: major?, reset_reason: rst, slot, trial })
}

/// Bytes of one UART line `IdScan` keeps; the ID line is about 110.
pub const ID_LINE_MAX: usize = 192;

/// The P4's reader of the C6's UART: bytes in as they arrive, an `IdLine` out at the end of a line that is one. A line
/// longer than `ID_LINE_MAX` is dropped whole (its tail is no line start), so a cut never parses as half an ID.
pub struct IdScan {
    buf: [u8; ID_LINE_MAX],
    len: usize,
    overflow: bool,
}

impl IdScan {
    pub const fn new() -> IdScan {
        IdScan { buf: [0; ID_LINE_MAX], len: 0, overflow: false }
    }

    pub fn feed(&mut self, b: u8) -> Option<IdLine> {
        if b == b'\n' {
            let line = (!self.overflow).then(|| parse_id_line(&self.buf[..self.len])).flatten();
            (self.len, self.overflow) = (0, false);
            return line;
        }
        match self.buf.get_mut(self.len) {
            Some(slot) => {
                *slot = b;
                self.len += 1;
            }
            None => self.overflow = true,
        }
        None
    }
}

impl Default for IdScan {
    fn default() -> IdScan {
        IdScan::new()
    }
}

fn parse_hex(v: &[u8]) -> Option<u32> {
    v.iter().try_fold(0u32, |a, &c| Some(a << 4 | (c as char).to_digit(16)?))
}

fn parse_dec(v: &[u8]) -> Option<u32> {
    if v.is_empty() || v.len() > 9 {
        return None;
    }
    v.iter().try_fold(0u32, |a, &c| Some(a * 10 + (c as char).to_digit(10)?))
}

/// The diag line for a flash left on DIO (#735: `flash_mode=dio reason=…`); nothing when it runs QIO.
pub fn write_flash_diag<C: Console>(c: &mut C, b: &BootInfo) {
    if b.qio {
        return;
    }
    c.puts("diag flash_mode=dio reason=");
    c.puts(b.reason.word());
    c.puts(" jedec=");
    hex(c, b.jedec, 6);
    c.puts(" sr=");
    hex(c, b.status, 6);
    c.put(b'\n');
}

/// `digits` lowercase hex digits, no prefix.
fn hex<C: Console>(c: &mut C, v: u32, digits: u32) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for i in (0..digits).rev() {
        c.put(HEX[((v >> (i * 4)) & 0xF) as usize]);
    }
}

/// The 8 hex digits of a build id (`git rev-parse --short=8`) as a number; anything else is 0 (an unknown build).
pub const fn parse_build_id(s: &str) -> u32 {
    let b = s.as_bytes();
    if b.len() < 8 {
        return 0;
    }
    let mut v = 0u32;
    let mut i = 0;
    while i < 8 {
        let d = match b[i] {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' => c - b'a' + 10,
            c @ b'A'..=b'F' => c - b'A' + 10,
            _ => return 0,
        };
        v = v << 4 | d as u32;
        i += 1;
    }
    v
}

/// SYSTIMER ticks (16 MHz: XTAL 40 MHz / 2.5, TRM chapter "System Timer") to microseconds, without overflow for 2^64 ticks.
pub const fn systimer_us(ticks: u64) -> u64 {
    ticks / 16
}

/// The CPU clock from `cycles` counted over `ticks` SYSTIMER ticks, rounded to the nearest MHz (integer only).
pub const fn measured_mhz(cycles: u64, ticks: u64) -> u32 {
    if ticks == 0 {
        return 0;
    }
    ((cycles * 16 + ticks / 2) / ticks) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem::SegClass;
    use std::string::String;
    use std::vec::Vec;

    struct Buf(Vec<u8>);
    impl Console for Buf {
        fn put(&mut self, b: u8) {
            self.0.push(b);
        }
    }
    fn text(f: impl FnOnce(&mut Buf)) -> String {
        let mut b = Buf(Vec::new());
        f(&mut b);
        String::from_utf8(b.0).unwrap()
    }

    fn info() -> BootInfo {
        BootInfo {
            stage_build: 0xbb5a_5465,
            reset_reason: 1,
            jedec: 0x00c8_4017,
            status: 0x0002_0000,
            qio: true,
            flash_mhz: 80,
            reason: FlashReason::Qio,
            cpu_mhz: 160,
            t_entry_us: 41_000,
            t_jump_us: 63_900,
            kernel_len: 12_345,
            load_us: 2_100,
            slot: Some(1),
            selector: Some(0),
            trial: Some(true),
        }
    }

    #[test]
    fn bootinfo_round_trips_and_refuses_damage() {
        let b = info().to_bytes();
        assert_eq!(BootInfo::from_bytes(&b), Ok(info()));
        assert_eq!(&b[0..4], b"B6CL", "magic LC6B little-endian");
        for i in 0..BOOTINFO_LEN {
            let mut d = b;
            d[i] ^= 0x10;
            assert!(BootInfo::from_bytes(&d).is_err(), "byte {i} flipped");
        }
        assert_eq!(BootInfo::from_bytes(&b[..BOOTINFO_LEN - 1]), Err(BootInfoError::Short));
        let mut v = b;
        v[4] = 0;
        assert_eq!(BootInfo::from_bytes(&v), Err(BootInfoError::Version), "version 0");
        v[4] = 3; // a newer version with no CRC over its new bytes: refused by the CRC
        assert_eq!(BootInfo::from_bytes(&v), Err(BootInfoError::Crc));
        // a reason the kernel does not know is refused, even with a good CRC
        let mut r = info();
        r.reason = FlashReason::Forced;
        let mut rb = r.to_bytes();
        rb[26] = 0xEE;
        let crc = crc32_le(0, &rb[..BOOTINFO_LEN - 4]);
        rb[BOOTINFO_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(BootInfo::from_bytes(&rb), Err(BootInfoError::Reason));
    }

    /// #734: a kernel booted by an older (version-1) stage still reads its BootInfo, slot and record unknown; a
    /// version-2 stage that booted slot A by default (no record) says so.
    #[test]
    fn a_version_1_bootinfo_still_reads_and_no_record_is_reported() {
        let b = info().to_bytes();
        let mut v1 = [0u8; BOOTINFO_V1_LEN];
        v1[..44].copy_from_slice(&b[..44]);
        v1[4..6].copy_from_slice(&1u16.to_le_bytes());
        v1[6..8].copy_from_slice(&(BOOTINFO_V1_LEN as u16).to_le_bytes());
        let crc = crc32_le(0, &v1[..44]);
        v1[44..].copy_from_slice(&crc.to_le_bytes());
        let got = BootInfo::from_bytes(&v1).unwrap();
        assert_eq!((got.slot, got.selector, got.trial, got.kernel_len), (None, None, None, 12_345));
        let mut d = info();
        (d.slot, d.selector, d.trial) = (Some(0), None, Some(false));
        assert_eq!(BootInfo::from_bytes(&d.to_bytes()), Ok(d));
        // a version-1 header with the version-2 length is refused
        let mut mixed = b;
        mixed[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(BootInfo::from_bytes(&mixed), Err(BootInfoError::Version));
        // a newer stage's longer BootInfo (version 3, 8 more bytes): this kernel reads its known prefix
        let mut v3 = std::vec::Vec::from(&b[..BOOTINFO_LEN - 4]);
        v3.extend_from_slice(&[7; 8]);
        v3[4..6].copy_from_slice(&3u16.to_le_bytes());
        let n = v3.len() + 4;
        v3[6..8].copy_from_slice(&(n as u16).to_le_bytes());
        let crc = crc32_le(0, &v3);
        v3.extend_from_slice(&crc.to_le_bytes());
        assert_eq!(BootInfo::from_bytes(&v3), Ok(info()));
        let mut short = v3.clone();
        short[6..8].copy_from_slice(&((BOOTINFO_LEN - 4) as u16).to_le_bytes());
        assert_eq!(BootInfo::from_bytes(&short), Err(BootInfoError::Version), "shorter than version 2");
    }

    /// #734: the P4 reads back what the kernel writes, including the slot; junk before the prefix is skipped and a
    /// watchdog reset is visible.
    #[test]
    fn the_id_line_parses_back_with_its_slot_and_reset_reason() {
        struct Buf(std::vec::Vec<u8>);
        impl Console for Buf {
            fn put(&mut self, b: u8) {
                self.0.push(b);
            }
        }
        let id = Ident { fw_id: 0x9279_c5e8, link_major: 1, link_minor: 2, cpu_mhz: 160 };
        let mut b = Buf(std::vec::Vec::new());
        write_id_line(&mut b, &id, Some(&info()));
        let got = parse_id_line(&b.0).unwrap();
        assert_eq!(
            got,
            IdLine { fw_id: 0x9279_c5e8, link_major: 1, reset_reason: Some(1), slot: Some(1), trial: Some(true) }
        );
        assert!(!got.watchdog());
        let stamped = b"[  1.0] c6log lichen-c6 fw=0c41ceff link=1.1 rst=7 flash=dio80 cpu=160 jedec=204017 boot_ms=83";
        let old = parse_id_line(stamped).unwrap();
        assert_eq!((old.fw_id, old.slot, old.watchdog()), (0x0c41_ceff, None, true), "an older C6 has no slot=");
        let mut none = Buf(std::vec::Vec::new());
        write_id_line(&mut none, &id, None);
        assert_eq!(parse_id_line(&none.0).map(|l| l.reset_reason), Some(None), "rst=? without a BootInfo");
        assert_eq!(parse_id_line(b"lichen-c6 fw=12zz5678 link=1.1"), None, "a bad fw id");
        assert_eq!(parse_id_line(b"lichen-c6 link=1.1 rst=1"), None, "no fw id");
        assert_eq!(parse_id_line(b"c6 up s=10 fw=12345678"), None, "not an ID line");
    }

    #[test]
    fn the_uart_scan_finds_the_id_line_among_others_and_drops_an_overlong_one() {
        let mut s = IdScan::new();
        let feed = |s: &mut IdScan, bytes: &[u8]| bytes.iter().filter_map(|&b| s.feed(b)).collect::<std::vec::Vec<_>>();
        assert!(feed(&mut s, b"ESP-ROM:esp32c6\r\nc6 up s=1\n").is_empty());
        let got = feed(&mut s, b"lichen-c6 fw=0c41ceff link=1.1 rst=1 slot=b sel=trial\n");
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].fw_id, got[0].slot, got[0].trial), (0x0c41_ceff, Some(1), Some(true)));
        // an ID line whose start was lost in a long line is not one
        let mut long = std::vec![b'x'; ID_LINE_MAX];
        long.extend_from_slice(b"lichen-c6 fw=0c41ceff link=1.1\n");
        assert!(feed(&mut s, &long).is_empty());
        assert_eq!(feed(&mut s, b"lichen-c6 fw=0c41ceff link=1.1\n").len(), 1, "the next line is read again");
    }

    #[test]
    fn every_reason_round_trips() {
        for v in 0..=255u8 {
            if let Some(r) = FlashReason::from_u8(v) {
                assert_eq!(r as u8, v);
                assert!(!r.word().is_empty());
            }
        }
        assert_eq!(FlashReason::from_u8(10), Some(FlashReason::XipQioBad));
        assert_eq!(FlashReason::XipQioBad.word(), "xip-qio-failed");
        assert_eq!(FlashReason::from_u8(11), None);
    }

    #[test]
    fn the_id_line_has_the_four_fields_first() {
        let id = Ident { fw_id: 0x1a2b_3c4d, link_major: 1, link_minor: 2, cpu_mhz: 160 };
        let s = text(|c| write_id_line(c, &id, Some(&info())));
        assert_eq!(
            s,
            "lichen-c6 fw=1a2b3c4d link=1.2 rst=1 flash=qio80 cpu=160 jedec=c84017 boot_ms=63 slot=b sel=trial\n"
        );
        let mut dio = info();
        dio.qio = false;
        dio.reason = FlashReason::UnknownPart;
        let s = text(|c| write_id_line(c, &id, Some(&dio)));
        assert!(s.contains(" flash=dio80 "), "{s}");
        // no BootInfo (a RAM run, or a damaged one): the fields are still there, as '?'
        let s = text(|c| write_id_line(c, &id, None));
        assert_eq!(s, "lichen-c6 fw=1a2b3c4d link=1.2 rst=? flash=? cpu=160\n");
    }

    #[test]
    fn a_dio_flash_always_says_why() {
        assert_eq!(text(|c| write_flash_diag(c, &info())), "", "QIO: no diag line");
        let mut b = info();
        b.qio = false;
        b.reason = FlashReason::UnknownPart;
        b.jedec = 0x0020_4017;
        b.status = 0x0000_0200;
        assert_eq!(
            text(|c| write_flash_diag(c, &b)),
            "diag flash_mode=dio reason=unknown-part jedec=204017 sr=000200\n"
        );
    }

    #[test]
    fn a_failed_qio_load_is_always_retried_on_dio() {
        assert_eq!(dio_retry(true), Some(FlashReason::QioReadBad));
        assert_eq!(dio_retry(false), None);
    }

    #[test]
    fn watchdog_resets_in_a_row_park_the_stage() {
        let (r, d) = next_boot(None, 1);
        assert_eq!((r.watchdog_resets, d), (0, BootDecision::Boot), "power-on, no record");
        let mut rec = None;
        let mut seen = std::vec::Vec::new();
        for _ in 0..4 {
            let (r, d) = next_boot(rec, 9);
            seen.push(d);
            rec = BootRecord::from_bytes(&r.to_bytes());
        }
        assert_eq!(seen, [BootDecision::Boot, BootDecision::Boot, BootDecision::CrashLoop, BootDecision::CrashLoop]);
        // a non-watchdog reset (power-on, software, the P4's EN) starts over; so does the kernel's healthy clear
        assert_eq!(next_boot(rec, 3).0.watchdog_resets, 0);
        assert_eq!(next_boot(Some(BootRecord::default()), 7).1, BootDecision::Boot);
        for r in [0x07, 0x08, 0x09, 0x0B, 0x0D, 0x10, 0x11, 0x12] {
            assert!(is_watchdog_reset(r), "{r:#x}");
        }
        for r in [0x01, 0x03, 0x05, 0x06, 0x0C, 0x0F, 0x14, 0x15, 0x16, 0x18] {
            assert!(!is_watchdog_reset(r), "{r:#x}");
        }
    }

    #[test]
    fn a_junk_record_is_no_record() {
        let b = BootRecord { watchdog_resets: 2, last_reason: 9 }.to_bytes();
        assert_eq!(BootRecord::from_bytes(&b), Some(BootRecord { watchdog_resets: 2, last_reason: 9 }));
        for i in 0..BOOT_RECORD_LEN {
            let mut d = b;
            d[i] ^= 4;
            assert_eq!(BootRecord::from_bytes(&d), None, "byte {i}");
        }
        assert_eq!(BootRecord::from_bytes(&[0xFF; BOOT_RECORD_LEN]), None);
        assert!(!SRAM.contains(BOOT_RECORD_AT, 16) && !KERNEL_MAP.ram.iter().any(|r| r.overlaps(BOOT_RECORD_AT, 16)));
    }

    #[test]
    fn build_ids() {
        assert_eq!(parse_build_id("bb5a5465"), 0xbb5a_5465);
        assert_eq!(parse_build_id("BB5A5465-dirty"), 0xbb5a_5465);
        assert_eq!(parse_build_id("0"), 0);
        assert_eq!(parse_build_id("bb5a546g"), 0);
    }

    #[test]
    fn clock_measurement_is_integer_and_rounds() {
        // 1 ms of SYSTIMER (16_000 ticks) at 160 MHz is 160_000 cycles
        assert_eq!(measured_mhz(160_000, 16_000), 160);
        assert_eq!(measured_mhz(40_000, 16_000), 40);
        assert_eq!(measured_mhz(159_990, 16_000), 160);
        assert_eq!(measured_mhz(1, 0), 0);
        assert_eq!(systimer_us(16_000_000), 1_000_000);
    }

    #[test]
    fn the_kernel_map_keeps_the_stage_and_the_rom_safe() {
        let m = KERNEL_MAP;
        assert_eq!(m.classify(0x4080_0000, 0x100), SegClass::Ram);
        assert_eq!(m.classify(KERNEL_WINDOW.end - 4, 4), SegClass::Ram);
        assert_eq!(m.classify(KERNEL_WINDOW.end - 4, 8), SegClass::Forbidden, "into the stage");
        assert_eq!(m.classify(0x4087_D000, 4), SegClass::Forbidden, "the ROM's data");
        assert_eq!(m.classify(0x4200_0020, 0x1000), SegClass::Mapped, "XIP (c6xip)");
        assert_eq!(m.classify(0x4000_0000, 4), SegClass::Outside, "ROM");
        assert!(SRAM.contains(KERNEL_WINDOW.start, ROM_RESERVED.end - KERNEL_WINDOW.start));
    }
}
