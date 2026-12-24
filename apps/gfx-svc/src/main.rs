//! The gfx system service (#790, ADR-001 option D): the compositor as a U-mode process the kernel starts from the
//! slot's bundle. The logic is `lichen_gfx::service` (host-tested); this file is the machine glue: shm syscalls for the
//! surfaces, the display service's IPC for the back buffer and the flip, and the serve loop on the gfx endpoint.
//!
//! - The back buffer is reached through one PMP window the kernel opens and re-points (`kcore::gfxwin`); the kernel
//!   owns scan-out, the flip and the cache write-back, and no DMA ever reads this process's memory.
//! - Surfaces are shm this process creates; clients get a handle without REVOKE, so only this process can revoke.
//! - Never in a prod image: the prod table is empty until #630 puts the real services in it.
#![no_std]
#![no_main]

use abi::calls::prot;
use abi::kobj::{recv, IpcDesc};
use abi::msg::{self, Header, Payload, MSG_MAX};
use abi::rights;
use abi::svc::display::{self, FRAME_ADDR, FRAME_BYTES};
use abi::svc::{audio, gfx, id, notice, system};
use lichen_abi as abi;
use lichen_gfx::notices::{Desk, Name, Notices};
use lichen_gfx::service::{Caller, Scanout, Service, Step, SurfMem, MAPPED};

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

/// How long the serve loop waits for a request when it has nothing to compose, microseconds.
const IDLE_WAIT_US: usize = 2_000;
/// Passes between two asks of the kernel for the hold-Esc system raise (about 64 ms idle: a 2 s hold needs no faster).
const RECLAIM_EVERY: u32 = 32;
/// How long the system service may take over an answer about the notices, microseconds: composing waits for it, so well
/// under a frame. Without an answer a notice is only listed.
const SYSTEM_WAIT_US: usize = 8_000;
/// The rights a client's copy of a surface has: map, read and write; never REVOKE, DUP or TRANSFER, so it cannot hand
/// the surface on.
const CLIENT_RIGHTS: u32 = rights::MAP | rights::READ | rights::WRITE;
/// What gfx's own duplicate holds: the client's rights plus TRANSFER, which moving it in the reply needs.
const DUP_RIGHTS: u32 = CLIENT_RIGHTS | rights::TRANSFER;
/// IPC_REPLY attempts while the mailbox is full.
const REPLY_TRIES: usize = 8;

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

/// The surfaces' memory: shm objects this process creates.
struct Shm {
    /// Mappings held: (object handle, address, bytes).
    maps: [Option<(u32, usize, usize)>; MAPPED],
}

impl SurfMem for Shm {
    fn create(&mut self, bytes: u32) -> Result<u32, isize> {
        let h = abi::syscall(abi::sys::SHM_CREATE, bytes as usize, 0, 0);
        if h > 0 {
            Ok(h as u32)
        } else {
            Err(if h < 0 { h } else { abi::err::EINVAL })
        }
    }
    fn client_handle(&mut self, key: u32) -> Result<u32, isize> {
        let h = abi::syscall(abi::sys::HANDLE_DUP, key as usize, DUP_RIGHTS as usize, 0);
        if h > 0 {
            Ok(h as u32)
        } else {
            Err(if h < 0 { h } else { abi::err::EINVAL })
        }
    }
    fn map(&mut self, key: u32) -> Result<(), isize> {
        let slot = self.maps.iter().position(Option::is_none).ok_or(abi::err::ENOSPC)?;
        let (addr, len) = abi::syscall6(abi::sys::SHM_MAP, [key as usize, prot::READ as usize, 0, 0, 0, 0]);
        if addr < 0 {
            return Err(addr);
        }
        self.maps[slot] = Some((key, addr as usize, len));
        Ok(())
    }
    fn unmap(&mut self, key: u32) {
        if let Some(m) = self.maps.iter_mut().find(|m| m.is_some_and(|m| m.0 == key)) {
            abi::syscall(abi::sys::SHM_UNMAP, key as usize, 0, 0);
            *m = None;
        }
    }
    fn close_handle(&mut self, handle: u32) {
        abi::syscall(abi::sys::HANDLE_CLOSE, handle as usize, 0, 0);
    }
    fn pixels(&self, key: u32) -> Option<&[u16]> {
        let (_, addr, len) = self.maps.iter().flatten().find(|m| m.0 == key).copied()?;
        // SAFETY: `addr..addr + len` is a window SHM_MAP just gave this process, read-only, mapped until `unmap`
        // (which `pixels`' borrow of `self` outlives), 2-aligned (a page-aligned pool block). The client holds a
        // writable mapping of the same bytes and may write while this slice is read: the worst outcome is a torn
        // pixel row on the glass, never a fault (any bit pattern is a valid u16). Rust's aliasing rules do not
        // describe a concurrent writer; a volatile read path is the open rev-632 L6 item.
        Some(unsafe { core::slice::from_raw_parts(addr as *const u16, len / 2) })
    }
    fn destroy(&mut self, key: u32) {
        self.unmap(key);
        abi::syscall(abi::sys::SHM_REVOKE, key as usize, 0, 0);
        abi::syscall(abi::sys::HANDLE_CLOSE, key as usize, 0, 0);
    }
}

