//! Owned, typed capability handles. A handle closes when dropped; moving one to another process (`Endpoint::send_handle`)
//! gives up ownership only when the kernel accepted the move, so the app never closes a handle that now belongs to
//! someone else, and never leaks one whose move failed.
use crate::abi::calls::{self, prot};
use crate::abi::rights::{self, Kind};
use crate::abi::sys;
use crate::os::{ret, Error, Io, Move, Os, Received, Result, Sys};

/// Any handle: the number, what the kernel granted, and the right to close it.
#[derive(Debug)]
pub struct Handle<O: Os = Sys> {
    os: O,
    h: u32,
    rights: u32,
}

impl<O: Os> Handle<O> {
    /// Takes ownership of handle number `h`, which the kernel said holds `rights`.
    pub fn adopt(os: O, h: u32, rights: u32) -> Self {
        Handle { os, h, rights }
    }
    /// The handle that came with a received message, if any; its rights are read back from the kernel.
    pub fn from_received(os: O, r: &Received) -> Result<Option<Self>> {
        if r.handle == 0 {
            return Ok(None);
        }
        let mut h = Handle::adopt(os, r.handle, 0);
        h.rights = h.info()?.1; // an error drops `h`, which closes it: a handle that came is never leaked
        Ok(Some(h))
    }
    pub fn raw(&self) -> u32 {
        self.h
    }
    /// The rights it held when the SDK got it (a handle's rights never grow).
    pub fn rights(&self) -> u32 {
        self.rights
    }
    pub fn os(&self) -> O {
        self.os
    }
    /// Gives the number up without closing it (the caller now owns it).
    pub fn into_raw(self) -> u32 {
        let h = self.h;
        core::mem::forget(self);
        h
    }
    pub fn info(&self) -> Result<(Kind, u32)> {
        self.os.handle_info(self.h)
    }
    /// A copy holding `rights`, a subset of this one's (`rights::derive`); needs DUP. Checked here first so the
    /// refusal is an error and not a kernel round trip.
    pub fn dup(&self, rights: u32) -> Result<Self> {
        let want = rights::derive(self.rights, rights, rights::DUP).map_err(Error)?;
        let h = self.os.handle_dup(self.h, want)?;
        Ok(Handle::adopt(self.os, h, want))
    }
}

impl<O: Os> Drop for Handle<O> {
    fn drop(&mut self) {
        let _ = self.os.handle_close(self.h);
    }
}

fn create<O: Os>(os: O, nr: usize, a: [usize; 4], kind: Kind) -> Result<Handle<O>> {
    let h = os.int(nr, a)?;
    Ok(Handle::adopt(os, h as u32, kind.create()))
}

/// A notification word: signalled by other holders and by timers and services, waited on with `wait`.
#[derive(Debug)]
pub struct Notify<O: Os = Sys>(pub Handle<O>);

impl<O: Os> Notify<O> {
    pub fn new(os: O) -> Result<Self> {
        create(os, sys::NOTIFY_CREATE, [0; 4], Kind::Notify).map(Notify)
    }
    pub fn signal(&self, bits: u32) -> Result<()> {
        self.0.os.int(sys::NOTIFY_SIGNAL, [self.0.h as usize, bits as usize, 0, 0]).map(drop)
    }
    /// Blocks up to `timeout_us` (`calls::TIMEOUT_POLL` polls, `TIMEOUT_FOREVER` waits) and takes the signalled bits;
    /// 0 when the time ran out first (the kernel answers ETIMEDOUT, abi.md "Kernel objects").
    pub fn wait(&self, timeout_us: u32) -> Result<u32> {
        match self.0.os.int(sys::EVENT_WAIT, [self.0.h as usize, timeout_us as usize, 0, 0]) {
            Ok(bits) => Ok(bits as u32 & calls::NOTIFY_BITS),
            Err(Error::TIMEDOUT) => Ok(0),
            Err(e) => Err(e),
        }
    }
    pub fn poll(&self) -> Result<u32> {
        self.wait(calls::TIMEOUT_POLL)
    }
    pub fn handle(&self) -> &Handle<O> {
        &self.0
    }
}

