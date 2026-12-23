//! The syscall front end (#624), driven by `lichen_abi::calls::TABLE`: what every ecall goes through before its
//! handler runs. In order:
//! 1. a number at or above `sys::COUNT`, or one whose feature group this kernel does not have (`FEATURES`), answers
//!    ENOSYS, so `ABI_QUERY(FEATURES)` and the calls that work always agree;
//! 2. the handle argument the table names is checked against the caller's own table (`Handles::check`): EBADF for a
//!    value that is not a live handle of the caller or not of the kind the call takes, EPERM when the handle lacks a
//!    right the call needs. An optional handle of 0 ("none") is not checked.
//!
//! Only then does the kernel's handler run; it gets the checked object. Copy-in and copy-out check their ranges with
//! `forward::user_range`, per direction.
use crate::handles::{Handles, Obj};
use lichen_abi::calls::{Call, TABLE};
use lichen_abi::version::{feat, query};
use lichen_abi::{err, msg, svc, sys, Errno, ABI_VERSION};

/// The feature groups this kernel wires: every call of each group has a handler (#625: TIME, HANDLE, NOTIFY and TIMER
/// in `objects`, IPC and SVC through the router on core 0, `ipc`; #626: SHM, `shm`).
pub const FEATURES: u32 = feat::BASE
    | feat::INFO
    | feat::TIME
    | feat::HANDLE
    | feat::NOTIFY
    | feat::TIMER
    | feat::IPC
    | feat::EP_BIND
    | feat::EP_SIGNAL
    | feat::SVC
    | feat::SHM;

/// Whether call `nr` has a handler in this kernel.
pub const fn wired(nr: usize) -> bool {
    wired_in(FEATURES, nr)
}

const fn wired_in(features: u32, nr: usize) -> bool {
    nr < sys::COUNT && TABLE[nr].feature & features != 0
}

/// A call that passed the front end: its table row, its arguments and the object its handle argument names.
#[derive(Clone, Copy, Debug)]
pub struct Checked {
    pub call: &'static Call,
    pub a: [usize; 6],
    pub obj: Option<Obj>,
}

/// The front end for `owner`'s ecall `nr` with arguments `a` (a0..a5).
pub fn gate<const N: usize>(nr: usize, a: [usize; 6], h: &Handles<N>, owner: usize) -> Result<Checked, Errno> {
    gate_for(FEATURES, nr, a, h, owner)
}

/// `gate` for a kernel wiring `features`: the tests run every row of the table through it, so the handle checks of
/// the groups #625 and #626 wire are fuzzed before they land.
pub fn gate_for<const N: usize>(
    features: u32,
    nr: usize,
    a: [usize; 6],
    h: &Handles<N>,
    owner: usize,
) -> Result<Checked, Errno> {
    if !wired_in(features, nr) {
        return Err(err::ENOSYS);
    }
    let call = &TABLE[nr];
    let obj = match call.handle {
        Some(ha) if !(ha.optional && a[ha.arg as usize] == 0) => {
            Some(h.check(owner, a[ha.arg as usize], ha.kind, ha.needs)?)
        }
        _ => None,
    };
    Ok(Checked { call, a, obj })
}

/// EP_BIND's notification argument (the gate checked the endpoint): 0 unbinds, else a Notify handle holding SIGNAL
/// and a bit below `NOTIFY_BIT_COUNT` (#766).
pub fn ep_bind_args<const N: usize>(
    h: &Handles<N>,
    owner: usize,
    nfy: usize,
    bit: usize,
) -> Result<Option<(Obj, u8)>, Errno> {
    let (nfy32, bit32) = (u32::try_from(nfy).map_err(|_| err::EBADF)?, u32::try_from(bit).map_err(|_| err::EINVAL)?);
    lichen_abi::calls::svc_connect_args(nfy32, bit32)?;
    if nfy == 0 {
        return Ok(None);
    }
    let n = h.check(owner, nfy, Some(lichen_abi::rights::Kind::Notify), lichen_abi::rights::SIGNAL)?;
    Ok(Some((n, bit32 as u8)))
}