/// The kernel's display side, over the display service's endpoint.
struct Disp {
    ep: u32,
    /// The buffer whose window is open, between a BACK answer and the next FLIP.
    back: Option<usize>,
}

impl Disp {
    /// Has the user held Esc for 2 s (the kernel's input service saw it)? Taking the answer clears it.
    fn reclaim_due(&self) -> bool {
        matches!(self.call(&display::Request::Reclaim), Ok(display::Reply::Reclaim { due: true }))
    }
    fn call(&self, req: &display::Request) -> Result<display::Reply, isize> {
        let mut inb = [0u8; MSG_MAX];
        ask(self.ep, req, &mut inb, abi::calls::TIMEOUT_FOREVER as usize)
    }
}

/// One call to a service of the kernel's: the answer borrows `inb`.
fn ask<'a, Q: Payload<'a>, R: Payload<'a>>(
    ep: u32,
    req: &Q,
    inb: &'a mut [u8; MSG_MAX],
    wait: usize,
) -> Result<R, isize> {
    let mut out = [0u8; MSG_MAX];
    let n = msg::encode(req, 1, &mut out).map_err(|_| abi::err::EINVAL)?;
    let mut d = IpcDesc {
        send_ptr: out.as_ptr() as u32,
        send_len: n as u32,
        recv_ptr: inb.as_mut_ptr() as u32,
        recv_cap: inb.len() as u32,
        ..IpcDesc::default()
    };
    let r = ipc(abi::sys::IPC_CALL, ep as usize, &mut d, wait);
    if r < 0 {
        return Err(r);
    }
    match msg::decode::<R>(&inb[..d.out_len as usize]) {
        Ok((_, Ok(rep))) => Ok(rep),
        Ok((_, Err(code))) => Err(code as isize),
        Err(_) => Err(abi::err::EPROTO),
    }
}

/// The notices' view of the machine.
struct Sys {
    /// The system service. None without one: notices are listed as from an unknown app and show no banner, everything else works.
    system: Option<u32>,
    /// The audio service, connected with the first tone: at our start it does not run yet.
    audio: Option<u32>,
}

impl Sys {
    /// One NOTE to the audio service. A call with a deadline, not IPC_SEND: that has none, and a service that hangs would
    /// hold the screen. The deadline is the call's, not a bound on the wait: core 0 has to answer the withdrawal, so a long
    /// pass of core 0 (a flash erase, a card that does not answer) comes on top.
    fn note(&mut self, level: notice::Level) -> Result<(), isize> {
        let ep = match self.audio {
            Some(ep) => ep,
            None => match abi::syscall(abi::sys::SVC_CONNECT, id::AUDIO as usize, 0, 0) {
                ep if ep > 0 => *self.audio.insert(ep as u32),
                e => return Err(e),
            },
        };
        let mut inb = [0u8; MSG_MAX];
        ask::<_, audio::Reply>(ep, &audio::Request::Note { level }, &mut inb, SYSTEM_WAIT_US).map(drop)
    }
}

