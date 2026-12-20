//! What the kernel knows about a process beyond its memory (#624): where it was loaded from, its effective
//! capabilities and quotas, its generation-qualified pid, and the IPC out-words it is told about a message. Pure
//! logic; the kernel keeps a `Grant` in each PCB and the generations in its per-hart table.
//!
//! Capabilities and quotas come only from `manifest::effective_caps`/`effective_limits` and their spawn twins, never
//! from raw manifest fields. Every image today is built into the kernel image and carries no manifest (#634 decides
//! its container): it is a system image by its load origin (decision 8), but gets no capability and the SD quotas
//! until it has a manifest that asks for more (`Grant::builtin`): fail closed.
use lichen_abi::kobj::{self, recv, IpcDesc, PID_NONE};
use lichen_abi::manifest::{self, cap, Limits, Manifest, Origin, SD_LIMITS};
use lichen_abi::{err, Errno, ABI_VERSION};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub origin: Origin,
    /// Effective `cap::*`: what IPC_RECV attests as `out_caps`.
    pub caps: u32,
    pub limits: Limits,
    /// The services it may SVC_CONNECT (bit n = `svc::id` n, deny by default, #625): its manifest's, cut to its
    /// parent's for a spawned child.
    pub services: u32,
}

impl Grant {
    /// A process loaded from `origin` with manifest `m`.
    pub const fn of(m: &Manifest, origin: Origin) -> Grant {
        Grant {
            origin,
            caps: manifest::effective_caps(m.caps, origin),
            limits: manifest::effective_limits(m, origin),
            services: manifest::effective_services(m.services, origin),
        }
    }

    /// This grant with exactly `services` (a kernel stage that starts a test app with a service, #625), cut to the origin's ceiling like every other
    /// route to a mask (#753, rev-753b L1).
    pub const fn with_services(self, services: u32) -> Grant {
        Grant { services: manifest::effective_services(services, self.origin), ..self }
    }

    /// An image built into the kernel image, without a manifest: the flash origin, no capability, the SD quotas.
    pub const fn builtin() -> Grant {
        let m = Manifest {
            abi: ABI_VERSION,
            caps: 0,
            services: 0,
            heap_max: SD_LIMITS.heap_max,
            shm_max: SD_LIMITS.shm_max,
            handles: SD_LIMITS.handles,
            cpu_permille: SD_LIMITS.cpu_permille,
            name: "?",
            version: "",
        };
        Grant::of(&m, Origin::System)
    }

    /// The grant of a child this process spawns (proc SPAWN): EPERM without `cap::SPAWN` or for an SD parent asking
    /// for a system image; otherwise the child's own effective caps and quotas, cut to this process's.
    pub const fn spawn(&self, child: &Manifest, child_origin: Origin) -> Result<Grant, Errno> {
        if self.caps & cap::SPAWN == 0 {
            return Err(err::EPERM);
        }
        if let Err(e) = manifest::may_spawn(self.origin, child_origin) {
            return Err(e);
        }
        Ok(Grant {
            origin: child_origin,
            caps: manifest::spawn_caps(self.caps, child.caps, child_origin),
            limits: manifest::spawn_limits(self.limits, child, child_origin),
            services: manifest::effective_services(child.services, child_origin) & self.services,
        })
    }
}

/// Each place's generation (#624 decision 6): bumped every time a process starts there, so a pid
/// (`kobj::pid(generation, place)`) names one process for the life of the boot. Never reset with a stage.
///
/// A hart's table is one of several (both harts host U processes in check builds), so its places are numbered from
/// `base` in the pid: hart h's place i is base + i with base = h * N, and no two live processes share a pid
/// (rev-624d L1).
#[derive(Clone, Copy, Debug)]
pub struct Pids<const N: usize> {
    base: u8,
    gen_no: [u32; N],
}

impl<const N: usize> Pids<N> {
    /// The table whose place 0 is pid place `base`; None when its places do not fit a pid's 8 bits.
    pub const fn at(base: usize) -> Option<Self> {
        if base + N > 256 {
            return None;
        }
        Some(Self { base: base as u8, gen_no: [0; N] })
    }
    /// Hart `hart`'s table: places hart * N onwards.
    pub const fn of_hart(hart: usize) -> Option<Self> {
        Self::at(hart * N)
    }
    /// A process starts at `place`: its pid (PID_NONE for a place past the table).
    pub fn start(&mut self, place: usize) -> u32 {
        let Some(g) = self.gen_no.get_mut(place) else { return PID_NONE };
        *g = kobj::next_generation(*g);
        self.pid(place)
    }
    /// The pid of the process that started last at `place`; PID_NONE before the first.
    pub fn pid(&self, place: usize) -> u32 {
        match self.gen_no.get(place) {
            // base + place < 256 (`at`)
            Some(&g) => kobj::pid(g, self.base + place as u8).unwrap_or(PID_NONE),
            None => PID_NONE,
        }
    }
}