/// ABI_QUERY(sel, arg). Every answer is non-negative or an error code.
pub fn abi_query(sel: usize, arg: usize) -> isize {
    match sel {
        query::VERSION => ABI_VERSION as isize,
        query::FEATURES => FEATURES as isize,
        query::MSG_MAX => msg::MSG_MAX as isize,
        // the protocol range this kernel's build defines for the service; no server answers before #625 wires
        // SVC_CONNECT, which FEATURES reports
        query::SERVICE_VERSION => match u16::try_from(arg).ok().and_then(svc::versions) {
            Some((min, cur)) => msg::service_versions(min, cur),
            None => err::ENOENT,
        },
        _ => err::EINVAL,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::handles::PER_APP;
    use lichen_abi::calls::Ret;
    use lichen_abi::rights::{self, Kind};
    use lichen_abi::version::features_from;
    use proptest::prelude::*;

    fn table() -> Handles<2> {
        let mut h = Handles::new();
        h.set_limit(0, PER_APP);
        h.set_limit(1, PER_APP);
        h
    }

    /// FEATURES names only whole groups, and exactly the wired calls are in them.
    #[test]
    fn features_and_wired_calls_agree() {
        assert_eq!(FEATURES & !feat::ALL, 0);
        assert_ne!(FEATURES & feat::BASE, 0);
        for c in TABLE.iter() {
            assert_eq!(wired(c.nr), FEATURES & c.feature != 0, "{}", c.name);
        }
        for nr in [sys::ABI_QUERY, sys::PROC_INFO, sys::MEMINFO, sys::TIME_MONO, sys::HANDLE_DUP, sys::TIMER_SET] {
            assert!(wired(nr), "an advertised group is wired whole");
        }
        for nr in [sys::EP_CREATE, sys::IPC_RECV, sys::IPC_REPLY, sys::SVC_CONNECT, sys::SHM_CREATE, sys::SHM_REVOKE] {
            assert!(wired(nr), "#625 group b: the whole IPC group and SVC; #626: SHM");
        }
        assert!(!wired(sys::COUNT) && !wired(usize::MAX));
        assert_eq!(features_from(abi_query(query::FEATURES, 0)), FEATURES);
    }

    /// The kernel writes a1 for TIME_MONO (`Ret::Pair`) and SHM_MAP (`Ret::AddrLen`) and for nothing else.
    #[test]
    fn only_time_mono_and_shm_map_write_a1() {
        let of = |r: Ret| -> std::vec::Vec<usize> {
            TABLE.iter().filter(|c| wired(c.nr) && c.ret == r).map(|c| c.nr).collect()
        };
        assert_eq!(of(Ret::Pair), [sys::TIME_MONO]);
        assert_eq!(of(Ret::AddrLen), [sys::SHM_MAP]);
    }

    #[test]
    fn unknown_and_unwired_numbers_are_enosys() {
        let h = table();
        for nr in [sys::COUNT, sys::COUNT + 1, 1 << 20, usize::MAX] {
            assert_eq!(gate(nr, [0; 6], &h, 0).err(), Some(err::ENOSYS), "{nr}");
        }
    }

    #[test]
    fn handle_arguments_are_checked_first() {
        let mut h = table();
        let legacy = h.open(0) as usize;
        let notify = h.create(0, Kind::Notify, rights::WAIT, 1) as usize;
        let ok = |nr, a0| gate(nr, [a0, 0, 0, 0, 0, 0], &h, 0).map(|c| c.obj.map(|o| o.kind));
        assert_eq!(ok(sys::HANDLE_USE, legacy), Ok(Some(Kind::Legacy)));
        assert_eq!(ok(sys::HANDLE_USE, notify), Err(err::EBADF), "HANDLE_USE takes a Legacy handle only");
        assert_eq!(ok(sys::HANDLE_CLOSE, notify), Ok(Some(Kind::Notify)), "any kind may be closed");
        assert_eq!(ok(sys::HANDLE_USE, 0), Err(err::EBADF));
        assert_eq!(gate(sys::HANDLE_USE, [legacy, 0, 0, 0, 0, 0], &h, 1).err(), Some(err::EBADF), "not owner 1's");
        assert_eq!(ok(sys::WRITE, 0), Ok(None), "no handle argument");
    }

    /// Every unwired row answers the ABI's ENOSYS, whatever its arguments, even with valid handles of the kinds it
    /// takes: a stub never reaches a handler and never reads as a value.
    #[test]
    fn every_unwired_call_is_enosys() {
        let mut h = table();
        let any = [h.create(0, Kind::Notify, rights::ALL, 1), h.create(0, Kind::Endpoint, rights::ALL, 2)];
        let mut stubs = 0;
        for c in TABLE.iter().filter(|c| !wired(c.nr)) {
            for a in [[0; 6], [any[0] as usize; 6], [any[1] as usize; 6], [usize::MAX; 6]] {
                assert_eq!(gate(c.nr, a, &h, 0).err(), Some(err::ENOSYS), "{}", c.name);
            }
            stubs += 1;
        }
        assert_eq!(err::ENOSYS, -38);
        assert_eq!(stubs, 0, "every group is wired");
    }

    /// The checks of the groups not wired yet, through the same gate with every feature on.
    #[test]
    fn rights_kinds_and_optional_handles() {
        let mut h = table();
        let wait_only = h.create(0, Kind::Notify, rights::WAIT, 1) as usize;
        let signal = h.create(0, Kind::Notify, rights::SIGNAL, 2) as usize;
        let all = |nr, a: [usize; 6]| gate_for(feat::ALL, nr, a, &h, 0).map(|c| c.obj.map(|o| o.object));
        assert_eq!(all(sys::NOTIFY_SIGNAL, [wait_only, 1, 0, 0, 0, 0]), Err(err::EPERM), "WAIT cannot signal");
        assert_eq!(all(sys::EVENT_WAIT, [wait_only, 0, 0, 0, 0, 0]), Ok(Some(1)));
        assert_eq!(all(sys::TIMER_CREATE, [wait_only, 1, 0, 0, 0, 0]), Err(err::EPERM), "review M3");
        assert_eq!(all(sys::TIMER_SET, [signal, 0, 0, 0, 0, 0]), Err(err::EBADF), "a Notify is not a Timer");
        assert_eq!(all(sys::SVC_CONNECT, [1, 0, 0, 0, 0, 0]), Ok(None), "notify 0: no events, nothing checked");
        assert_eq!(all(sys::SVC_CONNECT, [1, signal, 3, 0, 0, 0]), Ok(Some(2)));
        assert_eq!(all(sys::SVC_CONNECT, [1, wait_only, 3, 0, 0, 0]), Err(err::EPERM));
        assert_eq!(all(sys::IPC_SEND, [signal, 0, 0, 0, 0, 0]), Err(err::EBADF));
        // this kernel wires them: the same answers through `gate`
        assert_eq!(gate(sys::NOTIFY_SIGNAL, [wait_only, 1, 0, 0, 0, 0], &h, 0).err(), Some(err::EPERM));
        assert_eq!(gate(sys::SVC_CONNECT, [1, wait_only, 3, 0, 0, 0], &h, 0).err(), Some(err::EPERM));
    }

    /// #766: EP_BIND needs RECV on the endpoint (the gate) and SIGNAL on a Notify (`ep_bind_args`), 0 unbinds.
    #[test]
    fn ep_bind_rights() {
        let mut h = table();
        let ep = h.create(0, Kind::Endpoint, rights::SEND | rights::RECV, 1) as usize;
        let send_only = h.create(0, Kind::Endpoint, rights::SEND, 2) as usize;
        let signal = h.create(0, Kind::Notify, rights::SIGNAL, 3) as usize;
        let wait_only = h.create(0, Kind::Notify, rights::WAIT, 4) as usize;
        assert!(wired(sys::EP_BIND));
        assert_eq!(gate(sys::EP_BIND, [ep, signal, 3, 0, 0, 0], &h, 0).map(|c| c.obj.map(|o| o.object)), Ok(Some(1)));
        assert_eq!(gate(sys::EP_BIND, [send_only, signal, 3, 0, 0, 0], &h, 0).err(), Some(err::EPERM));
        assert_eq!(gate(sys::EP_BIND, [signal, signal, 3, 0, 0, 0], &h, 0).err(), Some(err::EBADF));
        assert_eq!(ep_bind_args(&h, 0, signal, 3).map(|r| r.map(|(o, b)| (o.object, b))), Ok(Some((3, 3))));
        assert_eq!(ep_bind_args(&h, 0, 0, 0), Ok(None), "unbind");
        assert_eq!(ep_bind_args(&h, 0, 0, 3), Err(err::EINVAL));
        assert_eq!(ep_bind_args(&h, 0, signal, 24), Err(err::EINVAL));
        assert_eq!(ep_bind_args(&h, 0, wait_only, 3), Err(err::EPERM), "a WAIT-only holder cannot name a source");
        assert_eq!(ep_bind_args(&h, 0, ep, 3), Err(err::EBADF), "an endpoint is not a notification");
        assert_eq!(ep_bind_args(&h, 0, 99, 3), Err(err::EBADF));
    }

    /// #876: EP_SIGNAL needs RECV on an endpoint; a client's end of a connection never has it.
    #[test]
    fn ep_signal_rights() {
        let mut h = table();
        let ep = h.create(0, Kind::Endpoint, rights::SEND | rights::RECV, 1) as usize;
        let conn = h.create(0, Kind::Endpoint, rights::CONNECT, 2) as usize;
        let signal = h.create(0, Kind::Notify, rights::SIGNAL, 3) as usize;
        let call = |v| gate(sys::EP_SIGNAL, [v, 7, 0, 0, 0, 0], &h, 0).map(|c| c.obj.map(|o| o.object));
        assert_eq!(call(ep), Ok(Some(1)));
        assert_eq!(call(conn), Err(err::EPERM), "a client's connection");
        assert_eq!(call(signal), Err(err::EBADF), "a notification is no endpoint");
        assert_eq!(call(0), Err(err::EBADF));
        assert_ne!(FEATURES & feat::EP_SIGNAL, 0, "an app can ask");
    }

    #[test]
    fn abi_query_answers() {
        assert_eq!(abi_query(query::VERSION, 0), ABI_VERSION as isize);
        assert_eq!(abi_query(query::MSG_MAX, 0), 256);
        assert_eq!(abi_query(query::SERVICE_VERSION, svc::id::FS as usize), msg::service_versions(1, 1));
        assert_eq!(abi_query(query::SERVICE_VERSION, 0), err::ENOENT);
        assert_eq!(abi_query(query::SERVICE_VERSION, 1 << 16 | 1), err::ENOENT, "not truncated to a valid id");
        assert_eq!(abi_query(4, 0), err::EINVAL);
        assert_eq!(abi_query(usize::MAX, 0), err::EINVAL);
    }

    proptest! {
        /// The front end over any number and any six arguments (the issue's fuzz row): it never panics, and it
        /// passes a call only if it is wired and its handle argument is one of the caller's, of the right kind, with
        /// every right the table names.
        #[test]
        fn the_front_end_never_passes_a_bad_call(nr in prop_oneof![0usize..40, any::<usize>()],
                                                 a in any::<[usize; 6]>(), pick in any::<[u8; 6]>(),
                                                 every in any::<bool>()) {
            // this kernel's groups, or all of them: the checks #625/#626 inherit are fuzzed now
            let features = if every { feat::ALL } else { FEATURES };
            let mut h = table();
            let made = [
                h.open(0),
                h.create(0, Kind::Notify, rights::SIGNAL | rights::WAIT, 1),
                h.create(0, Kind::Endpoint, rights::SEND, 2),
                h.create(0, Kind::Notify, rights::WAIT | rights::DUP, 3),
                h.create(0, Kind::Shm, rights::MAP | rights::READ, 4),
                h.create(0, Kind::Timer, rights::DUP, 5),
                h.open(1),
            ];
            // most arguments are real handles (some of owner 1's) or 0, so the checks past "not a handle" run too
            let mut a = a;
            for i in 0..6 {
                match pick[i] % 4 {
                    0 => {}
                    1 => a[i] = 0,
                    _ => a[i] = made[a[i] % made.len()] as usize,
                }
            }
            match gate_for(features, nr, a, &h, 0) {
                Ok(c) => {
                    prop_assert!(wired_in(features, nr));
                    prop_assert_eq!(c.call.nr, nr);
                    if let Some(ha) = c.call.handle {
                        let v = a[ha.arg as usize];
                        if ha.optional && v == 0 {
                            prop_assert!(c.obj.is_none());
                        } else {
                            let o = h.get(0, v).unwrap();
                            prop_assert_eq!(c.obj, Some(o));
                            prop_assert!(ha.kind.is_none_or(|k| k == o.kind));
                            prop_assert!(rights::allows(o.rights, ha.needs));
                        }
                    }
                }
                Err(e) => prop_assert!(e == err::ENOSYS || e == err::EBADF || e == err::EPERM),
            }
        }
    }
}
