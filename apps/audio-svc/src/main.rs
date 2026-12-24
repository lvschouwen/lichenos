//! The audio system service (#874, ADR-001 option D): sound for the app in front, as a U-mode process the kernel starts from
//! the slot's bundle. The logic is `lichen_audio` (mixer, clients, when the output runs; host-tested); this file is the
//! machine glue: the shared-memory calls for the clients' blocks, the calls to the kernel's sound output (`svc::sndout`) and
//! the serve loop.
//!
//! - **One wait.** The clients' messages and the kernel's signal are two bits of one notification (EP_BIND, SVC_CONNECT), so
//!   with nothing to play the process sleeps until one of them comes; there is no polling.
//! - **Memory.** The stack and the one block the kernel copies from lie in the 8 KiB data place, of which the loader gives
//!   out the lower half; the clients and their streams lie in the heap block that the manifest's `heap_max` earns.
//! - No hardware access: the I2S controller, its DMA and the amplifier's pin are the kernel's.
//! - Clients are told apart by the kernel-attested pid and connection, never by anything in a message. What they write in
//!   their shared memory is only ever samples and a count that is cut to the ring.
#![no_std]
#![no_main]

use abi::calls::{prot, TIMEOUT_FOREVER};
use abi::kobj::{recv, IpcDesc};
use abi::msg::{self, MSG_MAX};
use abi::svc::audio::{Block, BLOCK_BYTES};
use abi::svc::{id, sndout, system};
use abi::{err, rights, sys};
use core::cell::UnsafeCell;
use lichen_abi as abi;
use lichen_audio::player::{volume, Output, Played, Player, Wait, Woke, KEY_VOLUME};
use lichen_audio::{Caller, Mem, Service, MAPPED};

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

const _: () = assert!(lichen_audio::service::CLIENTS == 4, "build.rs grants shared memory and handles for four");

/// The notification's bits: a message or a notice waits; the kernel's sound output has something to say.
const CLIENTS: usize = 0;
const OUTPUT: usize = 1;
/// Messages served before the output is looked at again, so many calls do not make it late.
const SERVE_MAX: usize = 4;
/// How long to wait before a signal is sent again that found the mailbox to the router full, microseconds.
const SIGNAL_AGAIN_US: u32 = 2_000;
/// How long a call to the kernel's sound output may take (it answers at once).
const OUTPUT_TIMEOUT_US: usize = 500_000;
/// How long the system service may take to say the volume: less than the block that plays meanwhile.
const VOLUME_TIMEOUT_US: usize = 8_000;
/// IPC_REPLY attempts while core 1's mailbox to the router is full.
const REPLY_TRIES: usize = 8;
/// The rights a client's copy of its block has: never REVOKE, DUP or TRANSFER, so it cannot hand the block on.
const CLIENT_RIGHTS: u32 = rights::MAP | rights::READ | rights::WRITE;
/// What our own duplicate holds: the client's rights plus TRANSFER, which moving it in the reply needs.
const DUP_RIGHTS: u32 = CLIENT_RIGHTS | rights::TRANSFER;

/// IPC syscalls take the descriptor by pointer in a1 (a0 for REPLY).
fn ipc(nr: usize, a0: usize, d: &mut IpcDesc, timeout: usize) -> isize {
    let mut raw = [0u8; IpcDesc::SIZE];
    if d.encode(&mut raw).is_err() {
        return err::EINVAL;
    }
    let p = raw.as_mut_ptr() as usize;
    let r = if nr == sys::IPC_REPLY { abi::syscall(nr, p, 0, 0) } else { abi::syscall(nr, a0, p, timeout) };
    d.decode_out(&raw);
    r
}

/// A call that answers with a handle.
fn handle(r: isize) -> Result<u32, isize> {
    if r > 0 {
        Ok(r as u32)
    } else {
        Err(if r < 0 { r } else { err::EINVAL })
    }
}

/// The clients' blocks: shared memory this process creates.
struct Shm {
    /// Mappings held: (object handle, address).
    maps: [Option<(u32, usize)>; MAPPED],
}

