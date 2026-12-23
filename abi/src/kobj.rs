//! Structs the syscalls copy in and out of app memory (#624), as fixed little-endian layouts. Pointers are u32: the
//! ABI is RV32's. The kernel never reads these through a Rust reference into U memory: it checks the range against
//! the caller's regions (copy-in: readable app memory; copy-out: writable app data, never text), copies the bytes
//! into a kernel buffer, then decodes (copy-in), or encodes into a kernel buffer and copies that out (copy-out).
//!
//! Copy-out (PROC_INFO, MEMINFO) takes (ptr, len): the kernel writes min(len, SIZE) bytes and returns SIZE, so an
//! app built against a shorter, older struct still works and a newer one learns how much was filled in. Reserved
//! copy-out fields are written as zero and ignored on read, so a later kernel may define them in place (review L5).
//! Copy-in stays strict: the kernel refuses what it does not understand.
use crate::msg::MSG_MAX;
use crate::rights;
use crate::wire::{Reader, WireError, WireResult, Writer};

fn exact(b: &[u8], size: usize) -> WireResult<Reader<'_>> {
    match b.len() {
        n if n < size => Err(WireError::Short),
        n if n > size => Err(WireError::Trailing),
        _ => Ok(Reader::new(b)),
    }
}

/// A process id as IPC and PROC_INFO report it: generation << 8 | place. The place (the process slot) is reused; the
/// generation counts its reuses, so a pid names one process for the life of the boot (#624 decision 6).
///
/// Generations run 1..=`GENERATION_MAX` (24 bits), so a pid is never 0: pid 0 (`PID_NONE`) means "none" or "the
/// kernel" in every layout. `next_generation` wraps from GENERATION_MAX back to 1; a pid can then repeat only after
/// 2^24 - 1 reuses of one place within a boot (review L7), far beyond a badge's day.
pub const PID_NONE: u32 = 0;
pub const GENERATION_MAX: u32 = (1 << 24) - 1;
/// None for generation 0 or one over GENERATION_MAX: neither is a pid.
pub const fn pid(generation: u32, place: u8) -> Option<u32> {
    if generation == 0 || generation > GENERATION_MAX {
        return None;
    }
    Some(generation << 8 | place as u32)
}
/// The generation a place gets at its next use.
pub const fn next_generation(generation: u32) -> u32 {
    if generation >= GENERATION_MAX {
        1
    } else {
        generation + 1
    }
}
pub const fn pid_place(pid: u32) -> u8 {
    pid as u8
}
pub const fn pid_generation(pid: u32) -> u32 {
    pid >> 8
}

/// `IpcDesc::out_flags` bits; an app ignores bits it does not know.
pub mod recv {
    /// Not a message but a kernel event: the process behind connection `out_badge` (pid `out_pid`) ended. The
    /// connection is closed and its badge is never used again; out_len and out_handle are 0. Servers drop the
    /// client's state on it (files, surfaces, focus).
    pub const PEER_CLOSED: u32 = 1 << 0;
    /// #625 (owner decision (A)): some PEER_CLOSED notices of this endpoint were lost (more peers than it tracks,
    /// `PEER_RING` = 8): resync the client state (HANDLE_INFO, a fresh round of requests). Sticky until read; it rides
    /// on the next notice, or comes alone (out_badge and out_pid 0) when none is pending. Only for an endpoint that a
    /// process serves itself: a service hears of every connection to it (#967).
    pub const PEER_LOST: u32 = 1 << 1;
    /// #634 (ADR-001 5.1): the sender's grant has `Origin::System`, kernel-attested like `out_caps` and never taken from
    /// the sender. A server (fs) gives whole-card access only to such a connection; an SD app never has it, whatever
    /// name or manifest it copies. Only on a message (SEND or CALL), never on a notice.
    pub const SYSTEM: u32 = 1 << 2;
}

