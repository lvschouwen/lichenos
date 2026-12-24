//! The fs system service (#630, ADR-001 option D): the filesystem as a U-mode process the kernel starts from the slot's
//! bundle. The logic is `lichen_fs::server` and `lichen_fs::blkclient` (host-tested over the kernel's real block
//! service); this file is the machine glue: the IPC syscalls for the serve loop and for the block service's calls.
//!
//! - The card is reached only through the kernel's block service (`svc::blk`, BLK): no MMIO, no DMA, no card driver in
//!   this process. Every call to it is bounded (`BLK_TIMEOUT_US`), and a service that ended is connected again at the
//!   next call.
//! - It starts and stays up with no card, a bad card or no block service at all: it answers ENODEV or EIO per request.
//!   Nothing here exits on a card's account, so the health window (#783) sees a running service whatever the card does.
//! - Clients are told apart by the kernel-attested IPC badge and `recv::SYSTEM`, never by anything in a message.
//! - Between requests it asks the kernel for a storage job, every `JOB_POLL_US`: an app image to send (#634), and in
//!   a dev image the console's format, check and upload (#836). The kernel cannot call a service, so this poll is how it
//!   reaches fs; a kernel with no job source says ENOTSUP once and is not asked again.
//! - The structural check (#960, `inspect`) runs in this one thread too: it looks at the queue between two reads.
#![no_std]
#![no_main]

#[cfg(feature = "benchfmt")]
mod benchfmt;
mod inspect;
#[cfg(feature = "selftest")]
mod selftest;

use abi::kobj::{recv, IpcDesc};
use abi::msg::MSG_MAX;
use abi::svc::id;
use core::cell::{Cell, RefCell, UnsafeCell};
use core::mem::MaybeUninit;
use lichen_abi as abi;
use lichen_fs::blkclient::{BlkClient, BlkMedium, RunBlock, Shared, Transport, RUN_BYTES};
use lichen_fs::server::{CardState, Medium, Peer, Server, CARD_LAYOUT};
use lichen_fs::{HybridBackend, HybridToken};

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

/// How long one call to the block service may take: a run that breaks off takes the kernel's host core about 1.5 s,
/// about 2 s at worst (platform sdmmc deadlines, ADR-001); one that went well is programmed for at most 0.5 s after it; and a
/// margin. A call that is not answered by then ends with ETIMEDOUT, the card is `Io` for the engine and the next request goes on.
const BLK_TIMEOUT_US: usize = 2_500_000;
/// How long the serve loop waits for a request before it looks at the card again (microseconds).
const IDLE_WAIT_US: usize = 1_000_000;
/// How often the kernel is asked for a storage job, and so the serve loop's wait while it has a job source.
const JOB_POLL_US: usize = 200_000;
/// A job that waits for the search for free blocks gets a step this long after its last one, also while clients keep the queue
/// full: 918 steps for 100 MB in use, so well under a minute and not three, and requests are served for 20 ms in between.
const JOB_STEP_US: u64 = 20_000;
/// IPC_REPLY attempts while core 1's mailbox to the router is full.
const REPLY_TRIES: usize = 8;
/// Files open at once: four over all clients and one for the kernel's jobs (`server::quota`, #968). Each costs about 4 KB of
/// the data place, where this process's stack is too.
const FILES: usize = 5;
/// What the stack probe paints below the stack's first bytes.
const PAINT: u32 = 0xA5A5_A5A5;

/// IPC syscalls take the descriptor by pointer in a1 (a0 for REPLY).
fn ipc(nr: usize, a0: usize, d: &mut IpcDesc, timeout: usize) -> isize {
    let mut raw = [0u8; IpcDesc::SIZE];
    if d.encode(&mut raw).is_err() {
        return abi::err::EINVAL;
    }
    let p = raw.as_mut_ptr() as usize;
    let r = if nr == abi::sys::IPC_REPLY { abi::syscall(nr, p, 0, 0) } else { abi::syscall(nr, a0, p, timeout) };
    d.decode_out(&raw);
    r
}

/// The calls to the kernel's block service: connected on first use and again after it ended.
struct Wire {
    /// The SVC_CONNECT handle, 0 for none.
    ep: Cell<usize>,
}

/// Where runs of sectors cross (#830). The kernel copies to and from it, so it lies on a line of its own at both ends.
#[repr(C, align(64))]
struct Run(UnsafeCell<RunBlock>);
const _: () = assert!(align_of::<Run>() == abi::svc::blk::RUN_ALIGN && size_of::<Run>() == RUN_BYTES);
static RUN: Static<Run> = Static(Run(UnsafeCell::new([0; RUN_BYTES])));