/// A timer that signals `bits` of a notification at its deadline.
#[derive(Debug)]
pub struct Timer<O: Os = Sys>(Handle<O>, u32);

impl<O: Os> Timer<O> {
    /// Needs SIGNAL on `notify` (the table says why: the timer signals for its creator).
    pub fn new(notify: &Notify<O>, bits: u32) -> Result<Self> {
        let os = notify.0.os;
        create(os, sys::TIMER_CREATE, [notify.0.h as usize, bits as usize, 0, 0], Kind::Timer).map(|h| Timer(h, bits))
    }
    /// The notification bits it signals.
    pub fn bits(&self) -> u32 {
        self.1
    }
    /// Arms the timer for `deadline_us`, absolute TIME_MONO microseconds (a deadline already past fires at once), then
    /// every `period_us` (0: once; missed periods coalesce into one signal). The timer keeps its notification alive.
    pub fn set(&self, deadline_us: u64, period_us: u32) -> Result<()> {
        let a = [self.0.h as usize, deadline_us as u32 as usize, (deadline_us >> 32) as usize, period_us as usize];
        self.0.os.int(sys::TIMER_SET, a).map(drop)
    }
    pub fn cancel(&self) -> Result<()> {
        self.0.os.int(sys::TIMER_CANCEL, [self.0.h as usize, 0, 0, 0]).map(drop)
    }
}

/// Shared memory.
#[derive(Debug)]
pub struct Shm<O: Os = Sys> {
    h: Handle<O>,
    len: usize,
}

impl<O: Os> Shm<O> {
    pub fn new(os: O, len: usize) -> Result<Self> {
        Ok(Shm { h: create(os, sys::SHM_CREATE, [len, 0, 0, 0], Kind::Shm)?, len })
    }
    /// A region received from a service (a gfx surface).
    ///
    /// # Safety
    /// `len` must be the size of the object behind `h` (the service said so). `map` refuses a `len` larger than the
    /// length the kernel mapped (SHM_MAP's a1), so a wrong `len` cannot reach past the object; the function stays
    /// `unsafe` for the callers written before that.
    pub unsafe fn from_handle(h: Handle<O>, len: usize) -> Self {
        Shm { h, len }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn handle(&self) -> &Handle<O> {
        &self.h
    }
    /// Takes the region back from every holder of a copy (SHM_REVOKE); needs REVOKE, which only the creator's own
    /// handle holds. When it returns every mapping elsewhere is gone; the copies answer EREVOKED until closed.
    pub fn revoke(&self) -> Result<()> {
        self.h.os.int(sys::SHM_REVOKE, [self.h.h as usize, 0, 0, 0]).map(drop)
    }
    /// Maps the region (`prot::READ`, or `prot::ALL` for writable; never write-only). Needs MAP and READ, plus WRITE
    /// for a writable map (`calls::shm_map_needs`), checked here first. `&mut self`: one view at a time, so two
    /// writable slices never alias and a drop never unmaps a view still in use.
    pub fn map(&mut self, p: u32) -> Result<Mapping<'_, O>> {
        let need = calls::shm_map_needs(p).map_err(Error)?;
        if !rights::allows(self.h.rights, need) {
            return Err(Error::PERM);
        }
        let (a0, mapped) = self.h.os.call(sys::SHM_MAP, [self.h.h as usize, p as usize, 0, 0, 0, 0]);
        let addr = ret(a0)?;
        // a1 is the length the kernel mapped: a slice longer than that would run past the object (sdk.md gap 8)
        if mapped < self.len {
            let _ = self.h.os.int(sys::SHM_UNMAP, [self.h.h as usize, 0, 0, 0]);
            return Err(Error::PROTO);
        }
        Ok(Mapping { shm: self, addr, writable: p & prot::WRITE != 0 })
    }
}

/// A mapped view; unmaps when dropped.
#[derive(Debug)]
pub struct Mapping<'a, O: Os = Sys> {
    shm: &'a Shm<O>,
    addr: usize,
    writable: bool,
}