/// The IPC descriptor every IPC_* call takes (a pointer to it in a1, IPC_REPLY's a0). 56 bytes.
///
/// | off | field         | dir | meaning                                                                       |
/// |-----|---------------|-----|-------------------------------------------------------------------------------|
/// | 0   | send_ptr      | in  | message to send (SEND, CALL, REPLY)                                           |
/// | 4   | send_len      | in  | its length, at most MSG_MAX                                                   |
/// | 8   | recv_ptr      | in  | buffer for the received message (RECV, CALL)                                  |
/// | 12  | recv_cap      | in  | its size; a longer message: E2BIG, out_len = the size needed, message queued  |
/// | 16  | send_handle   | in  | handle moved to the receiver, 0 for none; needs TRANSFER                      |
/// | 20  | send_rights   | in  | rights the receiver gets: a subset of the sender's (`rights::derive`)         |
/// | 24  | reply         | in  | IPC_REPLY: the token from IPC_RECV; else 0                                    |
/// | 28  | out_len       | out | length of the received message; on E2BIG the length the buffer must have      |
/// | 32  | out_handle    | out | handle received with it, 0 for none                                           |
/// | 36  | out_badge     | out | the sending connection's id: kernel-assigned, never reused during a boot      |
/// | 40  | out_pid       | out | the sender's pid, generation-qualified (`pid`)                                |
/// | 44  | out_reply     | out | IPC_RECV of a CALL: the token to IPC_REPLY with; 0 for a plain SEND           |
/// | 48  | out_flags     | out | `recv::*`                                                                     |
/// | 52  | out_caps      | out | the sender's effective `cap::*`, kernel-attested, never taken from the sender |
///
/// The kernel decodes only the in-words (0..28) and writes only the out-words (28..56) back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IpcDesc {
    pub send_ptr: u32,
    pub send_len: u32,
    pub recv_ptr: u32,
    pub recv_cap: u32,
    pub send_handle: u32,
    pub send_rights: u32,
    pub reply: u32,
    pub out_len: u32,
    pub out_handle: u32,
    pub out_badge: u32,
    pub out_pid: u32,
    pub out_reply: u32,
    pub out_flags: u32,
    pub out_caps: u32,
}

impl IpcDesc {
    pub const SIZE: usize = 56;
    pub const IN_SIZE: usize = 28;
    pub const OUT_SIZE: usize = Self::SIZE - Self::IN_SIZE;

    /// Copy-in: decodes and checks the in-words of a whole descriptor; the out-words are ignored (left 0).
    pub fn decode_in(b: &[u8]) -> WireResult<Self> {
        let mut r = exact(b, Self::SIZE)?;
        let d = IpcDesc {
            send_ptr: r.u32()?,
            send_len: r.u32()?,
            recv_ptr: r.u32()?,
            recv_cap: r.u32()?,
            send_handle: r.u32()?,
            send_rights: r.flags(rights::ALL)?,
            reply: r.u32()?,
            ..Default::default()
        };
        if d.send_len as usize > MSG_MAX {
            return Err(WireError::TooLong);
        }
        if d.send_handle == 0 && d.send_rights != 0 {
            return Err(WireError::BadValue);
        }
        Ok(d)
    }
    fn out_words(&self) -> [u32; 7] {
        [self.out_len, self.out_handle, self.out_badge, self.out_pid, self.out_reply, self.out_flags, self.out_caps]
    }
    /// The app side: all of it.
    pub fn encode(&self, b: &mut [u8; Self::SIZE]) -> WireResult<()> {
        let mut w = Writer::new(b);
        for v in [self.send_ptr, self.send_len, self.recv_ptr, self.recv_cap, self.send_handle] {
            w.u32(v)?;
        }
        w.flags(self.send_rights, rights::ALL)?;
        w.u32(self.reply)?;
        self.out_words().iter().try_for_each(|&v| w.u32(v))
    }
    /// The kernel side of copy-out: the out-words, written at offset IN_SIZE.
    pub fn encode_out(&self, b: &mut [u8; Self::OUT_SIZE]) -> WireResult<()> {
        let mut w = Writer::new(b);
        self.out_words().iter().try_for_each(|&v| w.u32(v))
    }
    /// The app side: reads the out-words after the call.
    pub fn decode_out(&mut self, b: &[u8; Self::SIZE]) {
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        (self.out_len, self.out_handle, self.out_badge) = (w(28), w(32), w(36));
        (self.out_pid, self.out_reply, self.out_flags, self.out_caps) = (w(40), w(44), w(48), w(52));
    }
}

