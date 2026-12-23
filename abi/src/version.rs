//! ABI version acceptance and feature discovery (#624).
//!
//! The image header's version is negotiated at load: the kernel accepts `ABI_VERSION_MIN..=ABI_VERSION` and refuses
//! anything else before a byte is copied (kcore `image::validate`, `LoadError::Abi`). Within a version the ABI only
//! grows; an app asks `ABI_QUERY(FEATURES)` which groups of syscalls the running kernel has. A kernel that predates
//! ABI_QUERY answers ENOSYS, which means `feat::BASE` only.
use crate::{err, ABI_VERSION};

/// The oldest image ABI version the kernel still runs.
pub const ABI_VERSION_MIN: u32 = 1;

/// Whether the kernel runs an image whose header says ABI version `v`.
pub const fn accepts(v: u32) -> bool {
    v >= ABI_VERSION_MIN && v <= ABI_VERSION
}

/// ABI_QUERY's selector (a0). Every answer is non-negative, so it never reads as an error code.
pub mod query {
    /// The kernel's ABI version (`ABI_VERSION`).
    pub const VERSION: usize = 0;
    /// The feature bitmap (`feat`).
    pub const FEATURES: usize = 1;
    /// `msg::MSG_MAX`, the largest service message.
    pub const MSG_MAX: usize = 2;
    /// The protocol versions the server of service a1 (`svc::id`) speaks, `msg::service_versions` = min << 8 | cur;
    /// ENOENT for a service that does not exist.
    pub const SERVICE_VERSION: usize = 3;
}

/// Feature groups. One bit names a group of syscalls (`calls::TABLE` gives each syscall's group); bit 31 is never
/// used, so the bitmap is a non-negative result.
pub mod feat {
    /// The v1 base: EXIT WRITE YIELD TICKS SBRK HANDLE_OPEN/USE/CLOSE. Always present.
    pub const BASE: u32 = 1 << 0;
    /// ABI_QUERY itself, PROC_INFO, MEMINFO.
    pub const INFO: u32 = 1 << 1;
    /// TIME_MONO, SLEEP.
    pub const TIME: u32 = 1 << 2;
    /// HANDLE_DUP, HANDLE_INFO.
    pub const HANDLE: u32 = 1 << 3;
    /// NOTIFY_CREATE, NOTIFY_SIGNAL, EVENT_WAIT.
    pub const NOTIFY: u32 = 1 << 4;
    /// TIMER_CREATE, TIMER_SET, TIMER_CANCEL.
    pub const TIMER: u32 = 1 << 5;
    /// SHM_CREATE, SHM_MAP, SHM_UNMAP, SHM_REVOKE.
    pub const SHM: u32 = 1 << 6;
    /// EP_CREATE, IPC_SEND, IPC_RECV, IPC_CALL, IPC_REPLY.
    pub const IPC: u32 = 1 << 7;
    /// SVC_CONNECT.
    pub const SVC: u32 = 1 << 8;
    /// EP_BIND (#778): an app endpoint signals a notification bit when a message waits. Its own bit so an app can ask
    /// instead of probing for ENOSYS; a kernel with IPC but not this reports IPC without it.
    pub const EP_BIND: u32 = 1 << 9;
    /// EP_SIGNAL (#876): a service in its own process signals its clients. A client of such a service asks for it before it
    /// waits on the bit it bound: a kernel without it never raises that bit for the service's events.
    pub const EP_SIGNAL: u32 = 1 << 10;
    pub const ALL: u32 = (1 << 11) - 1;
}

/// The feature bitmap from ABI_QUERY(FEATURES)'s raw result `r`: ENOSYS (an older kernel) or any other error means
/// the base only; BASE is always set, and bits this ABI does not define are dropped.
pub const fn features_from(r: isize) -> u32 {
    // on a 64-bit host isize is wider than a register: anything outside 0..2^31 is not a bitmap (review L6)
    if err::is_code(r) || r < 0 || r > i32::MAX as isize {
        return feat::BASE;
    }
    (r as u32 & feat::ALL) | feat::BASE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_range() {
        assert!(accepts(ABI_VERSION));
        assert!(accepts(ABI_VERSION_MIN));
        assert!(!accepts(0));
        assert!(!accepts(ABI_VERSION + 1));
        assert!(!accepts(99));
        assert!(!accepts(u32::MAX));
    }

    #[test]
    fn features_of_an_old_kernel_are_the_base() {
        assert_eq!(features_from(err::ENOSYS), feat::BASE);
        assert_eq!(features_from(err::EINVAL), feat::BASE);
        assert_eq!(features_from(0), feat::BASE);
        assert_eq!(features_from((feat::IPC | feat::SHM) as isize), feat::BASE | feat::IPC | feat::SHM);
        assert_eq!(features_from(0x7FFF_FFFF), feat::ALL);
        assert_eq!(features_from(-5000), feat::BASE);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(features_from((1 << 32) | feat::IPC as isize), feat::BASE);
        const { assert!(feat::ALL < 1 << 31) };
    }

    #[test]
    fn helper_on_host_is_base() {
        // the host stub of `syscall` answers ENOSYS, like a kernel without ABI_QUERY
        assert_eq!(crate::features(), feat::BASE);
    }
}