impl Desk for Sys {
    fn sound(&mut self, level: notice::Level) {
        for _ in 0..2 {
            // EPIPE: the service we were connected to has ended. The next one is asked once
            if self.note(level) != Err(abi::err::EPIPE) {
                return;
            }
            if let Some(ep) = self.audio.take() {
                abi::handle_close(ep as usize);
            }
        }
    }
    fn alert_state(&mut self, pid: u32, unread: bool) -> Result<(bool, Name), isize> {
        let mut inb = [0u8; MSG_MAX];
        let ep = self.system.ok_or(abi::err::ENODEV)?;
        match ask(ep, &system::Request::AlertState { pid, unread }, &mut inb, SYSTEM_WAIT_US)? {
            system::Reply::Alert { clear, name } => Ok((clear, Name::clean(name))),
            _ => Err(abi::err::EPROTO),
        }
    }
    fn setting_is(&mut self, key: &str, value: &str) -> Result<bool, isize> {
        let mut inb = [0u8; MSG_MAX];
        let req = system::Request::SettingGet { key };
        let ep = self.system.ok_or(abi::err::ENODEV)?;
        match ask(ep, &req, &mut inb, SYSTEM_WAIT_US) {
            Ok(system::Reply::Setting { value: v }) => Ok(v == value.as_bytes()),
            // never set: the default holds
            Err(e) if e == abi::err::ENOENT => Ok(false),
            Ok(_) => Err(abi::err::EPROTO),
            Err(e) => Err(e),
        }
    }
    fn now_us(&self) -> u64 {
        abi::time_mono().unwrap_or(0)
    }
}

impl Disp {
    /// Tell the kernel's input routing which process has the focus (0: nobody).
    fn focus(&self, pid: u32) -> Result<(), isize> {
        self.call(&display::Request::Focus { pid }).map(|_| ())
    }
}

impl Scanout for Disp {
    fn back(&mut self) -> Option<(usize, &mut [u16])> {
        let b = match self.back {
            Some(b) => b,
            None => match self.call(&display::Request::Back) {
                Ok(display::Reply::Back { buffer }) => buffer as usize,
                _ => return None, // EBUSY while a flip is pending, or the kernel refused
            },
        };
        self.back = Some(b);
        // SAFETY: the kernel answered BACK for buffer `b`, so the PMP window over exactly FRAME_BYTES at
        // FRAME_ADDR[b] is open in this process's view until the next FLIP (it is off while a flip is pending, and
        // an access then would fault, ending this process, never reaching memory). The frame is 2-aligned; this
        // process is its only writer, and the slice is dropped before the flip.
        Some((b, unsafe { core::slice::from_raw_parts_mut(FRAME_ADDR[b] as *mut u16, FRAME_BYTES as usize / 2) }))
    }
    fn flip(&mut self, first: u32, rows: u32) -> Result<(), isize> {
        let req = display::Request::Flip { first: first as u16, rows: rows as u16 };
        // the kernel closes the window before it flips and keeps it closed on a refusal: whatever the answer, the slice
        // is stale (rev-790 M1); the next BACK opens the window again
        self.back = None;
        self.call(&req)?;
        Ok(())
    }
}

/// The header an error answer takes when the request's own could not be read: the caller's call must still end.
fn fallback_header() -> Header {
    Header { service: id::GFX, version: gfx::VERSION, kind: abi::msg::Kind::Request, op: 0, len: 0, txn: 0, status: 0 }
}

/// IPC_REPLY, tried again while core 1's mailbox to the router is full (EAGAIN: the router never saw it, the token is
/// still live); a few tries, then it counts as undelivered (rev-790 L2).
fn reply(r: &mut IpcDesc) -> bool {
    for _ in 0..REPLY_TRIES {
        match ipc(abi::sys::IPC_REPLY, 0, r, 0) {
            0 => return true,
            e if e == abi::err::EAGAIN => abi::yield_now(),
            _ => return false,
        }
    }
    false
}

/// Answer one request about the notices (#953): its ops are the gfx service's, its payload types its own. The caller is
/// who the kernel says it is. Kept apart from `serve_one`: both hold message buffers.
#[inline(never)]
fn serve_notice(kept: &mut Notices<Sys>, d: &IpcDesc, buf: &[u8]) {
    let mut out = [0u8; MSG_MAX];
    let n = if Header::peek(buf).is_ok_and(|h| h.op == notice::op::TAKE_OPEN) {
        let app = msg::decode::<notice::TakeOpen>(buf).map(|(h, req)| (h, req.map(|_| kept.take_open(d.out_caps))));
        match &app {
            Ok((h, Ok(Ok(app)))) => msg::encode_at(&notice::ToOpen { app: app.as_str() }, h.version, h.txn, &mut out),
            Ok((h, Ok(Err(code)))) => msg::encode_error(h, *code, &mut out),
            Ok((h, Err(_))) => msg::encode_error(h, abi::err::EINVAL, &mut out),
            Err(_) => refuse(buf, &mut out),
        }
    } else {
        match msg::decode::<notice::Request>(buf) {
            Ok((h, Ok(req))) => match kept.call(d.out_pid, d.out_caps, req) {
                Ok(rep) => {
                    if rep == notice::Reply::Posted {
                        abi::write("gfx-svc: notice kept\n");
                    }
                    msg::encode_at(&rep, h.version, h.txn, &mut out)
                }
                Err(code) => msg::encode_error(&h, code, &mut out),
            },
            Ok((h, Err(_))) => msg::encode_error(&h, abi::err::EINVAL, &mut out),
            Err(_) => refuse(buf, &mut out),
        }
    };
    let mut r = IpcDesc { reply: d.out_reply, ..IpcDesc::default() };
    if let Ok(n) = n {
        (r.send_ptr, r.send_len) = (out.as_ptr() as u32, n as u32);
    }
    // nothing to take back when the caller is gone: a kept notice stays
    reply(&mut r);
}

