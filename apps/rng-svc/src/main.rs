//! The rng system service (#773, ADR-001 option D): random bytes for apps as a U-mode process the kernel starts from the
//! slot's bundle. The policy is `lichen_rng` (health tests, conditioning, ChaCha20 CSPRNG, quota; host-tested); this file
//! is the machine glue: the IPC syscalls for the serve loop and for the kernel's `ENTROPY` service, the one place raw
//! hardware samples come from.
//!
//! - No hardware access: the process reads raw words only through `svc::entropy`, which the kernel answers to this process's
//!   pid alone. Nothing is random until `lichen_rng` has tested and conditioned it.
//! - It stays up whatever the source does: no entropy yet, a failed source or a seeding that cannot be had answer EAGAIN or
//!   EIO per request, so the health window (#783) sees a running service. It never answers with bytes that did not come
//!   from a seeded generator, and no secret is ever logged.
//! - Clients are told apart by the kernel-attested pid of the caller, never by anything in a message, and the quota stays with the pid
//!   across connections closing and opening.
#![no_std]
#![no_main]

use abi::kobj::IpcDesc;
use abi::msg::{self, Header, MSG_MAX};
use abi::svc::{entropy, id, rng};
use core::cell::{Cell, UnsafeCell};
use lichen_abi as abi;
use lichen_rng::{Fail, Service, Source, SourceError};

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

/// How long a call to the kernel's entropy service may take (it answers at once: 16 words, 14 us per read; codes skip the
/// ADC's zero reads, at most 41 per code, so about 9 ms at worst).
const ENTROPY_TIMEOUT_US: usize = 500_000;
/// How long the serve loop waits for a request (microseconds).
const IDLE_WAIT_US: usize = 1_000_000;
/// IPC_REPLY attempts while core 1's mailbox to the router is full.
const REPLY_TRIES: usize = 8;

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

/// One kind of raw word, a batch at a time, and the next unread word (`MAX_WORDS` when it is used up).
struct Batch {
    words: [u32; entropy::MAX_WORDS as usize],
    next: usize,
}

impl Batch {
    const fn new() -> Self {
        Batch { words: [0; entropy::MAX_WORDS as usize], next: entropy::MAX_WORDS as usize }
    }
}

/// Raw words from the kernel's entropy service: the noise codes (counted) and the RNG_DATA words (mixed, uncounted), each
/// a batch at a time; connected on first use and again after it ended.
struct Wire {
    /// The SVC_CONNECT handle, 0 for none.
    ep: Cell<usize>,
    codes: Batch,
    mix: Batch,
    txn: u32,
}

impl Wire {
    const fn new() -> Self {
        Wire { ep: Cell::new(0), codes: Batch::new(), mix: Batch::new(), txn: 0 }
    }

    /// The next word of one kind, refilling its batch when it is used up; a word is cleared once taken.
    fn take(&mut self, codes: bool) -> Result<u32, SourceError> {
        let b = if codes { &self.codes } else { &self.mix };
        if b.next >= b.words.len() {
            self.refill(codes)?;
        }
        let b = if codes { &mut self.codes } else { &mut self.mix };
        let w = b.words[b.next];
        b.words[b.next] = 0;
        b.next += 1;
        Ok(w)
    }

    /// One request for a full batch of codes (`codes`) or RNG_DATA words.
    fn refill(&mut self, codes: bool) -> Result<(), SourceError> {
        if self.ep.get() == 0 {
            let h = abi::syscall(abi::sys::SVC_CONNECT, id::ENTROPY as usize, 0, 0);
            if h <= 0 {
                return Err(SourceError::Unavailable);
            }
            self.ep.set(h as usize);
        }
        self.txn = self.txn.wrapping_add(1);
        let mut buf = [0u8; MSG_MAX];
        let req = if codes {
            entropy::Request::Codes { words: entropy::MAX_WORDS }
        } else {
            entropy::Request::Sample { words: entropy::MAX_WORDS }
        };
        let Ok(n) = msg::encode(&req, self.txn, &mut buf) else {
            return Err(SourceError::Unavailable);
        };
        let mut d = IpcDesc {
            send_ptr: buf.as_ptr() as u32,
            send_len: n as u32,
            recv_ptr: buf.as_mut_ptr() as u32,
            recv_cap: buf.len() as u32,
            ..IpcDesc::default()
        };
        match ipc(abi::sys::IPC_CALL, self.ep.get(), &mut d, ENTROPY_TIMEOUT_US) {
            0 => {}
            // the kernel answered with an error (the source is down or failed): the connection is fine
            e if abi::err::is_code(e) && e != abi::err::EPIPE && e != abi::err::EBADF && e != abi::err::EREVOKED => {
                return Err(SourceError::Unavailable);
            }
            // the connection is dead: drop it, connect again next time
            _ => {
                abi::handle_close(self.ep.get());
                self.ep.set(0);
                return Err(SourceError::Unavailable);
            }
        }
        let got = buf.get(..d.out_len as usize).and_then(|m| msg::decode::<entropy::Reply>(m).ok());
        let b = if codes { &mut self.codes } else { &mut self.mix };
        let data = match got {
            // a reply to another request, of the other kind, or a short batch, is no batch: the generator must never see a
            // word twice, a guess, or a mix word counted as a code
            Some((h, Ok(entropy::Reply::Codes { data }))) if codes && h.txn == self.txn => Some(data),
            Some((h, Ok(entropy::Reply::Words { data }))) if !codes && h.txn == self.txn => Some(data),
            _ => None,
        };
        let r = match data {
            Some(data) if data.len() == b.words.len() * 4 => {
                for (w, c) in b.words.iter_mut().zip(data.as_chunks::<4>().0) {
                    *w = u32::from_le_bytes(*c);
                }
                b.next = 0;
                Ok(())
            }
            _ => Err(SourceError::Unavailable),
        };
        // the raw words stay in no buffer but the batch, which `take` clears word by word
        abi::wipe(&mut buf);
        r
    }
}

