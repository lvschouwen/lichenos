//! What the booted P4 slot wants on its paired C6 slot (`Target`, from the slot's C6 manifest, `boot_core::c6man`) and
//! what the manager can write at boot when it is not there (`Rescue`, the radio-less recovery bundle in the P4's `c6rec`
//! partition). The kernel builds both after checking their own integrity (the manifest inside the kernel image's
//! SHA-256, the c6rec header's CRC); the manager never sees a format, only parts as the C6 ROM sees them.
use crate::c6rom::{Part, FLASH_SIZE, SECTOR};

/// The C6 kernel slots (boot-core `c6sel::SLOT_AT`, owner decision 2026-12-11): the kernel part of a target or rescue
/// lies at the start of the slot it is for.
pub const SLOT_AT: [u32; 2] = [0x1_0000, 0x40_0000];
pub const SLOT_LEN: u32 = 0x3F_0000;
/// The stage's region (0x0..0x8000).
pub const STAGE_LEN: u32 = 0x8000;

/// The one "no target" of a slot that carries no C6 manifest: the C6 is no condition for its GOOD. Any other reason
/// is a manifest that failed to give a target.
pub const NO_MANIFEST: &str = "no_manifest";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// Slot not 0 or 1.
    Slot,
    /// The stage part is not at 0 inside the stage's region, or not whole words.
    Stage,
    /// The kernel part is not at the slot's start inside the slot, or not whole words.
    Kernel,
}

impl PlanError {
    pub const fn name(self) -> &'static str {
        match self {
            PlanError::Slot => "plan_slot",
            PlanError::Stage => "plan_stage",
            PlanError::Kernel => "plan_kernel",
        }
    }
}

fn check(slot: u8, stage: Part, kernel: Part) -> Result<(), PlanError> {
    if slot > 1 {
        return Err(PlanError::Slot);
    }
    if stage.offset != 0 || stage.len == 0 || stage.len > STAGE_LEN || !stage.len.is_multiple_of(4) {
        return Err(PlanError::Stage);
    }
    let at = SLOT_AT[usize::from(slot)];
    if kernel.offset != at || kernel.len == 0 || kernel.len > SLOT_LEN || !kernel.len.is_multiple_of(4) {
        return Err(PlanError::Kernel);
    }
    debug_assert!(at.is_multiple_of(SECTOR) && at + SLOT_LEN <= FLASH_SIZE);
    Ok(())
}

/// The image the booted P4 slot pairs with, in C6 slot `slot` (= the P4 slot's number).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub slot: u8,
    pub fw_id: u32,
    pub link_major: u8,
    pub stage: Part,
    pub kernel: Part,
}

impl Target {
    pub fn new(slot: u8, fw_id: u32, link_major: u8, stage: Part, kernel: Part) -> Result<Target, PlanError> {
        check(slot, stage, kernel)?;
        Ok(Target { slot, fw_id, link_major, stage, kernel })
    }
}

/// The recovery image (`c6rec`), its kernel part placed at the target's slot: the only image the manager writes at
/// boot, and only ever into that slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rescue {
    pub fw_id: u32,
    pub stage: Part,
    pub kernel: Part,
}

impl Rescue {
    pub fn new(slot: u8, fw_id: u32, stage: Part, kernel: Part) -> Result<Rescue, PlanError> {
        check(slot, stage, kernel)?;
        Ok(Rescue { fw_id, stage, kernel })
    }
}

/// Is a source's image (#734: an SD file's or an upload's bundle header) exactly the manifest `t` of the P4 slot it
/// pairs with? Compared as the ROM sees the parts (length, CRC-32, MD5), not where the bundle puts them; checked before
/// the C6 is touched, so a foreign, older or damaged image is refused without an erase.
pub fn matches(t: &Target, fw_id: u32, stage: Part, kernel: Part) -> Result<(), &'static str> {
    let same = |a: &Part, b: &Part| a.len == b.len && a.crc32 == b.crc32 && a.md5 == b.md5;
    if fw_id != t.fw_id {
        return Err("fw_id");
    }
    if !same(&stage, &t.stage) {
        return Err("stage");
    }
    if !same(&kernel, &t.kernel) {
        return Err("kernel");
    }
    Ok(())
}
