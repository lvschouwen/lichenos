//! The install decision of one signed package (#640, #864): what `apppkg` verifies, what the card's record says of the
//! app already there (`lichen_abi::apprec`), and the two records the install writes around the ELF. Pure logic; the
//! kernel feeds it the staged package and the old record, and does the three writes in the order `apprec` fixes.
//!
//! Nothing here grants anything: the grants it records are the ELF's own manifest cut to the SD ceiling
//! (`Grants::of`), the same cut every launch makes, shown to the owner at install.
use crate::apppkg::{self, Install, TrustStore};
use crate::elf::{self, CardError};
use lichen_abi::apprec::{self, Action, AppRecord, Grants, Phase, Refusal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The package itself (publisher, signature, hash, ABI, name, the ELF's admission).
    Package(apppkg::Error),
    /// The decision against what is installed (downgrade, other publisher, same version).
    Refused(Refusal),
}

impl PlanError {
    /// The console reply's `reason=`.
    pub const fn name(self) -> &'static str {
        match self {
            PlanError::Package(e) => e.name(),
            PlanError::Refused(r) => r.name(),
        }
    }
}

/// An install that may go ahead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan<'a> {
    pub action: Action,
    /// Where the ELF is in the package.
    pub span: Install,
    /// Written first (phase `Installing`, floor unchanged), then the ELF, then `committed`.
    pub installing: AppRecord<'a>,
    pub committed: AppRecord<'a>,
}

/// Judge `pkg` uploaded for `id` against the trusted `store`, a kernel running `abi`, and `old` (the record on the card,
/// None when there is none). `scratch` receives the ELF's flat image, as in `apppkg::verify`. The signature is checked
/// before the record is consulted, and the ELF is admitted as a launch will admit it.
pub fn plan<'a>(
    pkg: &'a [u8],
    id: &str,
    store: &TrustStore,
    abi: u32,
    old: Option<&AppRecord<'a>>,
    scratch: &mut [u8],
) -> Result<Plan<'a>, PlanError> {
    let v = apppkg::verify_signature(pkg, store, abi).map_err(PlanError::Package)?;
    let m = v.manifest();
    if m.name != id {
        return Err(PlanError::Package(apppkg::Error::NameMismatch));
    }
    let (_, app) = elf::load_installed(v.elf(), id.as_bytes(), scratch).map_err(|e| {
        PlanError::Package(match e {
            CardError::Name => apppkg::Error::NameMismatch,
            _ => apppkg::Error::Elf,
        })
    })?;
    let action = apprec::decide(old, &m.publisher, m.version).map_err(PlanError::Refused)?;
    let new = AppRecord {
        phase: Phase::Installed,
        publisher: m.publisher,
        elf_len: m.elf_len,
        elf_sha256: m.elf_sha256,
        grants: Grants::of(&app.manifest),
        floor: m.version,
        version: m.version,
        title: m.title,
    };
    let elf_len = v.elf().len();
    let span = Install { elf_offset: pkg.len() - elf_len, elf_len, publisher: m.publisher };
    Ok(Plan {
        action,
        span,
        installing: apprec::installing(old, new),
        committed: apprec::committed(&apprec::installing(old, new)),
    })
}

#[cfg(test)]
mod tests;