/// PROC_INFO's copy-out. 48 bytes: pid u32, parent u32, abi u32, core u8, three reserved bytes, name 32 bytes (UTF-8,
/// NUL-padded, no NUL inside; as long as `svc::proc::NAME_MAX`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcInfo {
    /// Generation-qualified (`pid`).
    pub pid: u32,
    /// 0 for a process the kernel started.
    pub parent: u32,
    /// The ABI version from the process's image header.
    pub abi: u32,
    /// The hart it runs on.
    pub core: u8,
    pub name: [u8; 32],
}

impl ProcInfo {
    pub const SIZE: usize = 48;
    pub const NAME_LEN: usize = 32;

    /// `name` into the fixed field; None if it is longer than NAME_LEN bytes or holds a NUL.
    pub fn name_field(name: &str) -> Option<[u8; 32]> {
        let b = name.as_bytes();
        if b.len() > Self::NAME_LEN || b.contains(&0) {
            return None;
        }
        let mut f = [0u8; 32];
        f[..b.len()].copy_from_slice(b);
        Some(f)
    }
    pub fn name(&self) -> Option<&str> {
        let n = self.name.iter().position(|&c| c == 0).unwrap_or(Self::NAME_LEN);
        if self.name[n..].iter().any(|&c| c != 0) {
            return None;
        }
        core::str::from_utf8(&self.name[..n]).ok()
    }
    pub fn encode(&self, b: &mut [u8; Self::SIZE]) -> WireResult<()> {
        if self.name().is_none() {
            return Err(WireError::BadUtf8);
        }
        let mut w = Writer::new(b);
        w.u32(self.pid)?;
        w.u32(self.parent)?;
        w.u32(self.abi)?;
        w.u8(self.core)?;
        w.raw(&[0; 3])?;
        w.raw(&self.name)
    }
    /// The app side; the reserved bytes are ignored.
    pub fn decode(b: &[u8]) -> WireResult<Self> {
        let mut r = exact(b, Self::SIZE)?;
        let (pid, parent, abi, core) = (r.u32()?, r.u32()?, r.u32()?, r.u8()?);
        r.raw(3)?;
        let mut name = [0u8; 32];
        name.copy_from_slice(r.raw(Self::NAME_LEN)?);
        let p = ProcInfo { pid, parent, abi, core, name };
        p.name().ok_or(WireError::BadUtf8)?;
        Ok(p)
    }
}

/// MEMINFO's copy-out: eight u32, 32 bytes (the last reserved). Addresses are the process's own (U) addresses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemInfo {
    pub heap_start: u32,
    /// The current break (SBRK(0)).
    pub brk: u32,
    /// The highest break SBRK allows (the stack reserve below the data region's top).
    pub heap_limit: u32,
    pub stack_reserve: u32,
    /// Shared memory this process has mapped, bytes.
    pub shm_mapped: u32,
    /// Shared memory it may still create, bytes.
    pub shm_quota: u32,
    /// Free PSRAM app memory in the whole system, bytes.
    pub psram_free: u32,
}

impl MemInfo {
    pub const SIZE: usize = 32;
    fn words(&self) -> [u32; 8] {
        let s = self;
        [s.heap_start, s.brk, s.heap_limit, s.stack_reserve, s.shm_mapped, s.shm_quota, s.psram_free, 0]
    }
    pub fn encode(&self, b: &mut [u8; Self::SIZE]) -> WireResult<()> {
        let mut w = Writer::new(b);
        self.words().iter().try_for_each(|&v| w.u32(v))
    }
    /// The app side; the reserved word is ignored.
    pub fn decode(b: &[u8]) -> WireResult<Self> {
        let mut r = exact(b, Self::SIZE)?;
        let mut v = [0u32; 8];
        for x in v.iter_mut() {
            *x = r.u32()?;
        }
        Ok(MemInfo {
            heap_start: v[0],
            brk: v[1],
            heap_limit: v[2],
            stack_reserve: v[3],
            shm_mapped: v[4],
            shm_quota: v[5],
            psram_free: v[6],
        })
    }
}