/// The answer to a message that could not be read, or that came with a handle.
fn refuse(buf: &[u8], out: &mut [u8; MSG_MAX]) -> abi::wire::WireResult<usize> {
    let h = Header::peek(buf).unwrap_or_else(|_| fallback_header());
    msg::encode_error(&h, abi::err::EINVAL, out)
}

/// Whether a message is about the notices, in the protocol version this service speaks.
fn is_notice(buf: &[u8]) -> bool {
    Header::peek(buf).is_ok_and(|h| h.service == id::GFX && h.version == gfx::VERSION && notice::op::is_notice(h.op))
}

/// Put the banner the notices ask for on the screen, or take it off.
fn show_banner(svc: &mut Service<Shm, Disp>, kept: &Notices<Sys>) {
    let card = kept.banner();
    if svc.set_banner(card) {
        abi::write(if card.is_some() { "gfx-svc: banner on\n" } else { "gfx-svc: banner off\n" });
    }
}

/// Answer one request message in `buf` (`len` bytes) from `d`'s sender; the reply is built in place.
fn serve_one(svc: &mut Service<Shm, Disp>, d: &IpcDesc, buf: &mut [u8; MSG_MAX], len: usize) {
    let mut out = [0u8; MSG_MAX];
    // what `call` answered, kept until the reply is known to be delivered (`Service::undelivered`)
    let mut pending: Option<(Caller, gfx::Reply, Option<u32>)> = None;
    let n = match msg::decode::<gfx::Request>(&buf[..len]) {
        Ok((h, Ok(req))) => {
            // the shell is whoever the kernel attests with cap::SHELL (out_caps), never a field of the message
            let who = Caller::attested(d.out_badge, d.out_pid, d.out_caps, d.out_flags);
            match svc.call(who, req) {
                Ok((rep, hv)) => match msg::encode_at(&rep, h.version, h.txn, &mut out) {
                    Ok(n) => {
                        pending = Some((who, rep, hv));
                        Ok(n)
                    }
                    Err(_) => {
                        // no reply can carry the handle: close it and free the surface
                        svc.undelivered(who, &rep, hv);
                        msg::encode_error(&h, abi::err::EIO, &mut out)
                    }
                },
                Err(code) => msg::encode_error(&h, code, &mut out),
            }
        }
        Ok((h, Err(_))) => msg::encode_error(&h, abi::err::EINVAL, &mut out),
        Err(abi::wire::WireError::Version) => {
            let h = Header::peek(&buf[..len]).unwrap_or_else(|_| fallback_header());
            msg::encode_error(&h, abi::err::ENOTSUP, &mut out)
        }
        // an undecodable header still gets an errno-only answer, or the caller's call never ends (rev-790 L2)
        Err(_) => {
            let h = Header::peek(&buf[..len]).unwrap_or_else(|_| fallback_header());
            msg::encode_error(&h, abi::err::EINVAL, &mut out)
        }
    };
    let mut r = IpcDesc { reply: d.out_reply, ..IpcDesc::default() };
    if let Ok(n) = n {
        r.send_ptr = out.as_ptr() as u32;
        r.send_len = n as u32;
        if let Some((_, _, Some(hv))) = pending {
            (r.send_handle, r.send_rights) = (hv, CLIENT_RIGHTS);
        }
    }
    let replied = n.is_ok() && reply(&mut r);
    let Some((who, rep, hv)) = pending else { return };
    // IPC_REPLY answers 0 also when the kernel handed the lent handle back (the caller was gone, or could not take
    // it): the descriptor has no flag for that, so the handle itself says: a moved handle has left this table, a
    // returned one still resolves (nothing allocates between the reply and this probe).
    let came_back = hv.is_some_and(|h| abi::syscall(abi::sys::HANDLE_INFO, h as usize, 0, 0) >= 0);
    if replied && !came_back {
        svc.delivered(who, &rep);
    } else {
        svc.undelivered(who, &rep, hv);
    }
}

