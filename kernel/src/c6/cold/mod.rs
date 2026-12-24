//! Cold C6 code (#770): every function here carries `link_section = ".kcold.text"`, so it goes to KCOLD and adds nothing
//! to resident text (#852 moves the KCOLD globs; this module does not depend on them). Only cold callers (`prodlink`, the
//! system service) reach it, and no `kcold_fn!` trampoline lives here (a trampoline must stay resident).
#[cfg(feature = "dev-bt")]
pub mod bt;
#[cfg(feature = "c6-mgr")]
pub mod lora;
#[cfg(feature = "c6-mgr")]
pub mod netlink;
pub mod radios;
pub mod wifi;