impl<O: Os> Mapping<'_, O> {
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the kernel mapped the whole object (`len` bytes, from `Shm::new` or the `from_handle` contract) at
        // `addr` for this process and keeps it mapped until the SHM_UNMAP in Drop (after a revoke by the creator an
        // access faults and ends the app, it never reads other memory). `Shm::map` took `&mut Shm`, so this is the only
        // view of the region in this process while the Mapping lives.
        unsafe { core::slice::from_raw_parts(self.addr as *const u8, self.shm.len) }
    }
    /// Panics on a read-only map (a write would fault the app anyway).
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        assert!(self.writable, "mapped read-only");
        // SAFETY: as `as_slice`; the map is writable, and `&mut self` plus the exclusive `Shm::map` make this the only
        // view of it in this process.
        unsafe { core::slice::from_raw_parts_mut(self.addr as *mut u8, self.shm.len) }
    }
}

/// `bytes` as 16-bit words, whole: EINVAL when the address is odd or the length is, so no byte is left over. The one
/// `unsafe` cast of the pixel views (RGB565 is little-endian u16, the RISC-V byte order).
pub fn words(bytes: &[u8]) -> Result<&[u16]> {
    // SAFETY: every bit pattern is a valid u16; align_to splits at the alignment, and a non-empty head or tail is refused.
    let (head, mid, tail) = unsafe { bytes.align_to::<u16>() };
    if head.is_empty() && tail.is_empty() {
        Ok(mid)
    } else {
        Err(Error::INVAL)
    }
}

/// `words` for a writable slice.
pub fn words_mut(bytes: &mut [u8]) -> Result<&mut [u16]> {
    // SAFETY: as `words`, and `bytes` is exclusively borrowed for the result's lifetime.
    let (head, mid, tail) = unsafe { bytes.align_to_mut::<u16>() };
    if head.is_empty() && tail.is_empty() {
        Ok(mid)
    } else {
        Err(Error::INVAL)
    }
}

impl<O: Os> Mapping<'_, O> {
    /// The mapped pixels as u16 words (RGB565 surfaces); a mapping is page aligned, so this fails only for an odd length.
    pub fn as_u16(&self) -> Result<&[u16]> {
        words(self.as_slice())
    }
    /// `as_u16`, writable. Panics on a read-only map, like `as_mut_slice`.
    pub fn as_u16_mut(&mut self) -> Result<&mut [u16]> {
        words_mut(self.as_mut_slice())
    }
}

impl<O: Os> Drop for Mapping<'_, O> {
    fn drop(&mut self) {
        let _ = self.shm.h.os.int(sys::SHM_UNMAP, [self.shm.h.h as usize, 0, 0, 0]);
    }
}

/// An IPC endpoint: a service connection, or a server's own.
#[derive(Debug)]
pub struct Endpoint<O: Os = Sys>(pub(crate) Handle<O>);