/// One wake of the receive: a notice of the kernel, a message, or both.
fn serve(svc: &mut Service<Shm, Disp>, kept: &mut Notices<Sys>, d: &IpcDesc, buf: &mut [u8; MSG_MAX]) {
    if d.out_flags & recv::PEER_CLOSED != 0 {
        svc.peer_closed(d.out_badge);
    }
    if d.out_flags & recv::PEER_LOST != 0 {
        // the lost notices name no connection: fail closed, every surface goes and clients recreate
        svc.peer_lost(|_| false);
    }
    if d.out_handle != 0 {
        // no request carries a handle: close what came, one-way messages included, so this table stays the service's own
        abi::handle_close(d.out_handle as usize);
    }
    if d.out_reply == 0 {
        return;
    }
    let len = (d.out_len as usize).min(buf.len());
    if d.out_handle != 0 {
        let mut out = [0u8; MSG_MAX];
        let mut r = IpcDesc { reply: d.out_reply, ..IpcDesc::default() };
        if let Ok(n) = refuse(&buf[..len], &mut out) {
            (r.send_ptr, r.send_len) = (out.as_ptr() as u32, n as u32);
        }
        reply(&mut r);
    } else if is_notice(&buf[..len]) {
        serve_notice(kept, d, &buf[..len]);
        show_banner(svc, kept);
    } else {
        serve_one(svc, d, buf, len);
    }
}

// about 8 KiB at worst (tools/image_stack.py)
lichen_abi::stack!(24 * 1024);

#[unsafe(no_mangle)]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("gfx-svc: up\n");
    let ep = abi::syscall(abi::sys::SVC_CONNECT, id::DISPLAY as usize, 0, 0);
    if ep <= 0 {
        abi::write("gfx-svc: no display service\n");
        return -1;
    }
    let mut svc = Service::new(Shm { maps: [None; MAPPED] }, Disp { ep: ep as u32, back: None });
    let sys = abi::syscall(abi::sys::SVC_CONNECT, id::SYSTEM as usize, 0, 0);
    let mut kept = Notices::new(Sys { system: (sys > 0).then_some(sys as u32), audio: None });
    let mut buf = [0u8; MSG_MAX];
    let mut wait = IDLE_WAIT_US;
    let mut passes = 0u32;
    loop {
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        if ipc(abi::sys::IPC_RECV, recv_handle, &mut d, wait) == 0 {
            serve(&mut svc, &mut kept, &d, &mut buf);
        }
        // after every wake: compose what is damaged; poll without waiting while there is more to do
        wait = match svc.step() {
            Step::Idle => IDLE_WAIT_US,
            Step::Flipped { .. } | Step::Retry(_) => 0,
        };
        // only a full mailbox to the router (EAGAIN) is tried again, at the next pass; a client that is gone (ENOENT) is not
        svc.signal(|conn| abi::syscall(abi::sys::EP_SIGNAL, recv_handle, conn as usize, 0) != abi::err::EAGAIN);
        // the input focus moved (a present, the shell's FOCUS, a process gone): the kernel routes keys by it (rev-790 M2)
        if let Some(pid) = svc.take_focus_change()
            && svc.out.focus(pid).is_err()
        {
            svc.refocus();
        }
        // hold-Esc is the OS's: put the shell's surface on top and give it the keys, whatever the focused app does
        passes = passes.wrapping_add(1);
        if !passes.is_multiple_of(RECLAIM_EVERY) {
            abi::yield_now();
            continue;
        }
        if let Ok(now) = abi::time_mono() {
            svc.tick(now);
        }
        // before the raise below, which may put the lock's cover on the screen: no banner lies over that
        kept.poll();
        show_banner(&mut svc, &kept);
        if svc.out.reclaim_due() && svc.system_raise().is_err() {
            abi::write("gfx-svc: hold-Esc: no shell surface to raise\n");
        }
        abi::yield_now();
    }
}