impl Mem for Shm {
    fn now_us(&self) -> u64 {
        abi::time_mono().unwrap_or(0)
    }
    fn create(&mut self, bytes: u32) -> Result<u32, isize> {
        handle(abi::syscall(sys::SHM_CREATE, bytes as usize, 0, 0))
    }
    fn client_handle(&mut self, key: u32) -> Result<u32, isize> {
        handle(abi::syscall(sys::HANDLE_DUP, key as usize, DUP_RIGHTS as usize, 0))
    }
    fn close_handle(&mut self, handle: u32) {
        abi::handle_close(handle as usize);
    }
    fn map(&mut self, key: u32) -> Result<(), isize> {
        let slot = self.maps.iter_mut().find(|m| m.is_none()).ok_or(err::ENOSPC)?;
        let (addr, len) = abi::syscall6(sys::SHM_MAP, [key as usize, prot::ALL as usize, 0, 0, 0, 0]);
        if addr < 0 {
            return Err(addr);
        }
        if len < BLOCK_BYTES {
            abi::syscall(sys::SHM_UNMAP, key as usize, 0, 0);
            return Err(err::EIO);
        }
        *slot = Some((key, addr as usize));
        Ok(())
    }
    fn unmap(&mut self, key: u32) {
        if let Some(m) = self.maps.iter_mut().find(|m| m.is_some_and(|m| m.0 == key)) {
            abi::syscall(sys::SHM_UNMAP, key as usize, 0, 0);
            *m = None;
        }
    }
    fn block(&self, key: u32) -> Option<Block<'_>> {
        let (_, addr) = self.maps.iter().flatten().find(|m| m.0 == key).copied()?;
        // SAFETY: SHM_MAP gave this process at least BLOCK_BYTES at `addr`, readable and writable, page-aligned, and they stay
        // mapped until `unmap`, which needs `self` mutably and so comes after the view. Only `Block`s are made of them here,
        // and what the client does to them meanwhile is what `Block`'s atomics are for.
        Some(unsafe { Block::from_raw(addr as *mut u8) })
    }
    fn destroy(&mut self, key: u32) {
        self.unmap(key);
        abi::syscall(sys::SHM_REVOKE, key as usize, 0, 0);
        abi::handle_close(key as usize);
    }
}

/// The block the kernel copies from, in this process's own data place.
struct Shared(UnsafeCell<sndout::Block>);
// SAFETY: the process has one thread, and `Kernel` is made once (`app_main`), so there is one `&mut` at a time.
unsafe impl Sync for Shared {}
static BLOCK: Shared = Shared(UnsafeCell::new(sndout::Block::new()));

/// Calls the service behind `ep` with the `n` bytes in `buf`; the reply, in the same buffer: the request is taken before the
/// reply is written.
fn call(ep: u32, buf: &mut [u8; MSG_MAX], n: usize, timeout: usize) -> Result<&[u8], isize> {
    let p = buf.as_mut_ptr() as u32;
    let mut d =
        IpcDesc { send_ptr: p, send_len: n as u32, recv_ptr: p, recv_cap: MSG_MAX as u32, ..IpcDesc::default() };
    match ipc(sys::IPC_CALL, ep as usize, &mut d, timeout) {
        r if r < 0 => Err(r),
        _ => buf.get(..d.out_len as usize).ok_or(err::EPROTO),
    }
}

/// The kernel's sound output and its system service, over a connection to each.
struct Kernel {
    ep: u32,
    system: u32,
}

impl Kernel {
    fn call(&self, req: &sndout::Request) -> Result<sndout::Reply, isize> {
        let mut buf = [0u8; MSG_MAX];
        let n = msg::encode(req, 1, &mut buf).map_err(|e| e.errno())?;
        match msg::decode::<sndout::Reply>(call(self.ep, &mut buf, n, OUTPUT_TIMEOUT_US)?) {
            Ok((_, Ok(rep))) => Ok(rep),
            Ok((_, Err(code))) => Err(code as isize),
            Err(_) => Err(err::EPROTO),
        }
    }
}

