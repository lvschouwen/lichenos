//! The structural check in this process (#960): its memory, and the look at everything that waits while it runs. The
//! rules are `lichen_fs::server::Checking` and `Server::run_inspection` (host-tested).
use super::{abi, ipc, peer, reply, say, stack, Jobs, Srv, CLIENT, SHUTDOWN_ASK_US};
use abi::calls::prot;
use abi::kobj::{recv, IpcDesc};
use abi::msg::MSG_MAX;
use lichen_fs::server::{refuse, refuse_job, Checking};
use lichen_fs::Watch;

/// Requests answered at one look, so that a client which asks without end cannot hold the check up for ever.
const AT_ONCE: usize = 4;

/// The check's memory: a shared-memory block of this process alone, which exists while a check runs. 128 KiB is as
/// much as this process's whole data place, for something the owner starts once a month.
struct Memory {
    handle: usize,
    addr: usize,
    len: usize,
}

impl Memory {
    fn new() -> Option<Self> {
        let h =
            usize::try_from(abi::syscall(abi::sys::SHM_CREATE, lichen_fs::SCRATCH, 0, 0)).ok().filter(|h| *h > 0)?;
        let (addr, len) = abi::syscall6(abi::sys::SHM_MAP, [h, prot::ALL as usize, 0, 0, 0, 0]);
        let addr = usize::try_from(addr).ok().filter(|a| *a > 0);
        if addr.is_none() {
            abi::handle_close(h);
        }
        Some(Self { handle: h, addr: addr?, len })
    }
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: SHM_MAP gave this process `addr..addr + len`, readable and writable, until `drop` unmaps it, which
        // this borrow outlives; the handle never left this process, so nobody else maps the object. The kernel hands
        // a block out zeroed, and every bit pattern is a valid u8.
        unsafe { core::slice::from_raw_parts_mut(self.addr as *mut u8, self.len) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        abi::syscall(abi::sys::SHM_UNMAP, self.handle, 0, 0);
        abi::handle_close(self.handle);
    }
}

/// Everything that waits for this process, looked at between two reads of the check.
struct Waiting<'a> {
    check: Checking,
    recv: usize,
    jobs: &'a mut Jobs,
    asked_us: u64,
    buf: [u8; MSG_MAX],
}

impl Waiting<'_> {
    /// One wake as `serve` in main, answered by the running check. False: nothing waits.
    fn answer(&mut self, permille: u16) -> bool {
        let mut d = IpcDesc { recv_ptr: self.buf.as_mut_ptr() as u32, recv_cap: MSG_MAX as u32, ..IpcDesc::default() };
        if ipc(abi::sys::IPC_RECV, self.recv, &mut d, 0) != 0 {
            return false;
        }
        if d.out_flags & recv::PEER_CLOSED != 0 {
            self.check.closed(d.out_badge);
        }
        if d.out_flags & recv::PEER_LOST != 0 {
            self.check.stop();
        }
        if d.out_handle != 0 {
            abi::handle_close(d.out_handle as usize);
        }
        if d.out_reply == 0 {
            return true;
        }
        let len = d.out_len as usize;
        let n = if d.out_handle != 0 {
            refuse(&mut self.buf, len, abi::err::EINVAL)
        } else {
            self.check.serve(&peer(&d), &mut self.buf, len, permille)
        };
        let send_ptr = self.buf.as_ptr() as u32;
        reply(&mut IpcDesc { send_ptr, send_len: n as u32, reply: d.out_reply, ..IpcDesc::default() });
        true
    }
}

impl Watch for Waiting<'_> {
    fn go_on(&mut self, permille: u16) -> bool {
        for _ in 0..AT_ONCE {
            if !self.answer(permille) {
                break;
            }
        }
        self.jobs.when_due(|| refuse_job(&CLIENT.0));
        let now = abi::time_mono().unwrap_or(0);
        if now.wrapping_sub(self.asked_us) >= SHUTDOWN_ASK_US {
            self.asked_us = now;
            if CLIENT.0.borrow_mut().shutdown(false) {
                self.check.stop();
            }
        }
        !self.check.stopped()
    }
}

/// Runs the check a request just asked for: true when there was one.
#[inline(never)]
pub fn run(srv: &mut Srv, recv: usize, jobs: &mut Jobs) -> bool {
    let Some(check) = srv.start_inspection() else { return false };
    // everybody's files are written out and closed first; nobody is left to hear that one was not
    let failed = srv.lost();
    if failed > 0 {
        say(format_args!(
            "fs-svc: inspect: the files of {failed} clients did not close, their last writes may be missing\n"
        ));
    }
    let t = abi::time_mono().unwrap_or(0);
    let mut waiting = Waiting { check, recv, jobs, asked_us: t, buf: [0; MSG_MAX] };
    let mut memory = Memory::new();
    let scratch = memory.as_mut().map_or(&mut [][..], Memory::bytes);
    let bytes = scratch.len();
    let r = srv.run_inspection(scratch, &mut waiting);
    let ms = abi::time_mono().unwrap_or(0).saturating_sub(t) / 1000;
    let (spare, used) = stack::spare();
    say(format_args!(
        "fs-svc: inspect {:?} findings={} first={} ms={ms} scratch={bytes} stack_spare={spare} stack_used={used}\n",
        r.verdict, r.findings, r.first
    ));
    true
}