impl Transport for Wire {
    fn now_us(&mut self) -> Option<u64> {
        abi::time_mono().ok()
    }
    fn run_block(&mut self) -> Option<(u32, &mut RunBlock)> {
        let p = RUN.0 .0.get();
        // SAFETY: `CLIENT` holds the only `Wire`, whose `&mut self` this reference keeps; the kernel uses the block only within a
        // `call`, which takes that `&mut self` too, so never while the reference lives.
        Some((p as u32, unsafe { &mut *p }))
    }
    fn call(&mut self, msg: &[u8], reply: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
        if self.ep.get() == 0 {
            let h = abi::syscall(abi::sys::SVC_CONNECT, id::BLK as usize, 0, 0);
            if h <= 0 {
                return Err(if h == 0 { abi::err::ENODEV } else { h });
            }
            self.ep.set(h as usize);
        }
        let mut d = IpcDesc {
            send_ptr: msg.as_ptr() as u32,
            send_len: msg.len() as u32,
            recv_ptr: reply.as_mut_ptr() as u32,
            recv_cap: reply.len() as u32,
            ..IpcDesc::default()
        };
        let r = ipc(abi::sys::IPC_CALL, self.ep.get(), &mut d, BLK_TIMEOUT_US);
        match r {
            0 => Ok(d.out_len as usize),
            // the kernel's service answered with an error: the connection is fine
            e if abi::err::is_code(e) && e != abi::err::EPIPE && e != abi::err::EBADF && e != abi::err::EREVOKED => {
                Err(e)
            }
            // the connection is dead (the service ended, or the handle is gone): drop it, connect again next time
            e => {
                abi::handle_close(self.ep.get());
                self.ep.set(0);
                Err(e)
            }
        }
    }
}

/// Process-wide state in .bss. One thread, so no cell is ever borrowed twice.
struct Static<T>(T);
// SAFETY: this process has one thread of control; nothing here is touched from an interrupt or another hart.
unsafe impl<T> Sync for Static<T> {}

static CLIENT: Static<Shared<Wire>> = Static(RefCell::new(BlkClient::new(Wire { ep: Cell::new(0) })));
type Dev = lichen_fs::blkclient::BlkDev<'static, Wire>;
type Tok = HybridToken<Dev, FILES>;
static TOKEN: Static<UnsafeCell<Tok>> = Static(UnsafeCell::new(Tok::new()));
/// Who may do what: the core apps' roles (#838). The bench self-test writes the whole card as a system peer of its own, so
/// its image keeps the whole-card policy.
#[cfg(not(feature = "selftest"))]
use lichen_fs::server::CoreRoles as Roles;
#[cfg(feature = "selftest")]
use lichen_fs::server::SystemOnly as Roles;

type Srv = Server<'static, BlkMedium<'static, Wire, Tok>, Roles, FILES, HybridBackend<'static, Dev, FILES>>;
static SERVER: Static<UnsafeCell<MaybeUninit<Srv>>> = Static(UnsafeCell::new(MaybeUninit::uninit()));

/// The mount token for one mount at a time: the server asks only while nothing is mounted (`Medium::attach`).
fn token() -> &'static mut Tok {
    // SAFETY: `Medium::attach`'s contract: the previous mount, which held the only other reference, was dropped first.
    unsafe { &mut *TOKEN.0.get() }
}

/// The free room of the stack, which lies at the bottom of the data region: painted at start, so its use shows later.
mod stack {
    use super::PAINT;
    unsafe extern "C" {
        /// The linker's lowest address of the stack (16-aligned).
        static _stack_bottom: u8;
    }
    fn sp() -> usize {
        let sp: usize;
        // SAFETY: reads the stack pointer register.
        unsafe { core::arch::asm!("mv {}, sp", out(reg) sp) };
        sp
    }
    fn floor() -> usize {
        // SAFETY: only the symbol's address is used.
        core::ptr::addr_of!(_stack_bottom) as usize
    }
    /// Paint everything between the bottom and 256 bytes below the current stack pointer.
    pub fn paint() {
        let (lo, hi) = (floor(), sp().saturating_sub(256) & !3);
        let mut a = lo;
        while a < hi {
            // SAFETY: the range is this process's own stack below what is live of it.
            unsafe { (a as *mut u32).write_volatile(PAINT) };
            a += 4;
        }
    }
    /// (bytes of room never touched, bytes the stack and anything else has used of the painted range).
    pub fn spare() -> (usize, usize) {
        let (lo, hi) = (floor(), sp().saturating_sub(256) & !3);
        let mut a = lo;
        // SAFETY: as `paint`: reads of the same range.
        while a < hi && unsafe { (a as *const u32).read_volatile() } == PAINT {
            a += 4;
        }
        (a - lo, hi.saturating_sub(a))
    }
}