impl Output for Kernel {
    // not inlined: its buffer must not lie in the frame that mixes
    #[inline(never)]
    fn volume(&mut self) -> Option<u8> {
        let mut buf = [0u8; MSG_MAX];
        let n = msg::encode(&system::Request::SettingGet { key: KEY_VOLUME }, 1, &mut buf).ok()?;
        match system::setting_reply(call(self.system, &mut buf, n, VOLUME_TIMEOUT_US).ok()?).ok()? {
            Ok(value) => Some(volume(value)),
            Err(e) if e as isize == err::ENOENT => Some(volume(None)),
            Err(_) => None,
        }
    }
    fn status(&mut self) -> Result<sndout::Status, isize> {
        match self.call(&sndout::Request::Status)? {
            sndout::Reply::Status(s) => Ok(s),
            _ => Err(err::EPROTO),
        }
    }
    fn start(&mut self) -> Result<(), isize> {
        self.call(&sndout::Request::Start { addr: BLOCK.0.get() as u32 }).map(drop)
    }
    fn stop(&mut self) -> Result<(), isize> {
        self.call(&sndout::Request::Stop).map(drop)
    }
    fn block(&mut self) -> &mut sndout::Block {
        // SAFETY: `self` is the only way to the block and is borrowed mutably for as long as the reference lives. The kernel
        // only reads it, and by its number knows a block that is being written (`sndout::Block`).
        unsafe { &mut *BLOCK.0.get() }
    }
    fn now(&mut self) -> u64 {
        // no error to act on: this process comes in one image with a kernel that has the call
        abi::time_mono().unwrap_or(0)
    }
}

/// IPC_REPLY, tried again while core 1's mailbox to the router is full.
fn reply(r: &mut IpcDesc) -> bool {
    for _ in 0..REPLY_TRIES {
        match ipc(sys::IPC_REPLY, 0, r, 0) {
            0 => return true,
            err::EAGAIN => abi::yield_now(),
            _ => return false,
        }
    }
    false
}

/// Takes one message or notice, if one waits, and answers it. False: nothing waited.
#[inline(never)]
fn serve(svc: &mut Service<Shm>, recv_handle: usize) -> bool {
    let mut buf = [0u8; MSG_MAX];
    let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: MSG_MAX as u32, ..IpcDesc::default() };
    if ipc(sys::IPC_RECV, recv_handle, &mut d, 0) != 0 {
        return false;
    }
    if d.out_flags & recv::PEER_CLOSED != 0 {
        svc.peer_closed(d.out_badge);
    }
    if d.out_flags & recv::PEER_LOST != 0 {
        svc.peer_lost();
    }
    if d.out_handle != 0 {
        // no request carries a handle: close what came, so a client cannot fill this table. The request is answered as it is
        abi::handle_close(d.out_handle as usize);
    }
    if d.out_reply == 0 {
        return true;
    }
    let who = Caller { conn: d.out_badge, pid: d.out_pid, caps: d.out_caps };
    let mut out = [0u8; MSG_MAX];
    let (n, handle) = svc.answer(who, buf.get(..d.out_len as usize).unwrap_or(&[]), &mut out);
    let mut r = IpcDesc { send_ptr: out.as_ptr() as u32, send_len: n as u32, reply: d.out_reply, ..IpcDesc::default() };
    if let Some(h) = handle {
        (r.send_handle, r.send_rights) = (h, CLIENT_RIGHTS);
    }
    let replied = reply(&mut r);
    // IPC_REPLY also answers 0 when the kernel gave the handle back (the caller was gone or could not take it). Then it is
    // still in this table; one that moved is not, and nothing took its number in between
    if let Some(h) = handle
        && (!replied || abi::syscall(sys::HANDLE_INFO, h as usize, 0, 0) >= 0)
    {
        svc.undelivered(who, h);
    }
    true
}

/// "audio-svc: played N ms, late N": what the bench and a person with a complaint look for. By hand, since `core::fmt` alone
/// is a good part of a 16 KiB place.
fn report(p: Played) {
    abi::write("audio-svc: played ");
    number(p.ms);
    abi::write(" ms, late ");
    number(p.late);
    abi::write("\n");
}

