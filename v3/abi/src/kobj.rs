//! Structs the syscalls copy in and out of app memory (#624), as fixed little-endian layouts. Pointers are u32: the
//! ABI is RV32's. The kernel never reads these through a Rust reference into U memory: it checks the range against
//! the caller's regions, copies the bytes into a kernel buffer, then decodes (copy-in), or encodes into a kernel
//! buffer and copies that out (copy-out).
//!
//! Copy-out (PROC_INFO, MEMINFO) takes (ptr, len): the kernel writes min(len, SIZE) bytes and returns SIZE, so an
//! app built against a shorter, older struct still works and a newer one learns how much was filled in.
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

/// The IPC descriptor every IPC_* call takes (a pointer to it in a1, IPC_REPLY's a0). 44 bytes.
///
/// | off | field         | dir | meaning                                                                     |
/// |-----|---------------|-----|-----------------------------------------------------------------------------|
/// | 0   | send_ptr      | in  | message to send (SEND, CALL, REPLY)                                         |
/// | 4   | send_len      | in  | its length, at most MSG_MAX                                                 |
/// | 8   | recv_ptr      | in  | buffer for the received message (RECV, CALL)                                |
/// | 12  | recv_cap      | in  | its size; a longer message fails with E2BIG and stays queued                |
/// | 16  | send_handle   | in  | handle moved to the receiver, 0 for none; needs TRANSFER                    |
/// | 20  | send_rights   | in  | rights the receiver gets: a subset of the sender's (`rights::derive`)       |
/// | 24  | reply         | in  | IPC_REPLY: the token from IPC_RECV; else 0                                  |
/// | 28  | out_len       | out | length of the received message                                              |
/// | 32  | out_handle    | out | handle received with it, 0 for none                                         |
/// | 36  | out_badge     | out | the kernel's id for the sending connection (servers key client state on it) |
/// | 40  | out_reply     | out | IPC_RECV of a CALL: the token to IPC_REPLY with; 0 for a plain SEND         |
///
/// The kernel decodes only the in-words (0..28) and writes only the out-words (28..44) back.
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
    pub out_reply: u32,
}

impl IpcDesc {
    pub const SIZE: usize = 44;
    pub const IN_SIZE: usize = 28;

    /// Copy-in: decodes and checks the in-words of a whole 44-byte descriptor; the out-words are ignored (left 0).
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
    /// The app side: all 44 bytes.
    pub fn encode(&self, b: &mut [u8; Self::SIZE]) -> WireResult<()> {
        let mut w = Writer::new(b);
        for v in [self.send_ptr, self.send_len, self.recv_ptr, self.recv_cap, self.send_handle] {
            w.u32(v)?;
        }
        w.flags(self.send_rights, rights::ALL)?;
        for v in [self.reply, self.out_len, self.out_handle, self.out_badge, self.out_reply] {
            w.u32(v)?;
        }
        Ok(())
    }
    /// The kernel side of copy-out: the out-words, written at offset IN_SIZE.
    pub fn encode_out(&self, b: &mut [u8; Self::SIZE - Self::IN_SIZE]) -> WireResult<()> {
        let mut w = Writer::new(b);
        for v in [self.out_len, self.out_handle, self.out_badge, self.out_reply] {
            w.u32(v)?;
        }
        Ok(())
    }
    /// The app side: reads the out-words after the call.
    pub fn decode_out(&mut self, b: &[u8; Self::SIZE]) {
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        (self.out_len, self.out_handle, self.out_badge, self.out_reply) = (w(28), w(32), w(36), w(40));
    }
}

/// PROC_INFO's copy-out. 32 bytes: pid u32, parent u32, abi u32, core u8, three zero bytes, name 16 bytes (UTF-8,
/// NUL-padded, no NUL inside).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    /// 0 for a process the kernel started.
    pub parent: u32,
    /// The ABI version from the process's image header.
    pub abi: u32,
    /// The hart it runs on.
    pub core: u8,
    pub name: [u8; 16],
}

impl ProcInfo {
    pub const SIZE: usize = 32;

