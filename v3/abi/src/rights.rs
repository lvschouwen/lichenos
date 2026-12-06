//! Handle kinds and rights (#624). A handle is a non-zero number with no meaning outside the process holding it
//! (today gen << 8 | index, kcore handles.rs); its kind and rights live in the kernel's table, never in the number,
//! so an app cannot forge rights by changing bits. 0 is never a handle: it means "none" in every layout.
//!
//! Rights only shrink: HANDLE_DUP and an IPC transfer give a subset of what the source holds (`derive`), and
//! REVOKE never leaves the creator's own handle, so only the creator of a shared-memory object can revoke the copies.
//! The creator's handle (the one holding REVOKE) cannot move either: it hands out reduced dups, never itself, so an
//! object is never left without its revoker (#624 review M3).
use crate::err;
use crate::wire::wire_enum;

wire_enum! {
    /// What a handle names. HANDLE_INFO returns it in bits 16..23.
    pub enum Kind {
        /// v1's HANDLE_OPEN test handle (no object behind it).
        Legacy = 1,
        /// A notification word: SIGNAL sets bits, WAIT takes them (EVENT_WAIT).
        Notify = 2,
        /// A timer that signals a notification's bits at its deadline.
        Timer = 3,
        /// Shared memory (SHM_*).
        Shm = 4,
        /// An IPC endpoint; a service connection (SVC_CONNECT) is one.
        Endpoint = 5,
    }
}

pub const READ: u32 = 1 << 0;
pub const WRITE: u32 = 1 << 1;
/// SHM_MAP. Mapping writable needs WRITE too.
pub const MAP: u32 = 1 << 2;
/// NOTIFY_SIGNAL.
pub const SIGNAL: u32 = 1 << 3;
/// EVENT_WAIT.
pub const WAIT: u32 = 1 << 4;
/// IPC_SEND, IPC_CALL.
pub const SEND: u32 = 1 << 5;
/// IPC_RECV (the server side of an endpoint).
pub const RECV: u32 = 1 << 6;
/// HANDLE_DUP.
pub const DUP: u32 = 1 << 7;
/// Moving the handle to another process in an IPC message.
pub const TRANSFER: u32 = 1 << 8;
/// SHM_REVOKE: the creator's own handle only; never derived.
pub const REVOKE: u32 = 1 << 9;
/// TIMER_SET, TIMER_CANCEL.
pub const CONTROL: u32 = 1 << 10;
pub const ALL: u32 = (1 << 11) - 1;
/// No right: the calls that need none are listed in `calls::TABLE`.
pub const NONE: u32 = 0;

impl Kind {
    /// The rights that mean something on this kind; a handle never holds others.
    pub const fn valid(self) -> u32 {
        let common = DUP | TRANSFER;
        match self {
            Kind::Legacy => 0,
            Kind::Notify => SIGNAL | WAIT | common,
            Kind::Timer => CONTROL | common,
            Kind::Shm => READ | WRITE | MAP | REVOKE | common,
            Kind::Endpoint => SEND | RECV | common,
        }
    }
    /// The rights a newly created object's handle gets: all valid ones (a connection gets `CONNECT` instead).
    pub const fn create(self) -> u32 {
        self.valid()
    }
}

/// The rights of an SVC_CONNECT endpoint handle: a client sends and calls, never receives on the service's endpoint.
pub const CONNECT: u32 = SEND | DUP;

/// The rights of a handle derived from one holding `have`, asking for `want` (HANDLE_DUP's a1, an IPC transfer's
/// `send_rights`): `want` must be a subset of `have`, and REVOKE is always dropped. `need` is the right the source
/// must hold for this derivation (DUP or TRANSFER). A handle holding REVOKE is refused a TRANSFER.
pub const fn derive(have: u32, want: u32, need: u32) -> Result<u32, isize> {
    if have & need == 0 || (need == TRANSFER && have & REVOKE != 0) {
        return Err(err::EPERM);
    }
    if want & !ALL != 0 || want & !have != 0 {
        return Err(err::EPERM);
    }
    Ok(want & !REVOKE)
}

/// Whether a handle holding `have` may do an operation needing all of `need`.
pub const fn allows(have: u32, need: u32) -> bool {
    have & need == need
}

/// HANDLE_INFO's result: kind << 16 | rights (non-negative).
pub const fn info(kind: Kind, rights: u32) -> isize {
    ((kind as u32) << 16 | (rights & ALL)) as isize
}

/// HANDLE_INFO's result back into kind and rights; None for an error code or a malformed value.
pub fn parse_info(r: isize) -> Option<(Kind, u32)> {
    // on a 64-bit host isize is wider than the register: refuse anything a 32-bit HANDLE_INFO cannot return
    if r < 0 || r > i32::MAX as isize || (r as u32) & !(0xFF << 16 | ALL) != 0 {
        return None;
    }
    let kind = <Kind as crate::wire::WireEnum>::from_u8((r as u32 >> 16) as u8)?;
    Some((kind, r as u32 & ALL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::WireEnum;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn derive_never_widens(have in 0..=ALL, want in 0u32..1 << 12, transfer in any::<bool>()) {
            let need = if transfer { TRANSFER } else { DUP };
            match derive(have, want, need) {
                Ok(got) => {
                    prop_assert_eq!(got & !have, 0, "widened {:#x} -> {:#x}", have, got);
                    prop_assert_eq!(got & REVOKE, 0);
                    prop_assert!(allows(have, need));
                    prop_assert!(need != TRANSFER || have & REVOKE == 0, "the revoker moved");
                }
                Err(e) => prop_assert_eq!(e, err::EPERM),
            }
        }
    }

    #[test]
    fn derive_cases() {
        let shm = Kind::Shm.create();
        assert_eq!(derive(shm, READ | MAP, DUP), Ok(READ | MAP));
        // the creator's handle never moves; a reduced dup of it does
        assert_eq!(derive(shm, shm & !REVOKE, TRANSFER), Err(err::EPERM));
        let grant = derive(shm, READ | MAP | TRANSFER, DUP).unwrap();
        assert_eq!(derive(grant, READ | MAP, TRANSFER), Ok(READ | MAP));
        assert_eq!(derive(READ | MAP, READ | WRITE, DUP), Err(err::EPERM)); // no DUP and a wider want
        assert_eq!(derive(READ | DUP, READ | WRITE, DUP), Err(err::EPERM)); // wider want
        assert_eq!(derive(ALL, 1 << 20, DUP), Err(err::EPERM)); // undefined bit
        assert_eq!(derive(READ | WRITE, READ, TRANSFER), Err(err::EPERM)); // no TRANSFER
                                                                           // a derived handle can derive again, but never get REVOKE back
        let child = derive(shm, READ | DUP, DUP).unwrap();
        assert_eq!(derive(child, READ | DUP | REVOKE, DUP), Err(err::EPERM));
    }

    #[test]
    fn kinds_hold_only_valid_rights() {
        for v in 0..=255u8 {
            if let Some(k) = Kind::from_u8(v) {
                assert_eq!(k.create() & !k.valid(), 0);
                assert_eq!(k.valid() & !ALL, 0);
                assert_eq!(parse_info(info(k, k.valid())), Some((k, k.valid())));
            }
        }
        assert_eq!(parse_info(err::EBADF), None);
        assert_eq!(parse_info(9 << 16), None);
        assert_eq!(parse_info((2 << 16 | 1 << 12) as isize), None);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(parse_info((1 << 32) | info(Kind::Shm, READ)), None);
    }
}