/// The caller's kernel-attested identity out of the receive descriptor.
fn peer(d: &IpcDesc) -> Peer {
    Peer { badge: d.out_badge, pid: d.out_pid, caps: d.out_caps, system: d.out_flags & recv::SYSTEM != 0 }
}

/// IPC_REPLY, tried again while core 1's mailbox to the router is full (EAGAIN: the router never saw it, the token is
/// still live); a few tries, then the reply is given up (the caller's own timeout ends its call).
fn reply(r: &mut IpcDesc) {
    for _ in 0..REPLY_TRIES {
        match ipc(abi::sys::IPC_REPLY, 0, r, 0) {
            e if e == abi::err::EAGAIN => abi::yield_now(),
            _ => return,
        }
    }
}

/// When to ask the kernel for a storage job again; `None`: it has no job source.
struct Jobs(Option<u64>);

impl Jobs {
    /// Ask when due and do what comes: true after a job, which may have changed the volume.
    #[inline(never)]
    fn poll(&mut self, srv: &mut Srv) -> bool {
        let did = self.when_due(|| srv.serve_job(&CLIENT.0, &CARD_LAYOUT));
        if srv.busy_job() {
            let soon = abi::time_mono().unwrap_or(0) + JOB_STEP_US;
            self.0 = self.0.map(|due| due.min(soon));
        }
        did
    }

    /// `take` when it is time to ask again: true when it found a job.
    fn when_due(&mut self, take: impl FnOnce() -> Result<bool, isize>) -> bool {
        let Some(due) = self.0 else { return false };
        let now = abi::time_mono().unwrap_or(0);
        if now < due {
            return false;
        }
        let got = take();
        // from after the job, which can take minutes (a format of a large card)
        let again = abi::time_mono().unwrap_or(0) + JOB_POLL_US as u64;
        self.0 = (got != Err(abi::err::ENOTSUP)).then_some(again);
        got == Ok(true)
    }

    fn wait_us(&self) -> usize {
        if self.0.is_some() {
            JOB_POLL_US
        } else {
            IDLE_WAIT_US
        }
    }
}

/// Log a card change once, with the stack's high-water mark (bench rows read it).
#[inline(never)]
fn watch(last: &mut Option<CardState>, srv: &mut Srv) {
    let now = srv.medium().card();
    if *last == Some(now) {
        return;
    }
    *last = Some(now);
    // Mounting only reads: a blank, foreign or damaged card is named here and stays untouched (#836).
    let vol = if now.present { srv.probe() } else { srv.volume_state() };
    let (spare, used) = stack::spare();
    say(format_args!(
        "fs-svc: card present={} sectors={} gen={} wp={} volume={} stack_spare={spare} stack_used={used}\n",
        now.present as u8,
        now.sectors,
        now.generation,
        now.write_protected as u8,
        vol.name()
    ));
}

/// One log line.
fn say(args: core::fmt::Arguments<'_>) {
    let mut l = abi::Line::new();
    let _ = core::fmt::Write::write_fmt(&mut l, args);
    abi::write(l.as_str());
}

// about 26 KiB at worst, the card check (tools/image_stack.py); the 16 KiB that `RUN` takes were this stack's (#830), and so
// were the 8 KiB of the map of free blocks (#982)
lichen_abi::stack!(40 * 1024);