/// What IPC_RECV (or IPC_CALL's reply) tells a process. The kernel always writes all seven out-words (rev-624b L3),
/// so a stale value from an earlier call never survives in the app's descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// A SEND (reply token 0) or a CALL (its token): the sender's connection, pid and kernel-attested caps.
    Message { len: u32, handle: u32, badge: u32, pid: u32, reply: u32, caps: u32 },
    /// The process behind connection `badge` ended: no message, no caps.
    PeerClosed { badge: u32, pid: u32 },
    /// The answer to the caller's own IPC_CALL: no caps (the caller asked; the server's caps are not its business).
    Reply { len: u32, handle: u32, pid: u32 },
}

impl Received {
    /// The seven out-words as they are copied out at `IpcDesc::IN_SIZE`.
    pub fn out(self) -> [u8; IpcDesc::OUT_SIZE] {
        let d = match self {
            Received::Message { len, handle, badge, pid, reply, caps } => IpcDesc {
                out_len: len,
                out_handle: handle,
                out_badge: badge,
                out_pid: pid,
                out_reply: reply,
                out_caps: caps,
                ..IpcDesc::default()
            },
            Received::PeerClosed { badge, pid } => {
                IpcDesc { out_badge: badge, out_pid: pid, out_flags: recv::PEER_CLOSED, ..IpcDesc::default() }
            }
            Received::Reply { len, handle, pid } => {
                IpcDesc { out_len: len, out_handle: handle, out_pid: pid, ..IpcDesc::default() }
            }
        };
        let mut b = [0u8; IpcDesc::OUT_SIZE];
        // all u32 words, no flag field checked: encoding a fixed-size buffer of 28 bytes cannot fail
        let _ = d.encode_out(&mut b);
        b
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use lichen_abi::kobj::pid;
    use lichen_abi::manifest::HANDLES_MAX;
    use lichen_abi::svc::id;

    fn m(caps: u32, handles: u16) -> Manifest<'static> {
        Manifest {
            abi: ABI_VERSION,
            caps,
            services: 0,
            heap_max: 4 << 20,
            shm_max: 1 << 20,
            handles,
            cpu_permille: 1000,
            name: "x",
            version: "",
        }
    }

    #[test]
    fn a_builtin_image_without_a_manifest_fails_closed() {
        let g = Grant::builtin();
        assert_eq!((g.origin, g.caps, g.limits), (Origin::System, 0, SD_LIMITS));
        assert_eq!(g.limits.handles, 16);
    }

    #[test]
    fn grants_come_from_the_manifest_functions() {
        let sys = Grant::of(&m(cap::ALL, HANDLES_MAX), Origin::System);
        assert_eq!((sys.caps, sys.limits.handles), (cap::ALL, 32));
        let sd = Grant::of(&m(cap::ALL, HANDLES_MAX), Origin::Sd);
        assert_eq!(sd.caps, cap::SD_CEILING);
        // the heap is a grant up to the kernel cap (#750, O5), the rest is cut to SD_LIMITS
        assert_eq!(sd.limits, Limits { heap_max: 4 << 20, ..m(0, 32).limits().min(SD_LIMITS) });
        // spawn: never more than the parent, never a system image from SD, never without SPAWN
        let child = sd.spawn(&m(cap::ALL, HANDLES_MAX), Origin::Sd).unwrap();
        assert_eq!(child.caps & !sd.caps, 0);
        assert_eq!(child.limits, child.limits.min(sd.limits));
        assert_eq!(sd.spawn(&m(0, 1), Origin::System), Err(err::EPERM));
        assert_eq!(Grant::builtin().spawn(&m(0, 1), Origin::Sd), Err(err::EPERM));
        assert_eq!(sys.spawn(&m(cap::POWER, 8), Origin::System).unwrap().caps, cap::POWER);
    }

