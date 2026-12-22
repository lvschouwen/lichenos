//! The router's handle on the system service: a resident shell over the entry that reaches the service (the kernel's is
//! its cold-code trampoline). What the service must hear of passes through here, so this is what the host tests drive.
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::svc::id;

/// How the service is reached.
pub trait Entry {
    fn call(&mut self, c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut;
    /// A client's connection is gone (its process ended, or it closed it): what it left in the service goes (#880).
    fn closed(&mut self, c: &ConnInfo);
}

/// The system service has nothing to do for a cancel, a rejected handle or a poll, so those never leave the shell.
pub struct Shell<E>(pub E);

impl<E: Entry> Services for Shell<E> {
    fn exists(&self, service: u16) -> bool {
        service == id::SYSTEM
    }
    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        // The service's own rules, kept here so a refusal does not need the cold code.
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        self.0.call(c, buf, len)
    }
    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }
    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        self.0.closed(c);
    }
    fn rejected(&mut self, _svc: u16, _give: Moved) {}
    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}