/// The copy-out length rule: how many bytes the kernel writes for a struct of `size` into a buffer of `len`.
pub const fn copy_out_len(len: usize, size: usize) -> usize {
    if len < size {
        len
    } else {
        size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn desc() -> IpcDesc {
        IpcDesc {
            send_ptr: 0x4800_0000,
            send_len: 20,
            recv_ptr: 0x4800_0100,
            recv_cap: 256,
            send_handle: 0x0102,
            send_rights: rights::READ | rights::MAP,
            reply: 0,
            ..Default::default()
        }
    }
    fn proc_info() -> ProcInfo {
        ProcInfo { pid: pid(3, 1).unwrap(), parent: 0, abi: 1, core: 1, name: ProcInfo::name_field("worker0").unwrap() }
    }
    fn mem_info() -> MemInfo {
        MemInfo {
            heap_start: 1,
            brk: 2,
            heap_limit: 3,
            stack_reserve: 4096,
            shm_mapped: 5,
            shm_quota: 6,
            psram_free: 7,
        }
    }

    #[test]
    fn ipc_desc_round_trip_and_layout() {
        let mut d = desc();
        let mut b = [0u8; IpcDesc::SIZE];
        d.encode(&mut b).unwrap();
        assert_eq!(&b[..4], &[0, 0, 0, 0x48]);
        assert_eq!(b[20], (rights::READ | rights::MAP) as u8);
        assert_eq!(IpcDesc::decode_in(&b), Ok(d));
        (d.out_len, d.out_handle, d.out_badge, d.out_pid, d.out_reply, d.out_flags, d.out_caps) =
            (9, 0x0203, 5, pid(2, 4).unwrap(), 77, recv::PEER_CLOSED, 0xA5);
        let mut out = [0u8; IpcDesc::OUT_SIZE];
        d.encode_out(&mut out).unwrap();
        b[IpcDesc::IN_SIZE..].copy_from_slice(&out);
        assert_eq!(&b[40..44], &[4, 2, 0, 0]);
        assert_eq!(b[52], 0xA5);
        assert_eq!(b.len(), 56);
        let mut app = desc();
        app.decode_out(&b);
        assert_eq!(app, d);
    }

    #[test]
    fn ipc_desc_rejects() {
        let mut b = [0u8; IpcDesc::SIZE];
        IpcDesc { send_len: MSG_MAX as u32 + 1, ..desc() }.encode(&mut b).unwrap();
        assert_eq!(IpcDesc::decode_in(&b), Err(WireError::TooLong));
        IpcDesc { send_handle: 0, ..desc() }.encode(&mut b).unwrap();
        assert_eq!(IpcDesc::decode_in(&b), Err(WireError::BadValue));
        desc().encode(&mut b).unwrap();
        b[22] = 0x10; // a right this ABI does not define
        assert_eq!(IpcDesc::decode_in(&b), Err(WireError::BadValue));
        assert_eq!(IpcDesc::decode_in(&b[..IpcDesc::SIZE - 1]), Err(WireError::Short));
        assert_eq!(IpcDesc::decode_in(&[0; IpcDesc::SIZE + 1]), Err(WireError::Trailing));
    }

    #[test]
    fn pids() {
        assert_eq!(pid(3, 1), Some(0x301));
        assert_eq!((pid_generation(0x301), pid_place(0x301)), (3, 1));
        assert_ne!(pid(1, 1), pid(2, 1), "a reused place is another pid");
        // generation 0 never exists, so no pid is PID_NONE, place 0 included
        assert_eq!(pid(0, 0), None);
        assert_eq!(pid(1, 0), Some(0x100));
        assert_eq!(pid(GENERATION_MAX + 1, 0), None);
        assert_eq!(pid(GENERATION_MAX, 255), Some(u32::MAX));
        assert_eq!(next_generation(1), 2);
        assert_eq!(next_generation(GENERATION_MAX), 1, "the wrap skips 0");
    }

    #[test]
    fn proc_info_layout() {
        let p = proc_info();
        let mut b = [0u8; ProcInfo::SIZE];
        p.encode(&mut b).unwrap();
        assert_eq!(ProcInfo::decode(&b), Ok(p));
        assert_eq!(p.name(), Some("worker0"));
        let long = "a-name-of-exactly-thirty-two-byt";
        assert_eq!(long.len(), crate::svc::proc::NAME_MAX);
        assert!(ProcInfo::name_field(long).is_some(), "every spawnable name fits");
        assert_eq!(ProcInfo::name_field("a-name-of-exactly-thirty-two-bytx"), None);
        assert_eq!(ProcInfo::name_field("a\0b"), None);
        let mut res = b;
        res[13] = 1; // reserved: a later kernel may fill it, an older app ignores it
        assert_eq!(ProcInfo::decode(&res), Ok(p));
        let mut gap = b;
        gap[47] = b'x'; // a byte after the NUL padding started
        assert_eq!(ProcInfo::decode(&gap), Err(WireError::BadUtf8));
    }

    #[test]
    fn mem_info_layout() {
        let m = mem_info();
        let mut b = [0u8; MemInfo::SIZE];
        m.encode(&mut b).unwrap();
        assert_eq!(&b[28..], &[0; 4]);
        assert_eq!(MemInfo::decode(&b), Ok(m));
        b[28] = 1;
        assert_eq!(MemInfo::decode(&b), Ok(m), "the reserved word is ignored on read");
    }

    #[test]
    fn copy_out_rule() {
        assert_eq!(copy_out_len(0, 32), 0);
        assert_eq!(copy_out_len(16, 32), 16);
        assert_eq!(copy_out_len(64, 32), 32);
    }

    /// Re-encoding what decoded: the same bytes outside the reserved ones.
    fn check(which: usize, b: &[u8]) -> bool {
        match which {
            0 => IpcDesc::decode_in(b).is_ok_and(|x| {
                let mut e = [0u8; IpcDesc::SIZE];
                x.encode(&mut e).is_ok() && e[..IpcDesc::IN_SIZE] == b[..IpcDesc::IN_SIZE]
            }),
            1 => ProcInfo::decode(b).is_ok_and(|x| {
                let mut e = [0u8; ProcInfo::SIZE];
                x.encode(&mut e).is_ok() && e[..13] == b[..13] && e[16..] == b[16..]
            }),
            _ => MemInfo::decode(b).is_ok_and(|x| {
                let mut e = [0u8; MemInfo::SIZE];
                x.encode(&mut e).is_ok() && e[..28] == b[..28]
            }),
        }
    }
    fn decodes(which: usize, b: &[u8]) -> bool {
        match which {
            0 => IpcDesc::decode_in(b).is_ok(),
            1 => ProcInfo::decode(b).is_ok(),
            _ => MemInfo::decode(b).is_ok(),
        }
    }
    fn base(which: usize) -> ([u8; IpcDesc::SIZE], usize) {
        let mut x = [0u8; IpcDesc::SIZE];
        match which {
            0 => desc().encode(&mut x).unwrap(),
            1 => proc_info().encode((&mut x[..ProcInfo::SIZE]).try_into().unwrap()).unwrap(),
            _ => mem_info().encode((&mut x[..MemInfo::SIZE]).try_into().unwrap()).unwrap(),
        }
        (x, [IpcDesc::SIZE, ProcInfo::SIZE, MemInfo::SIZE][which])
    }

    /// Every single-bit flip of a valid encoding: no panic, canonical where it decodes, and the flips must reach
    /// successful decodes (or the canonical half proves nothing).
    #[test]
    fn bit_flips_are_canonical() {
        for which in 0..3 {
            let (b, n) = base(which);
            let mut hits = 0;
            for bit in 0..n * 8 {
                let mut x = b;
                x[bit / 8] ^= 1 << (bit % 8);
                assert_eq!(check(which, &x[..n]), decodes(which, &x[..n]), "kind {which} bit {bit}");
                hits += decodes(which, &x[..n]) as usize;
            }
            assert!(hits > n * 2, "kind {which}: {hits} decodes");
        }
    }

    proptest! {
        /// Random overwrites and lengths of a valid encoding: no panic, canonical where it decodes.
        #[test]
        fn mutations_are_canonical(which in 0usize..3, edits in prop::collection::vec((0usize..64, any::<u8>()), 1..6),
                                   cut in prop::option::weighted(0.2, 0usize..IpcDesc::SIZE + 4)) {
            let (b, n) = base(which);
            let mut x = [0u8; IpcDesc::SIZE + 4];
            x[..IpcDesc::SIZE].copy_from_slice(&b);
            for (i, v) in edits {
                x[i % n] = v;
            }
            let len = cut.unwrap_or(n);
            prop_assert_eq!(check(which, &x[..len]), decodes(which, &x[..len]));
        }
    }
}