impl Source for Wire {
    fn sample(&mut self) -> Result<u32, SourceError> {
        self.take(true)
    }
    fn mix(&mut self) -> Result<u32, SourceError> {
        self.take(false)
    }
}

/// Process-wide state in .bss. One thread, so nothing is ever borrowed twice.
struct Static<T>(T);
// SAFETY: this process has one thread of control; nothing here is touched from an interrupt or another hart.
unsafe impl<T> Sync for Static<T> {}

static SERVICE: Static<UnsafeCell<Service<Wire>>> = Static(UnsafeCell::new(Service::new(Wire::new())));

fn now_ms() -> u64 {
    abi::time_mono().map_or(0, |us| us / 1000)
}

/// IPC_REPLY, tried again while core 1's mailbox to the router is full.
fn reply(r: &mut IpcDesc) {
    for _ in 0..REPLY_TRIES {
        if ipc(abi::sys::IPC_REPLY, 0, r, 0) != abi::err::EAGAIN {
            return;
        }
        abi::yield_now();
    }
}

// about 2 KiB at worst; its place is 8 KiB (tools/image_stack.py)
lichen_abi::stack!(3 * 1024);

#[unsafe(no_mangle)]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("rng-svc: up\n");
    // SAFETY: one thread; this is the only reference to the service for the rest of the process's life.
    let svc = unsafe { &mut *SERVICE.0.get() };
    let mut buf = [0u8; MSG_MAX];
    let mut seeded = false;
    loop {
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        if ipc(abi::sys::IPC_RECV, recv_handle, &mut d, IDLE_WAIT_US) == 0 {
            serve(svc, &d, &mut buf);
        }
        // one line per boot, never a value
        if !seeded && svc.is_seeded() {
            seeded = true;
            abi::write("rng-svc: seeded\n");
        }
    }
}

/// One wake of the serve loop: a request to answer, or a notice of the kernel.
fn serve(svc: &mut Service<Wire>, d: &IpcDesc, buf: &mut [u8; MSG_MAX]) {
    // Allowances belong to the caller's pid (kernel-attested, generation-qualified), not to a connection: the notices that a
    // connection closed or was lost change nothing here, and a client cannot get a fresh allowance by reconnecting.
    if d.out_handle != 0 {
        // a request carries no handle: close what came, so a client cannot fill this table
        abi::handle_close(d.out_handle as usize);
    }
    if d.out_reply == 0 {
        return;
    }
    let n = if d.out_handle != 0 { error(buf, d.out_len as usize, abi::err::EINVAL) } else { answer(svc, d, buf) };
    let mut r = IpcDesc { send_ptr: buf.as_ptr() as u32, send_len: n as u32, reply: d.out_reply, ..IpcDesc::default() };
    reply(&mut r);
    // what was answered stays in no buffer of ours
    abi::wipe(buf);
}

/// An error reply for the request in `buf[..len]`.
fn error(buf: &mut [u8; MSG_MAX], len: usize, code: isize) -> usize {
    let h = buf.get(..len).and_then(|m| Header::peek(m).ok());
    match h {
        Some(h) => msg::encode_error(&h, code, buf).unwrap_or(0),
        None => 0,
    }
}

fn answer(svc: &mut Service<Wire>, d: &IpcDesc, buf: &mut [u8; MSG_MAX]) -> usize {
    let len = d.out_len as usize;
    let Some((h, Ok(req))) = buf.get(..len).and_then(|m| msg::decode::<rng::Request>(m).ok()) else {
        return error(buf, len, abi::err::EINVAL);
    };
    let mut bytes = [0u8; rng::MAX_BYTES];
    let rep = match req {
        rng::Request::Info => {
            let state = if svc.is_seeded() { rng::State::Ready } else { rng::State::Unseeded };
            rng::Reply::Info(state)
        }
        rng::Request::Bytes { len } => {
            let out = &mut bytes[..len as usize];
            match svc.bytes(d.out_pid, out, now_ms()) {
                Ok(()) => rng::Reply::Bytes { data: out },
                Err(f) => {
                    let code = match f {
                        Fail::Invalid => abi::err::EINVAL,
                        Fail::Again => abi::err::EAGAIN,
                        Fail::Io => abi::err::EIO,
                    };
                    return error(buf, d.out_len as usize, code);
                }
            }
        }
    };
    let n = msg::encode_at(&rep, h.version, h.txn, buf).unwrap_or(0);
    abi::wipe(&mut bytes);
    n
}