    /// #782 L5: the bench-only service id (`id::TEST`, rogue-svc) is in no grant: not builtin, not from any manifest,
    /// system or SD, not through spawn or `with_services`; only the kernel's table binds it.
    #[test]
    fn no_grant_carries_the_bench_service_bit() {
        let bit = 1u32 << id::TEST;
        let all = Manifest { services: u32::MAX, ..m(0, 8) };
        assert_eq!(Grant::builtin().services & bit, 0);
        assert_eq!(Grant::builtin().with_services(u32::MAX).services & bit, 0);
        for origin in [Origin::System, Origin::Sd] {
            let g = Grant::of(&all, origin);
            assert_eq!(g.services & bit, 0);
            assert_eq!(g.with_services(u32::MAX).services & bit, 0);
            let parent = Grant::of(&Manifest { caps: cap::ALL, ..all }, Origin::System);
            assert_eq!(parent.spawn(&all, origin).unwrap().services & bit, 0);
        }
    }

    /// #753 L3: the services mask gets the origin's cut like the capabilities (an SD image never reaches ECHO).
    #[test]
    fn the_services_mask_is_cut_per_origin() {
        let echo = 1 << id::FS | 1 << id::ECHO;
        let all = Manifest { services: echo, ..m(0, 8) };
        assert_eq!(Grant::of(&all, Origin::System).services, echo);
        assert_eq!(Grant::of(&all, Origin::Sd).services, 1 << id::FS);
        let parent = Grant { caps: cap::SPAWN, ..Grant::of(&all, Origin::System) };
        assert_eq!(parent.spawn(&all, Origin::Sd).unwrap().services, 1 << id::FS);
        assert_eq!(parent.spawn(&all, Origin::System).unwrap().services, echo);
        assert_eq!(Grant::of(&all, Origin::Sd).with_services(echo).services, 1 << id::FS);
        assert_eq!(Grant::builtin().with_services(echo).services, echo);
    }

    #[test]
    fn a_reused_place_is_a_new_pid() {
        let mut p: Pids<10> = Pids::at(0).unwrap();
        assert_eq!(p.pid(3), PID_NONE);
        let a = p.start(3);
        assert_eq!(a, pid(1, 3).unwrap());
        let b = p.start(3);
        assert_ne!(a, b);
        assert_eq!(b, pid(2, 3).unwrap());
        assert_eq!(p.pid(3), b);
        assert_eq!(p.start(10), PID_NONE);
        assert_eq!(p.pid(10), PID_NONE);
        assert_ne!(p.start(0), PID_NONE, "place 0 still has a non-zero pid");
    }

    /// rev-624d L1: both harts host processes, so the same place on two harts is two pids.
    #[test]
    fn pids_of_two_harts_never_collide() {
        let (mut h0, mut h1) = (Pids::<10>::of_hart(0).unwrap(), Pids::<10>::of_hart(1).unwrap());
        let mut seen = std::vec::Vec::new();
        for i in 0..10 {
            seen.push(h0.start(i));
            seen.push(h1.start(i));
        }
        assert_eq!(lichen_abi::kobj::pid_place(h1.pid(3)), 13);
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 20);
        assert!(Pids::<10>::at(246).is_some());
        assert!(Pids::<10>::at(247).is_none(), "place 256 would not fit");
        assert!(Pids::<200>::of_hart(1).is_none());
    }

    fn words(b: [u8; IpcDesc::OUT_SIZE]) -> [u32; 7] {
        core::array::from_fn(|i| u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap()))
    }

    /// rev-624b L3: all seven words, out_caps only on a message.
    #[test]
    fn the_out_words() {
        let msg = Received::Message { len: 9, handle: 0x105, badge: 4, pid: 0x203, reply: 7, caps: cap::NET };
        assert_eq!(words(msg.out()), [9, 0x105, 4, 0x203, 7, 0, cap::NET]);
        let closed = Received::PeerClosed { badge: 4, pid: 0x203 };
        assert_eq!(words(closed.out()), [0, 0, 4, 0x203, 0, recv::PEER_CLOSED, 0]);
        let reply = Received::Reply { len: 3, handle: 0, pid: 0x101 };
        assert_eq!(words(reply.out()), [3, 0, 0, 0x101, 0, 0, 0]);
        // and what the app decodes from them
        let mut full = [0xAAu8; IpcDesc::SIZE];
        full[IpcDesc::IN_SIZE..].copy_from_slice(&closed.out());
        let mut d = IpcDesc::default();
        d.decode_out(&full);
        assert_eq!((d.out_flags, d.out_caps, d.out_len), (recv::PEER_CLOSED, 0, 0));
    }
}