fn number(mut n: u32) {
    let mut b = [0u8; 10];
    let mut at = b.len();
    loop {
        at -= 1;
        b[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    abi::write(core::str::from_utf8(&b[at..]).unwrap_or(""));
}

/// The notification the process sleeps on, with both sources bound, and the connections to the kernel's services.
fn connect(recv_handle: usize) -> Result<(usize, Kernel), isize> {
    let notify = handle(abi::syscall(sys::NOTIFY_CREATE, 0, 0, 0))? as usize;
    let ep = handle(abi::syscall(sys::SVC_CONNECT, id::SNDOUT as usize, notify, OUTPUT))?;
    let system = handle(abi::syscall(sys::SVC_CONNECT, id::SYSTEM as usize, 0, 0))?;
    match abi::syscall(sys::EP_BIND, recv_handle, notify, CLIENTS) {
        e if e < 0 => Err(e),
        _ => Ok((notify, Kernel { ep, system })),
    }
}

// two message buffers, or one while a part is mixed (tools/image_stack.py)
lichen_abi::stack!(3 * 1024);

#[unsafe(no_mangle)]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("audio-svc: up\n");
    // on either error the supervisor starts the process again, later each time
    let Some(svc) = service() else {
        abi::write("audio-svc: no heap\n");
        return err::ENOMEM;
    };
    let Ok((notify, mut kernel)) = connect(recv_handle) else {
        abi::write("audio-svc: no sound output or system service\n");
        return -1;
    };
    run(svc, &mut kernel, recv_handle, notify)
}

/// The clients and streams, in the heap block. Not inlined: they are made on the stack first, which must not stay in the
/// frame of `app_main`.
#[inline(never)]
fn service() -> Option<&'static mut Service<Shm>> {
    let base = abi::sbrk(core::mem::size_of::<Service<Shm>>() as isize);
    if base < 0 || !(base as usize).is_multiple_of(core::mem::align_of::<Service<Shm>>()) {
        return None;
    }
    let p = base as *mut Service<Shm>;
    // SAFETY: SBRK gave this process that many bytes at `base`, aligned (checked), and each call gives other ones; they are
    // written before the one reference to them is made, and stay for as long as the process lives.
    unsafe {
        p.write(Service::new(Shm { maps: [None; MAPPED] }));
        Some(&mut *p)
    }
}

/// Serves for ever; an error only when the notification itself cannot be waited on.
fn run(svc: &mut Service<Shm>, kernel: &mut Kernel, recv_handle: usize, notify: usize) -> isize {
    let mut player = Player::new();
    let mut woke = Woke::Output;
    loop {
        // the output first: its next block has a time to keep
        if woke == Woke::Output {
            player.pass(svc, kernel, woke);
        }
        // the endpoint signals once until the next receive, so it is emptied before the sleep
        let more = (0..SERVE_MAX).all(|_| serve(svc, recv_handle));
        // a client may just have started a sound: how long to sleep is known only now
        let wait = player.pass(svc, kernel, Woke::Other);
        let told = svc.signal(|conn| abi::syscall(sys::EP_SIGNAL, recv_handle, conn as usize, 0) != err::EAGAIN);
        if let Some(p) = player.take_played() {
            report(p);
        }
        let timeout = match wait {
            _ if more => 0,
            Wait::Forever if told => TIMEOUT_FOREVER,
            Wait::Micros(us) if told => us,
            Wait::Micros(us) => us.min(SIGNAL_AGAIN_US),
            Wait::Forever => SIGNAL_AGAIN_US,
        };
        woke = match abi::syscall(sys::EVENT_WAIT, notify, timeout as usize, 0) {
            // the player sees for itself whether its time is over
            err::ETIMEDOUT => Woke::Other,
            bits if bits < 0 => return bits,
            bits if bits & 1 << OUTPUT != 0 => Woke::Output,
            _ => Woke::Other,
        };
    }
}