    /// `name` into the fixed field; None if it is longer than 16 bytes or holds a NUL.
    pub fn name_field(name: &str) -> Option<[u8; 16]> {
        let b = name.as_bytes();
        if b.len() > 16 || b.contains(&0) {
            return None;
        }
        let mut f = [0u8; 16];
        f[..b.len()].copy_from_slice(b);
        Some(f)
    }
    pub fn name(&self) -> Option<&str> {
        let n = self.name.iter().position(|&c| c == 0).unwrap_or(16);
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
    pub fn decode(b: &[u8]) -> WireResult<Self> {
        let mut r = exact(b, Self::SIZE)?;
        let (pid, parent, abi, core) = (r.u32()?, r.u32()?, r.u32()?, r.u8()?);
        if r.raw(3)? != [0; 3] {
            return Err(WireError::BadValue);
        }
        let mut name = [0u8; 16];
        name.copy_from_slice(r.raw(16)?);
        let p = ProcInfo { pid, parent, abi, core, name };
        p.name().ok_or(WireError::BadUtf8)?;
        Ok(p)
    }
}

/// MEMINFO's copy-out: eight u32, 32 bytes. Addresses are the process's own (U) addresses.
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
    pub fn decode(b: &[u8]) -> WireResult<Self> {
        let mut r = exact(b, Self::SIZE)?;
        let mut v = [0u32; 8];
        for x in v.iter_mut() {
            *x = r.u32()?;
        }
        if v[7] != 0 {
            return Err(WireError::BadValue);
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
    use crate::testkit::Rng;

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

    #[test]
    fn ipc_desc_round_trip_and_layout() {
        let mut d = desc();
        let mut b = [0u8; IpcDesc::SIZE];
        d.encode(&mut b).unwrap();
        assert_eq!(&b[..4], &[0, 0, 0, 0x48]);
        assert_eq!(b[20], (rights::READ | rights::MAP) as u8);
        assert_eq!(IpcDesc::decode_in(&b), Ok(d));
        d.out_len = 9;
        d.out_handle = 0x0203;
        d.out_badge = 5;
        d.out_reply = 77;
        let mut out = [0u8; IpcDesc::SIZE - IpcDesc::IN_SIZE];
        d.encode_out(&mut out).unwrap();
        b[IpcDesc::IN_SIZE..].copy_from_slice(&out);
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
        assert_eq!(IpcDesc::decode_in(&b[..43]), Err(WireError::Short));
        assert_eq!(IpcDesc::decode_in(&[0; 45]), Err(WireError::Trailing));
    }

    #[test]
    fn proc_info() {
        let p = ProcInfo { pid: 3, parent: 1, abi: 1, core: 1, name: ProcInfo::name_field("worker0").unwrap() };
        let mut b = [0u8; ProcInfo::SIZE];
        p.encode(&mut b).unwrap();
        assert_eq!(ProcInfo::decode(&b), Ok(p));
        assert_eq!(p.name(), Some("worker0"));
        assert_eq!(ProcInfo::name_field("seventeen-bytes!!"), None);
        assert_eq!(ProcInfo::name_field("a\0b"), None);
        let mut bad = b;
        bad[13] = 1; // reserved
        assert_eq!(ProcInfo::decode(&bad), Err(WireError::BadValue));
        let mut gap = b;
        gap[31] = b'x'; // a byte after the NUL padding started
        assert_eq!(ProcInfo::decode(&gap), Err(WireError::BadUtf8));
    }

    #[test]
    fn mem_info() {
        let m = MemInfo {
            heap_start: 1,
            brk: 2,
            heap_limit: 3,
            stack_reserve: 4096,
            shm_mapped: 5,
            shm_quota: 6,
            psram_free: 7,
        };
        let mut b = [0u8; MemInfo::SIZE];
        m.encode(&mut b).unwrap();
        assert_eq!(MemInfo::decode(&b), Ok(m));
        b[28] = 1;
        assert_eq!(MemInfo::decode(&b), Err(WireError::BadValue));
    }

    /// Mutations of valid encodings (every bit flip, random overwrites) and random lengths: no panic, and whatever
    /// still decodes re-encodes to the same bytes.
    #[test]
    fn fuzz_copy_in_never_panics_and_is_canonical() {
        let mut rng = Rng::new(0x6240);
        let mut d = [0u8; IpcDesc::SIZE];
        desc().encode(&mut d).unwrap();
        let mut p = [0u8; ProcInfo::SIZE];
        ProcInfo { pid: 3, parent: 1, abi: 1, core: 1, name: ProcInfo::name_field("app").unwrap() }
            .encode(&mut p)
            .unwrap();
        let mut m = [0u8; MemInfo::SIZE];
        MemInfo { heap_start: 1, brk: 2, heap_limit: 3, stack_reserve: 4, shm_mapped: 5, shm_quota: 6, psram_free: 7 }
            .encode(&mut m)
            .unwrap();
        let mut hits = [0usize; 3];
        let mut check = |b: &[u8], which: usize| {
            let mut e = [0u8; IpcDesc::SIZE];
            let ok = match which {
                0 => {
                    IpcDesc::decode_in(b).and_then(|x| x.encode(&mut e)).is_ok()
                        && e[..IpcDesc::IN_SIZE] == b[..IpcDesc::IN_SIZE]
                }
                1 => {
                    ProcInfo::decode(b).and_then(|x| x.encode((&mut e[..32]).try_into().unwrap())).is_ok()
                        && e[..32] == *b
                }
                _ => {
                    MemInfo::decode(b).and_then(|x| x.encode((&mut e[..32]).try_into().unwrap())).is_ok()
                        && e[..32] == *b
                }
            };
            let decodes = match which {
                0 => IpcDesc::decode_in(b).is_ok(),
                1 => ProcInfo::decode(b).is_ok(),
                _ => MemInfo::decode(b).is_ok(),
            };
            assert_eq!(ok, decodes, "kind {which}: {b:?} decodes but is not canonical");
            hits[which] += decodes as usize;
        };
        for (which, base) in [&d[..], &p[..], &m[..]].into_iter().enumerate() {
            for bit in 0..base.len() * 8 {
                let mut x = [0u8; IpcDesc::SIZE];
                x[..base.len()].copy_from_slice(base);
                x[bit / 8] ^= 1 << (bit % 8);
                check(&x[..base.len()], which);
            }
            for _ in 0..5000 {
                let mut x = [0u8; IpcDesc::SIZE + 4];
                x[..base.len()].copy_from_slice(base);
                for _ in 0..1 + rng.below(4) {
                    x[rng.below(base.len())] = rng.next() as u8;
                }
                let n = if rng.below(8) == 0 { rng.below(x.len() + 1) } else { base.len() };
                check(&x[..n], which);
            }
        }
        // the mutations must reach successful decodes, or the canonical half proves nothing
        assert!(hits.iter().all(|&h| h > 100), "{hits:?}");
    }

    #[test]
    fn copy_out_rule() {
        assert_eq!(copy_out_len(0, 32), 0);
        assert_eq!(copy_out_len(16, 32), 16);
        assert_eq!(copy_out_len(64, 32), 32);
    }
}
