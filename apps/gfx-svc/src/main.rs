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
use abi::msg::{self, Header, MSG_MAX};
use abi::rights;
use abi::svc::display::{self, FRAME_ADDR, FRAME_BYTES};
use abi::svc::{gfx, id};
use lichen_abi as abi;
use lichen_gfx::service::{Caller, Scanout, Service, Step, SurfMem, MAPPED};

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[link_section = ".lichen.manifest"]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

/// How long the serve loop waits for a request when it has nothing to compose, microseconds.
const IDLE_WAIT_US: usize = 2_000;
/// The rights a client's copy of a surface has: map, read and write; never REVOKE, never DUP.
const CLIENT_RIGHTS: u32 = rights::MAP | rights::READ | rights::WRITE | rights::TRANSFER;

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
        let h = abi::syscall(abi::sys::HANDLE_DUP, key as usize, CLIENT_RIGHTS as usize, 0);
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
    fn call(&self, req: &display::Request) -> Result<display::Reply, isize> {
        let mut out = [0u8; MSG_MAX];
        let n = msg::encode(req, 1, &mut out).map_err(|_| abi::err::EINVAL)?;
        let mut inb = [0u8; MSG_MAX];
        let mut d = IpcDesc {
            send_ptr: out.as_ptr() as u32,
            send_len: n as u32,
            recv_ptr: inb.as_mut_ptr() as u32,
            recv_cap: inb.len() as u32,
            ..IpcDesc::default()
        };
        let r = ipc(abi::sys::IPC_CALL, self.ep as usize, &mut d, abi::calls::TIMEOUT_FOREVER as usize);
        if r < 0 {
            return Err(r);
        }
        match msg::decode::<display::Reply>(&inb[..d.out_len as usize]) {
            Ok((_, Ok(rep))) => Ok(rep),
            Ok((_, Err(code))) => Err(code as isize),
            Err(_) => Err(abi::err::EPROTO),
        }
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
        self.call(&req)?;
        self.back = None;
        Ok(())
    }
}

/// Answer one request message in `buf` (`len` bytes) from `d`'s sender; the reply is built in place.
fn serve_one(svc: &mut Service<Shm, Disp>, d: &IpcDesc, buf: &mut [u8; MSG_MAX], len: usize) {
    let mut out = [0u8; MSG_MAX];
    // what `call` answered, kept until the reply is known to be delivered (`Service::undelivered`)
    let mut pending: Option<(Caller, gfx::Reply, Option<u32>)> = None;
    let n = match msg::decode::<gfx::Request>(&buf[..len]) {
        Ok((h, Ok(req))) => {
            // the shell capability is never granted yet: no wire op raises focus for a client (#633 inc 2)
            let who = Caller { conn: d.out_badge, pid: d.out_pid, shell: false };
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
            Header::peek(&buf[..len]).and_then(|h| msg::encode_error(&h, abi::err::ENOTSUP, &mut out))
        }
        Err(_) => Header::peek(&buf[..len]).and_then(|h| msg::encode_error(&h, abi::err::EINVAL, &mut out)),
    };
    let mut r = IpcDesc { reply: d.out_reply, ..IpcDesc::default() };
    if let Ok(n) = n {
        r.send_ptr = out.as_ptr() as u32;
        r.send_len = n as u32;
        if let Some((_, _, Some(hv))) = pending {
            (r.send_handle, r.send_rights) = (hv, CLIENT_RIGHTS);
        }
    }
    let replied = n.is_ok() && ipc(abi::sys::IPC_REPLY, 0, &mut r, 0) == 0;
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

#[no_mangle]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("gfx-svc: up\n");
    let ep = abi::syscall(abi::sys::SVC_CONNECT, id::DISPLAY as usize, 0, 0);
    if ep <= 0 {
        abi::write("gfx-svc: no display service\n");
        return -1;
    }
    let mut svc = Service::new(Shm { maps: [None; MAPPED] }, Disp { ep: ep as u32, back: None });
    let mut buf = [0u8; MSG_MAX];
    let mut wait = IDLE_WAIT_US;
    loop {
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        if ipc(abi::sys::IPC_RECV, recv_handle, &mut d, wait) == 0 {
            if d.out_flags & recv::PEER_CLOSED != 0 {
                svc.peer_closed(d.out_badge);
            }
            if d.out_flags & recv::PEER_LOST != 0 {
                // the lost notices name no connection: fail closed, every surface goes and clients recreate
                svc.peer_lost(|_| false);
            }
            if d.out_reply != 0 {
                serve_one(&mut svc, &d, &mut buf, d.out_len as usize);
            }
        }
        // after every wake: compose what is damaged; poll without waiting while there is more to do
        wait = match svc.step() {
            Step::Idle => IDLE_WAIT_US,
            Step::Flipped { .. } | Step::Retry(_) => 0,
        };
        abi::yield_now();
    }
}
