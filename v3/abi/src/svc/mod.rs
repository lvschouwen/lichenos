//! The service protocols (#624): ids, versions and payloads. An app reaches a service through SVC_CONNECT(id), which
//! the kernel grants only where the app's manifest names it (deny by default), and talks to it in `msg` messages
//! over IPC_CALL. Each service's protocol has its own version, carried in every header; a server answers a version
//! it does not speak with ENOTSUP and never guesses.
//!
//! Ops are numbered from 1 per service; a reply carries its request's op. Numbers are never reused: a removed op
//! leaves a hole, a changed layout is a new op or a new protocol version.
pub mod fs;
pub mod gfx;
pub mod input;
pub mod proc;
pub mod system;

/// Service ids (the header's `service`, SVC_CONNECT's a0). 0 is never a service.
pub mod id {
    pub const SYSTEM: u16 = 1;
    pub const PROC: u16 = 2;
    pub const FS: u16 = 3;
    pub const GFX: u16 = 4;
    pub const INPUT: u16 = 5;
}

/// The protocol version this ABI defines for service `service`, or None for an unknown id.
pub const fn version(service: u16) -> Option<u8> {
    match service {
        id::SYSTEM => Some(system::VERSION),
        id::PROC => Some(proc::VERSION),
        id::FS => Some(fs::VERSION),
        id::GFX => Some(gfx::VERSION),
        id::INPUT => Some(input::VERSION),
        _ => None,
    }
}

/// Implements `msg::Payload` for a service enum: the service, version and kind constants plus `op`, `put` and `get`
/// delegated to the enum's own `op_of`, `put_body` and `get_body`.
macro_rules! payload {
    ($ty:ident<'a>, $svc:expr, $ver:expr, $kind:expr) => {
        $crate::svc::payload!(@impl $ty<'a>, $svc, $ver, $kind);
    };
    ($ty:ident, $svc:expr, $ver:expr, $kind:expr) => {
        $crate::svc::payload!(@impl $ty, $svc, $ver, $kind);
    };
    (@impl $ty:ty, $svc:expr, $ver:expr, $kind:expr) => {
        impl<'a> $crate::msg::Payload<'a> for $ty {
            const SERVICE: u16 = $svc;
            const VERSION: u8 = $ver;
            const KIND: $crate::msg::Kind = $kind;
            fn op(&self) -> u16 {
                self.op_of()
            }
            fn put(&self, w: &mut $crate::wire::Writer) -> $crate::wire::WireResult<()> {
                self.put_body(w)
            }
            fn get(op: u16, r: &mut $crate::wire::Reader<'a>) -> $crate::wire::WireResult<Self> {
                Self::get_body(op, r)
            }
        }
    };
}
pub(crate) use payload;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_distinct_and_versioned() {
        let ids = [id::SYSTEM, id::PROC, id::FS, id::GFX, id::INPUT];
        for (i, a) in ids.iter().enumerate() {
            assert!(*a != 0 && version(*a).is_some_and(|v| v > 0));
            assert!(ids[i + 1..].iter().all(|b| b != a));
        }
        assert_eq!(version(0), None);
        assert_eq!(version(6), None);
    }
}