impl<O: Os> Endpoint<O> {
    pub fn new(os: O) -> Result<Self> {
        create(os, sys::EP_CREATE, [0; 4], Kind::Endpoint).map(Endpoint)
    }
    pub fn handle(&self) -> &Handle<O> {
        &self.0
    }
    fn ipc(&self, nr: usize, send: &[u8], recv: &mut [u8], moved: Move, timeout: u32) -> Result<Received> {
        self.0.os.ipc(nr, self.0.h, Io { send, recv, moved, token: 0, timeout })
    }
    /// Signal bit `bit` of `notify` when a message waits and nobody receives, at most once until the next `recv`
    /// (EP_BIND, #766). The bit is also raised now, since a message may be queued already: wait on `notify`, then
    /// `recv` with timeout 0 until it says TIMEDOUT. A bit names one source; binding again replaces.
    pub fn bind(&self, notify: &Notify<O>, bit: u32) -> Result<()> {
        self.0.os.int(sys::EP_BIND, [self.0.h as usize, notify.0.h as usize, bit as usize, 0]).map(drop)
    }
    /// Drops the binding.
    pub fn unbind(&self) -> Result<()> {
        self.0.os.int(sys::EP_BIND, [self.0.h as usize, 0, 0, 0]).map(drop)
    }
    pub fn send(&self, msg: &[u8]) -> Result<()> {
        self.ipc(sys::IPC_SEND, msg, &mut [], None, 0).map(drop)
    }
    /// Sends `msg` and waits for the reply in `reply`; the kernel refuses a reply longer than `reply` (E2BIG).
    pub fn call(&self, msg: &[u8], reply: &mut [u8], timeout_us: u32) -> Result<Received> {
        self.ipc(sys::IPC_CALL, msg, reply, None, timeout_us)
    }
    pub fn recv(&self, buf: &mut [u8], timeout_us: u32) -> Result<Received> {
        self.ipc(sys::IPC_RECV, &[], buf, None, timeout_us)
    }
    /// `recv`, telling a buffer that is too small apart (#752): `Ok(Err(n))` when the oldest message needs `n` bytes.
    /// That message stays queued, at the head, with any handle it carries: receive again with `n` bytes.
    pub fn recv_or_size(&self, buf: &mut [u8], timeout_us: u32) -> Result<core::result::Result<Received, usize>> {
        let io = Io { send: &[], recv: buf, moved: None, token: 0, timeout: timeout_us };
        match self.0.os.ipc_raw(sys::IPC_RECV, self.0.h, io) {
            (crate::abi::err::E2BIG, r) => Ok(Err(r.len)),
            (r, out) => ret(r).map(|_| Ok(out)),
        }
    }
    /// Answers a call received with token `token` (`Received::reply`); the token is single use.
    pub fn reply(&self, token: u32, msg: &[u8]) -> Result<()> {
        self.0.os.ipc(sys::IPC_REPLY, self.0.h, Io { send: msg, token, ..Io::default() }).map(drop)
    }
    /// Moves `h` to the peer with `rights` (a subset of its own; needs TRANSFER). On success `h` is gone from this
    /// process and must not be closed; on failure it comes back with the error, still owned.
    pub fn send_handle(&self, msg: &[u8], h: Handle<O>, rights: u32) -> core::result::Result<(), (Error, Handle<O>)> {
        let want = match rights::derive(h.rights, rights, rights::TRANSFER) {
            Ok(w) => w,
            Err(e) => return Err((Error(e), h)),
        };
        match self.ipc(sys::IPC_SEND, msg, &mut [], Some((h.h, want)), 0) {
            Ok(_) => {
                h.into_raw();
                Ok(())
            }
            Err(e) => Err((e, h)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockOs;
    use std::vec::Vec;

    /// #766: a server waits on its own endpoint, a timer and a service connection with one `Notify::wait`, then
    /// pulls each source until it is dry. No polling loop, no task per source.
    #[test]
    fn one_wait_serves_an_endpoint_a_timer_and_a_connection() {
        use crate::abi::svc::id;
        let os = MockOs::new();
        os.serve(id::INPUT, |_, _| Vec::new().into());
        let n = Notify::new(&os).unwrap();
        let ep = Endpoint::new(&os).unwrap();
        let t = Timer::new(&n, 1 << 1).unwrap();
        let client = crate::client::Client::connect(&os, id::INPUT, Some((&n, 2))).unwrap();
        let _ = client;
        ep.bind(&n, 0).unwrap();
        let mut buf = [0u8; 16];
        // the bind raised its bit once: pull dry, nothing else is ready
        assert_eq!(n.wait(calls::TIMEOUT_FOREVER), Ok(1 << 0));
        assert_eq!(ep.recv(&mut buf, 0).unwrap_err(), Error::TIMEDOUT);
        // all three sources fire while the server is busy; one wait reports them together
        t.set(os.syscalls().len() as u64 + 10, 0).unwrap();
        os.advance(100);
        os.inject(ep.0.raw(), b"hi");
        os.inject(ep.0.raw(), b"again");
        os.signal_service(id::INPUT);
        assert_eq!(n.wait(calls::TIMEOUT_FOREVER), Ok(1 << 0 | 1 << 1 | 1 << 2));
        assert_eq!(ep.recv(&mut buf, 0).unwrap().len, 2);
        assert_eq!(ep.recv(&mut buf, 0).unwrap().len, 5);
        assert_eq!(ep.recv(&mut buf, 0).unwrap_err(), Error::TIMEDOUT, "dry");
        // a bit names one source; unbinding frees it
        let other = Endpoint::new(&os).unwrap();
        assert_eq!(other.bind(&n, 0).unwrap_err(), Error(crate::abi::err::EBUSY));
        assert_eq!(other.bind(&n, 2).unwrap_err(), Error(crate::abi::err::EBUSY), "the connection's bit");
        ep.unbind().unwrap();
        other.bind(&n, 0).unwrap();
        // a WAIT-only notification cannot be a source
        let w = Notify(n.0.dup(rights::WAIT).unwrap());
        assert_eq!(other.bind(&w, 5).unwrap_err(), Error::PERM);
    }

    /// EP_SIGNAL is for the process behind a service (#876); an app is refused on its own endpoint, as on the badge.
    #[test]
    fn an_app_signals_no_client() {
        let os = MockOs::new();
        let ep = Endpoint::new(&os).unwrap();
        assert_ne!((&os).features() & crate::abi::version::feat::EP_SIGNAL, 0);
        assert_eq!((&os).int(sys::EP_SIGNAL, [ep.0.raw() as usize, 1, 0, 0]).unwrap_err(), Error::PERM);
        assert_eq!((&os).int(sys::EP_SIGNAL, [99, 1, 0, 0]).unwrap_err(), Error::BADF);
    }

    #[test]
    fn drop_closes_and_into_raw_does_not() {
        let os = MockOs::new();
        let n = Notify::new(&os).unwrap();
        let raw = n.0.raw();
        assert!(os.is_open(raw));
        drop(n);
        assert!(!os.is_open(raw));
        let n = Notify::new(&os).unwrap();
        let raw = n.0.into_raw();
        assert!(os.is_open(raw), "into_raw gives the handle up without closing it");
    }

    #[test]
    fn dup_only_shrinks_and_needs_dup() {
        let os = MockOs::new();
        let n = Notify::new(&os).unwrap();
        let w = n.0.dup(rights::WAIT).unwrap();
        assert_eq!(w.rights(), rights::WAIT);
        assert_eq!(w.dup(rights::WAIT).unwrap_err(), Error::PERM); // no DUP left
        assert_eq!(n.0.dup(rights::MAP).unwrap_err(), Error::PERM); // not a subset
    }

    #[test]
    fn notify_wait_takes_bits_and_a_timeout_is_zero() {
        let os = MockOs::new();
        let n = Notify::new(&os).unwrap();
        assert_eq!(n.poll(), Ok(0));
        n.signal(0b101).unwrap();
        assert_eq!(n.wait(calls::TIMEOUT_FOREVER), Ok(0b101));
        assert_eq!(n.poll(), Ok(0), "taken");
    }

    #[test]
    fn a_transferred_handle_is_not_closed_on_success() {
        let os = MockOs::new();
        let ep = os.endpoint_to(7);
        os.serve(7, |_, _| Vec::new().into());
        let n = Notify::new(&os).unwrap();
        let raw = n.0.into_raw();
        let h = Handle::adopt(&os, raw, Kind::Notify.create());
        ep.send_handle(b"x", h, rights::SIGNAL).unwrap();
        assert!(!os.is_open(raw), "the kernel moved it away");
        assert!(!os.closed().contains(&raw), "and the app did not close it");
        assert_eq!(os.moved(), [(raw, rights::SIGNAL)]);
    }

    /// #752: an E2BIG names the length needed in the out-words, and `ipc_raw` reads them back on the error too.
    #[test]
    fn too_small_names_the_length() {
        let os = MockOs::new();
        let ep = os.endpoint_to(7);
        os.serve(7, |_, _| std::vec![1u8; 10].into());
        let mut small = [0u8; 4];
        assert_eq!(ep.call(b"q", &mut small, 0).unwrap_err(), Error::TOO_BIG);
        let io = Io { send: b"q", recv: &mut small, ..Io::default() };
        let (r, out) = (&os).ipc_raw(sys::IPC_CALL, ep.handle().raw(), io);
        assert_eq!((r, out.len), (crate::abi::err::E2BIG, 10));
        let mut big = [0u8; 10];
        assert_eq!(ep.call(b"q", &mut big, 0).map(|r| r.len), Ok(10));
    }

    #[test]
    fn a_failed_move_gives_the_handle_back() {
        let os = MockOs::new();
        let ep = os.endpoint_to(7);
        os.serve(7, |_, _| Vec::new().into());
        let n = Notify::new(&os).unwrap();
        let raw = n.0.into_raw();
        os.fail_next_ipc(Error::TOO_BIG);
        let h = Handle::adopt(&os, raw, Kind::Notify.create());
        let (e, h) = ep.send_handle(b"x", h, rights::SIGNAL).unwrap_err();
        assert_eq!(e, Error::TOO_BIG);
        assert!(os.is_open(raw), "still held after the failure");
        // a right it lacks is refused before the kernel is asked, and the handle still comes back
        let (e, h) = ep.send_handle(b"x", h, rights::MAP).unwrap_err();
        assert_eq!(e, Error::PERM);
        drop(h);
        assert!(!os.is_open(raw), "owned again, so dropped and closed exactly once");
        assert_eq!(os.closed(), [raw]);
    }

    #[test]
    fn shm_map_is_never_write_only_and_unmaps_on_drop() {
        let os = MockOs::new();
        let mut shm = Shm::new(&os, 64).unwrap();
        assert_eq!(shm.map(prot::WRITE).unwrap_err(), Error::INVAL);
        let raw = shm.handle().raw();
        {
            let mut m = shm.map(prot::ALL).unwrap();
            m.as_mut_slice()[3] = 9;
            assert_eq!(m.as_slice().len(), 64);
            assert_eq!(os.mapped_count(raw), 1);
        }
        assert_eq!(os.mapped_count(shm.handle().raw()), 0);
        // a view without WRITE is refused locally
        // SAFETY: 64 is the size of the object `shm` created.
        let mut ro = unsafe { Shm::from_handle(shm.handle().dup(rights::READ | rights::MAP).unwrap(), 64) };
        assert!(ro.map(prot::READ).is_ok());
        assert_eq!(ro.map(prot::ALL).unwrap_err(), Error::PERM);
    }

    /// sdk.md gap 8: a `len` larger than the object is refused at map time, the mapping is undone.
    #[test]
    fn a_length_past_the_mapped_object_is_refused() {
        let os = MockOs::new();
        let shm = Shm::new(&os, 64).unwrap();
        let raw = shm.handle().raw();
        // SAFETY: deliberately wrong (the object is 64 bytes): `map` must refuse it.
        let mut big = unsafe { Shm::from_handle(shm.handle().dup(rights::READ | rights::MAP).unwrap(), 4096) };
        assert_eq!(big.map(prot::READ).unwrap_err(), Error::PROTO);
        assert_eq!(os.mapped_count(raw), 0, "undone");
    }

    #[test]
    fn only_the_creator_revokes_and_copies_then_fail() {
        let os = MockOs::new();
        let mut shm = Shm::new(&os, 16).unwrap();
        // SAFETY: 16 is the size of the object `shm` created.
        let mut copy =
            unsafe { Shm::from_handle(shm.handle().dup(rights::READ | rights::WRITE | rights::MAP).unwrap(), 16) };
        assert_eq!(copy.revoke().unwrap_err(), Error::PERM, "a copy lacks REVOKE");
        assert!(copy.map(prot::READ).is_ok());
        shm.revoke().unwrap();
        assert_eq!(copy.map(prot::READ).unwrap_err(), Error::REVOKED);
        assert_eq!(shm.map(prot::READ).unwrap_err(), Error::REVOKED);
    }

    #[test]
    fn proc_info_reads_the_process() {
        let os = MockOs::new();
        let p = (&os).proc_info().unwrap();
        assert_eq!((p.pid, p.abi, p.name()), (0x101, crate::abi::ABI_VERSION, Some("mock")));
    }

    #[test]
    fn timer_needs_signal_on_its_notification() {
        let os = MockOs::new();
        let n = Notify::new(&os).unwrap();
        let waiter = Notify(n.0.dup(rights::WAIT).unwrap());
        assert_eq!(Timer::new(&waiter, 1).unwrap_err(), Error::PERM);
        let t = Timer::new(&n, 1).unwrap();
        t.set(0x1_0000_0002, 5).unwrap();
        t.cancel().unwrap();
    }
}