// Everything the loop below calls keeps a frame of its own (`inline(never)`): inlined, the buffers of a job or a card
// check would lie under every request too.
#[unsafe(no_mangle)]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    stack::paint();
    abi::write("fs-svc: up\n");
    // SAFETY: the static is valid for writes and nothing refers into it yet; `init_at` builds the server (several KB) in
    // place, never on the stack.
    let srv: &mut Srv = unsafe {
        let p = (*SERVER.0.get()).as_mut_ptr();
        Srv::init_at(p, BlkMedium::new(&CLIENT.0, token), Roles);
        &mut *p
    };
    let mut buf = [0u8; MSG_MAX];
    let mut last = None;
    let mut jobs = Jobs(Some(0));
    let mut asked_us = 0;
    // background steps done since the last line about them, and whether the last one left more to do
    let (mut steps, mut more) = (0u32, false);
    #[cfg(feature = "selftest")]
    let mut tested = false;
    #[cfg(feature = "benchfmt")]
    let mut provisioned = false;
    loop {
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        // Steps follow each other at once, with a look at the queue in between. A request ends the run until the loop has
        // been quiet for the whole wait again: a client that sends one after another is not slowed by a step each (#958).
        let wait = if more { 0 } else { jobs.wait_us() };
        if ipc(abi::sys::IPC_RECV, recv_handle, &mut d, wait) == 0 {
            serve(srv, &d, &mut buf);
            more = false;
            if inspect::run(srv, recv_handle, &mut jobs) {
                last = None; // the card line again: the volume was mounted anew
            }
        } else {
            more = idle_step(srv);
            steps += u32::from(more);
            if !more && steps > 0 {
                let (spare, used) = stack::spare();
                say(format_args!("fs-svc: idle step done steps={steps} stack_spare={spare} stack_used={used}\n"));
                steps = 0;
            }
        }
        if jobs.poll(srv) {
            last = None; // the card line again, with the volume as the job left it
            let (spare, used) = stack::spare();
            say(format_args!("fs-svc: job done stack_spare={spare} stack_used={used}\n"));
        }
        watch(&mut last, srv);
        power_off_sync(srv, &mut asked_us);
        // bench only (sd-image kernel): a blank RAM disk gets the hybrid layout once, then the idle step is timed
        #[cfg(feature = "benchfmt")]
        if !provisioned && srv.volume_state() == lichen_fs::server::VolumeState::Blank {
            provisioned = true;
            if benchfmt::provision(srv, token()) {
                last = None; // the next pass prints the mounted card's line
            }
        }
        // bench only: once the card is up, drive the server with synthetic connections and print the verdict
        #[cfg(feature = "selftest")]
        if !tested && last.is_some_and(|c: CardState| c.present) {
            tested = true;
            selftest::run(srv);
        }
    }
}

/// At most this often fs asks whether a power-off waits (#631); the idle receive wakes it at least once a second, and
/// the kernel gives the whole handshake 3 s.
const SHUTDOWN_ASK_US: u64 = 500_000;

/// A booked power-off: flush the volume and say so. A flush that fails is not reported done: it is tried again.
#[inline(never)]
fn power_off_sync(srv: &mut Srv, asked_us: &mut u64) {
    let now = abi::time_mono().unwrap_or(0);
    if now.wrapping_sub(*asked_us) < SHUTDOWN_ASK_US {
        return;
    }
    *asked_us = now;
    if !CLIENT.0.borrow_mut().shutdown(false) {
        return;
    }
    let ok = srv.sync_all();
    // the line first: once the kernel hears "done" it stops this core
    abi::write(if ok { "fs-svc: synced for power-off\n" } else { "fs-svc: power-off sync failed\n" });
    if ok {
        CLIENT.0.borrow_mut().shutdown(true);
    }
}

/// A moment with no request waiting: one step of the volume's background work (the bench image times it).
#[inline(never)]
fn idle_step(srv: &mut Srv) -> bool {
    #[cfg(feature = "benchfmt")]
    let t = benchfmt::now();
    let did = srv.idle();
    #[cfg(feature = "benchfmt")]
    if did {
        benchfmt::idle_done(benchfmt::now().saturating_sub(t));
    }
    did
}

/// One wake of the serve loop: a request to answer, or a notice of the kernel.
#[inline(never)]
fn serve(srv: &mut Srv, d: &IpcDesc, buf: &mut [u8; MSG_MAX]) {
    if d.out_flags & recv::PEER_CLOSED != 0 && !srv.closed(d.out_badge) {
        say(format_args!("fs-svc: an app ended with a file unfinished, its last writes are lost\n"));
    }
    if d.out_flags & recv::PEER_LOST != 0 {
        // the lost notices name no connection: fail closed, every client starts afresh
        let unfinished = srv.lost();
        if unfinished > 0 {
            say(format_args!("fs-svc: {unfinished} connections ended with a file unfinished, last writes are lost\n"));
        }
    }
    if d.out_handle != 0 {
        // a request carries no handle: close what came, so a client cannot fill this table
        abi::handle_close(d.out_handle as usize);
    }
    if d.out_reply == 0 {
        return;
    }
    let n = if d.out_handle != 0 {
        lichen_fs::server::refuse(buf, d.out_len as usize, abi::err::EINVAL)
    } else {
        srv.serve(&peer(d), buf, d.out_len as usize)
    };
    let mut r = IpcDesc { send_ptr: buf.as_ptr() as u32, send_len: n as u32, reply: d.out_reply, ..IpcDesc::default() };
    reply(&mut r);
}
