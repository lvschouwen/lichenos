//! The process lifecycle of PSRAM apps (#659 W2 A). Pure logic: the kernel's `reaper` (core 0) keeps one `Book` and
//! drives it, `sched` (core 1) runs the processes.
//!
//! - **Places:** an app image is linked for one place of the link windows (`link_slot`): text at
//!   `CACHED_BASE + EXEC_LINK.0 + i * LINK_STRIDE`, data at `CACHED_BASE + DATA_LINK.0 + i * LINK_STRIDE`, `LINK_REGION`
//!   each. The image runs there and nowhere else, unless it is an app from the card that can move (`moves`, #756). Place =
//!   process index = palloc owner.
//! - **Groups (#749, #741 O2-O4):** a large app takes 2^k places from an index divisible by 2^k (`link_group`), one
//!   `LINK_REGION << k` block each for text and data at the first place, which owns them. Places 0-7 take single
//!   places only. The block covers only half the group's span (the global guard), so the book holds the rest: no
//!   other start at a place of a live group (`LifeError::Busy`).
//! - **Phases, per place:** `Free` -> `Starting` (core 0 placed, loaded and viewed it, core 1 has not installed it yet)
//!   -> `Running` -> `Reaping` (it ended; core 0 gives its blocks back once no view on core 1 reaches them) -> `Free`.
//!   A start core 1 refused goes to `Reaping` too: its blocks were granted and viewed. A place is reused only after its
//!   reap went through, so an owner id never carries two lives (review-664 F4).
//! - **Accounting:** what ended how, what was reaped, how often a reap had to wait for core 1's acknowledgement, and
//!   the memory counters (`Mem`) a run/kill loop must leave unchanged.
use crate::image::{header_place_len, LoadError, Slot};
use crate::palloc::{Kind, CACHED_BASE, DATA_LINK, EXEC_LINK, LINK_PLACES, LINK_REGION, LINK_STRIDE};
use crate::sched::End;

/// Link places in each window.
pub const PLACES: usize = LINK_PLACES;
// Both windows hold exactly PLACES places: the last one ends inside the window and one more would not fit (#748:
// DATA_LINK ends with its last place, so a window length divided by the stride no longer counts them).
const _: () = assert!(
    PLACES == 16
        && (PLACES - 1) * LINK_STRIDE + LINK_REGION <= EXEC_LINK.1
        && (PLACES - 1) * LINK_STRIDE + LINK_REGION <= DATA_LINK.1
        && PLACES * LINK_STRIDE + LINK_REGION > EXEC_LINK.1
        && PLACES * LINK_STRIDE + LINK_REGION > DATA_LINK.1
);
/// The quota of one process: its text and its data block, `len` bytes each.
pub const fn quota(len: usize) -> usize {
    2 * len
}
/// The quota of a single-place process.
pub const QUOTA: usize = quota(LINK_REGION);
/// The first place a group of more than one place may start at (#741 O4: 0-7 hold core and small apps).
pub const GROUP_FIRST: usize = 8;
/// The largest group, log2 of its places: 8 places, a 512 KiB block each for text and data (#741 O3).
pub const GROUP_MAX_LOG2: u32 = 3;
const _: () = assert!(GROUP_FIRST.is_multiple_of(1 << GROUP_MAX_LOG2) && GROUP_FIRST + (1 << GROUP_MAX_LOG2) <= PLACES);
// lichen-abi's place-len bounds (what lichen-pack checks) are the groups this module takes.
const _: () = assert!(
    lichen_abi::PLACE_LEN_MIN as usize == LINK_REGION
        && lichen_abi::PLACE_LEN_MAX as usize == LINK_REGION << GROUP_MAX_LOG2
);

/// The U addresses an image linked for place `i` uses (v3/build.sh `papp` links with the same numbers; the test
/// `the_link_places_are_the_ones_build_sh_links` pins them).
pub fn link_slot(i: usize) -> Option<Slot> {
    link_group(i, 0).ok()
}

/// The group size (log2 of its places) of an image header's place len (#749): `LINK_REGION << k`, k up to
/// `GROUP_MAX_LOG2`.
pub fn group_log2(len: usize) -> Option<u32> {
    let k = (len / LINK_REGION).checked_ilog2()?;
    (k <= GROUP_MAX_LOG2 && len == LINK_REGION << k).then_some(k)
}

/// Why `group_for` refused an image.
#[derive(PartialEq, Eq, Debug)]
pub enum GroupRefusal {
    /// The blob is shorter than its header.
    Image(LoadError),
    /// The place len is no group, or no group this place takes.
    Life(LifeError),
}

/// The group an image asks for at place `i` (#749): its header's place len (an image older than the word: one place)
/// picks the group, returned as its slot and its size (log2 of its places). The header is only read here; the caller
/// validates all of it against this slot before anything is placed (`image::validate`).
pub fn group_for(i: usize, img: &[u8]) -> Result<(Slot, u32), GroupRefusal> {
    let len = header_place_len(img, LINK_REGION).ok_or(GroupRefusal::Image(LoadError::TooSmall))?;
    let k = group_log2(len).ok_or(GroupRefusal::Life(LifeError::GroupSize))?;
    Ok((link_group(i, k).map_err(GroupRefusal::Life)?, k))
}

/// The slot of the group of `2^k` places starting at place `i` (#749): the first place's addresses, `LINK_REGION << k`
/// bytes each, which covers the first half of the group's span. v3/build.sh `papp name place k` links the same.
pub fn link_group(i: usize, k: u32) -> Result<Slot, LifeError> {
    if i >= PLACES {
        return Err(LifeError::BadPlace);
    }
    if k > GROUP_MAX_LOG2 {
        return Err(LifeError::GroupSize);
    }
    if !i.is_multiple_of(1 << k) {
        return Err(LifeError::GroupAlign);
    }
    if k > 0 && i < GROUP_FIRST {
        return Err(LifeError::GroupPlace);
    }
    Ok(Slot::new(
        CACHED_BASE + EXEC_LINK.0 + i * LINK_STRIDE,
        CACHED_BASE + DATA_LINK.0 + i * LINK_STRIDE,
        LINK_REGION << k,
    ))
}

/// The `alloc_at` requests of single link place `i` (text, then data; what `image::psram_place` gives for `link_slot(i)`,
/// without its checks): the core apps' places (#814), fixed by the validated image table. None past `PLACES`.
pub fn link_blocks(i: usize) -> Option<[(Kind, usize, usize); 2]> {
    (i < PLACES).then(|| {
        [
            (Kind::Exec, EXEC_LINK.0 + i * LINK_STRIDE, LINK_REGION),
            (Kind::Data, DATA_LINK.0 + i * LINK_STRIDE, LINK_REGION),
        ]
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Free,
    Starting,
    Running,
    Reaping,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LifeError {
    /// No such place.
    BadPlace,
    /// The place is not in the phase the step needs (it holds this one).
    Phase(Phase),
    /// An OP_START reply whose sequence number is not the one of this life's request (review-659-2c M1): a late reply
    /// of an earlier life, held back on core 1 while that life ran and ended.
    Stale,
    /// The place is in the group of the process at this place, which is not free (#749).
    Busy(usize),
    /// A place len that is no group: not `LINK_REGION << k` for k up to `GROUP_MAX_LOG2` (#749, #741 O3).
    GroupSize,
    /// A group that does not start at a multiple of its size.
    GroupAlign,
    /// A group of more than one place below `GROUP_FIRST` (#741 O4).
    GroupPlace,
}

/// What a reap attempt did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reap {
    /// The blocks are back (`zeroed`: every zeroing succeeded; a failed one is caught up before the next grant).
    Done { zeroed: bool },
    /// A view on core 1 may still reach them: try again later.
    Wait,
}

/// The counters since boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counters {
    pub started: u32,
    /// Starts core 1 refused (the slot was still lent to a forwarded call).
    pub refused: u32,
    pub exits: u32,
    pub faults: u32,
    pub budgets: u32,
    pub kills: u32,
    pub reaped: u32,
    /// Reap attempts that had to wait for core 1's acknowledgement.
    pub reap_waits: u32,
    /// Reaps whose zeroing failed (those pages stay dirty until the next grant zeroes them).
    pub dirty_reaps: u32,
}
impl Counters {
    /// Every process that ended or was refused has been reaped, and nothing else.
    pub fn ends(&self) -> u32 {
        self.exits + self.faults + self.budgets + self.kills
    }
}

/// Core 0's book of the places.
pub struct Book<const N: usize> {
    phase: [Phase; N],
    kill_sent: [bool; N],
    /// The OP_START request of the place's current start (`sent`); None once its reply was booked. An end that
    /// overtook the reply books the start and keeps it, so that reply is acknowledged when it comes (`started`).
    start_seq: [Option<u32>; N],
    /// This life's reap had to wait once already / reported a failure once already (review-659-2c L4: count and log
    /// once per life, not once per poll).
    waited: [bool; N],
    failed: [bool; N],
    /// The other places of a group that is not free (#749): its first place. Places past `N` have no process slot, so
    /// nothing can start there and they need no entry.
    holder: [Option<u8>; N],
    /// Places of the group starting here (1: a single place).
    span: [u8; N],
    pub counters: Counters,
}

impl<const N: usize> Book<N> {
    /// A group's first place fits `holder`'s u8.
    const PLACES_FIT: () = assert!(N <= 256);

    pub const fn new() -> Self {
        let () = Self::PLACES_FIT;
        Self {
            phase: [Phase::Free; N],
            kill_sent: [false; N],
            start_seq: [None; N],
            waited: [false; N],
            failed: [false; N],
            holder: [None; N],
            span: [1; N],
            counters: Counters {
                started: 0,
                refused: 0,
                exits: 0,
                faults: 0,
                budgets: 0,
                kills: 0,
                reaped: 0,
                reap_waits: 0,
                dirty_reaps: 0,
            },
        }
    }

    pub fn phase(&self, i: usize) -> Option<Phase> {
        self.phase.get(i).copied()
    }

    /// What place `i` is in: as `phase`, and a place of another app's group is in that app's phase. One past the table
    /// is never free.
    pub fn held(&self, i: usize) -> Phase {
        let first = self.holder.get(i).copied().flatten().map_or(i, usize::from);
        self.phase(first).unwrap_or(Phase::Running)
    }

    fn step(&mut self, i: usize, from: Phase, to: Phase) -> Result<(), LifeError> {
        let p = self.phase.get_mut(i).ok_or(LifeError::BadPlace)?;
        if *p != from {
            return Err(LifeError::Phase(*p));
        }
        *p = to;
        Ok(())
    }

    /// Core 0 is about to place, load and view an image at place `i`.
    pub fn begin_start(&mut self, i: usize) -> Result<(), LifeError> {
        self.begin_group(i, 0)
    }

    /// `begin_start` for a group of `2^k` places at place `i` (`link_group` checked the group): every place of it must
    /// be free and in no other group; the others are held until the group's place is free again.
    pub fn begin_group(&mut self, i: usize, k: u32) -> Result<(), LifeError> {
        if k > GROUP_MAX_LOG2 {
            return Err(LifeError::GroupSize);
        }
        match self.phase(i) {
            None => return Err(LifeError::BadPlace),
            Some(Phase::Free) => {}
            Some(p) => return Err(LifeError::Phase(p)),
        }
        let members = i + 1..(i + (1 << k)).min(N);
        for j in core::iter::once(i).chain(members.clone()) {
            if let Some(o) = self.holder[j] {
                return Err(LifeError::Busy(o as usize));
            }
            if j != i && self.phase[j] != Phase::Free {
                return Err(LifeError::Busy(j));
            }
        }
        self.step(i, Phase::Free, Phase::Starting)?;
        // a reply of the last life that never came is stale from here (`started`: another sequence number)
        self.start_seq[i] = None;
        for j in members {
            self.holder[j] = Some(i as u8);
        }
        self.span[i] = 1 << k;
        Ok(())
    }

    /// Place `i` is free again: so are the other places of its group.
    fn release_group(&mut self, i: usize) {
        let end = (i + self.span[i] as usize).min(N);
        for h in &mut self.holder[i + 1..end] {
            *h = None;
        }
        self.span[i] = 1;
    }

    /// The start failed on core 0 before anything was viewed: its blocks (if any) are already back.
    pub fn start_failed(&mut self, i: usize) -> Result<(), LifeError> {
        self.step(i, Phase::Starting, Phase::Free)?;
        self.release_group(i);
        Ok(())
    }

    /// The OP_START for the place's start went out with sequence number `seq`: only its reply is booked (`started`).
    pub fn sent(&mut self, i: usize, seq: u32) -> Result<(), LifeError> {
        match self.phase(i) {
            None => Err(LifeError::BadPlace),
            Some(Phase::Starting) => {
                self.start_seq[i] = Some(seq);
                Ok(())
            }
            Some(p) => Err(LifeError::Phase(p)),
        }
    }

    /// Core 1 replied to OP_START `seq`: installed (`ok`) or refused (its blocks were viewed: they must be reaped). A
    /// reply to any other request is `Stale` and changes nothing. The reply of a start its end overtook (`ended`
    /// booked it already) is acknowledged once, Ok and changing nothing (#750 L3: the caller learns the start went
    /// through; an error made `reaper::on_reply` drop it).
    pub fn started(&mut self, i: usize, ok: bool, seq: u32) -> Result<(), LifeError> {
        match self.phase(i) {
            None => return Err(LifeError::BadPlace),
            Some(Phase::Reaping | Phase::Free) if self.start_seq[i] == Some(seq) => {
                self.start_seq[i] = None;
                return Ok(());
            }
            Some(Phase::Starting) if self.start_seq[i] == Some(seq) => {}
            Some(Phase::Starting) => return Err(LifeError::Stale),
            Some(p) => return Err(LifeError::Phase(p)),
        }
        self.start_seq[i] = None;
        self.begin_life(i, ok)
    }

    /// Before core 1 runs: the start went straight into its table, no request and no reply.
    pub fn started_at_boot(&mut self, i: usize) -> Result<(), LifeError> {
        match self.phase(i) {
            None => Err(LifeError::BadPlace),
            Some(Phase::Starting) if self.start_seq[i].is_none() => self.begin_life(i, true),
            Some(Phase::Starting) => Err(LifeError::Stale),
            Some(p) => Err(LifeError::Phase(p)),
        }
    }

    fn begin_life(&mut self, i: usize, ok: bool) -> Result<(), LifeError> {
        self.step(i, Phase::Starting, if ok { Phase::Running } else { Phase::Reaping })?;
        (self.kill_sent[i], self.waited[i], self.failed[i]) = (false, false, false);
        if ok {
            self.counters.started += 1;
        } else {
            self.counters.refused += 1;
        }
        Ok(())
    }

    /// A kill of a running process: Ok(true) the first time (send OP_KILL), Ok(false) once one was sent.
    pub fn kill(&mut self, i: usize) -> Result<bool, LifeError> {
        match self.phase(i) {
            None => Err(LifeError::BadPlace),
            Some(Phase::Running) => Ok(!core::mem::replace(&mut self.kill_sent[i], true)),
            Some(p) => Err(LifeError::Phase(p)),
        }
    }

    /// Core 1 reported the process's end. A place still Starting was installed (or it could not have ended): its end
    /// overtook the OP_START reply, which travels on another queue. That reply is then stale (`started`).
    pub fn ended(&mut self, i: usize, end: End) -> Result<(), LifeError> {
        if self.phase(i) == Some(Phase::Starting) && self.start_seq[i].is_some() {
            // the start's seq stays: its reply, when it comes, is acknowledged (`started`)
            self.begin_life(i, true)?;
        }
        self.step(i, Phase::Running, Phase::Reaping)?;
        let c = &mut self.counters;
        match end {
            End::Exit(_) => c.exits += 1,
            End::Fault { .. } => c.faults += 1,
            End::Budget => c.budgets += 1,
            End::Killed => c.kills += 1,
        }
        Ok(())
    }

    /// The outcome of a reap attempt for place `i`. Ok(true) once the place is free again.
    pub fn reaped(&mut self, i: usize, r: Reap) -> Result<bool, LifeError> {
        match r {
            Reap::Wait => {
                match self.phase(i) {
                    None => return Err(LifeError::BadPlace),
                    Some(Phase::Reaping) => {}
                    Some(p) => return Err(LifeError::Phase(p)),
                }
                self.counters.reap_waits += !core::mem::replace(&mut self.waited[i], true) as u32;
                Ok(false)
            }
            Reap::Done { zeroed } => {
                self.step(i, Phase::Reaping, Phase::Free)?;
                self.release_group(i);
                self.counters.reaped += 1;
                self.counters.dirty_reaps += !zeroed as u32;
                Ok(true)
            }
        }
    }

    /// A reap of place `i` failed for a reason other than waiting: true the first time in this life (log it once).
    pub fn first_failure(&mut self, i: usize) -> bool {
        self.failed.get_mut(i).is_some_and(|f| !core::mem::replace(f, true))
    }

    /// Places in `p`.
    pub fn count(&self, p: Phase) -> usize {
        self.phase.iter().filter(|&&x| x == p).count()
    }

    /// The places waiting for their reap.
    pub fn reaping(&self) -> impl Iterator<Item = usize> + '_ {
        (0..N).filter(|&i| self.phase[i] == Phase::Reaping)
    }

    /// Settled: nothing is starting or waiting for its reap, and every life that began has been reaped once it ended.
    pub fn settled(&self) -> bool {
        let c = &self.counters;
        self.count(Phase::Starting) == 0
            && self.count(Phase::Reaping) == 0
            && c.reaped == c.ends() + c.refused
            && c.started == c.ends() + self.count(Phase::Running) as u32
    }
}

impl<const N: usize> Default for Book<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// The PSRAM app memory counters: bytes held and live blocks, over every owner. A run/kill loop that ends with the
/// same residents must leave both where they were.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Mem {
    pub bytes: usize,
    pub blocks: usize,
}

/// Process state codes in a snapshot (OP_SNAP). `SNAP_BAD` (no such process) is past them all, so `decode` refuses it
/// (review-659-2c L1: CTL_BAD's 1 read as READY).
pub const SNAP_FREE: u32 = 0;
pub const SNAP_READY: u32 = 1;
pub const SNAP_BLOCKED: u32 = 2;
pub const SNAP_ENDED: u32 = 3;
pub const SNAP_BAD: u32 = 0xFF;

/// One process as core 1 sees it (OP_SNAP's reply): state code, CPU ticks, syscalls, CPU cycles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Snap {
    pub proc: usize,
    pub state: u32,
    pub ticks: u32,
    pub syscalls: u32,
    pub cycles: u64,
}
impl Snap {
    /// The reply words: [process, state, ticks, syscalls, cycles low, cycles high].
    pub fn encode(&self) -> [u32; 6] {
        [self.proc as u32, self.state, self.ticks, self.syscalls, self.cycles as u32, (self.cycles >> 32) as u32]
    }
    pub fn decode(a: [u32; 6]) -> Option<Snap> {
        (a[1] <= SNAP_ENDED).then_some(Snap {
            proc: a[0] as usize,
            state: a[1],
            ticks: a[2],
            syscalls: a[3],
            cycles: a[4] as u64 | (a[5] as u64) << 32,
        })
    }
    pub fn alive(&self) -> bool {
        self.state == SNAP_READY || self.state == SNAP_BLOCKED
    }
}

/// Core 1's answer to a control request (OP_START, OP_KILL, OP_SNAP), reply word 1.
pub const CTL_OK: u32 = 0;
/// No such process slot.
pub const CTL_BAD: u32 = 1;
/// OP_START: the slot holds a live process, or its last process ended with a forwarded call in flight (#619).
pub const CTL_BUSY: u32 = 2;
/// OP_START: core 0 handed nothing over for the slot.
pub const CTL_EMPTY: u32 = 3;
/// OP_KILL: the process is not alive (it ended already: its end report is on its way).
pub const CTL_NOT_ALIVE: u32 = 4;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{psram_place, validate};
    use crate::palloc::{DATA_ARENA, EXEC_ARENA, GUARD, LINK_REGION, PAGE};
    use lichen_abi::{ABI_VERSION, IMAGE_MAGIC};

    #[test]
    fn the_link_places_are_the_ones_build_sh_links() {
        // v3/build.sh: PTEXT0=0x48300000 PDATA0=0x48600000 PSTRIDE=0x20000 PLEN=0x10000 PLACES=16 (#748).
        assert_eq!(link_slot(0), Some(Slot::new(0x4830_0000, 0x4860_0000, 0x1_0000)));
        assert_eq!(link_slot(15), Some(Slot::new(0x484E_0000, 0x487E_0000, 0x1_0000)));
        assert_eq!(link_slot(16), None);
    }

    #[test]
    fn link_blocks_are_what_psram_place_gives_for_the_link_slot() {
        use crate::image::psram_place;
        use crate::palloc::{DATA_ARENA, EXEC_ARENA};
        for i in 0..PLACES {
            let p = psram_place(&link_slot(i).unwrap(), EXEC_ARENA, DATA_ARENA, &[]).unwrap();
            assert_eq!(link_blocks(i), Some(p.blocks()), "place {i}");
        }
        assert_eq!(link_blocks(PLACES), None);
    }

    #[test]
    fn every_link_place_is_placed_at_its_link_address_and_none_overlap() {
        let mut places = std::vec::Vec::new();
        for i in 0..PLACES {
            let s = link_slot(i).unwrap();
            let p = psram_place(&s, EXEC_ARENA, DATA_ARENA, &[]).expect("a link place psram_place refuses");
            assert_eq!((p.text, p.data, p.text_len), (s.text - CACHED_BASE, s.data - CACHED_BASE, s.len));
            places.push(p);
        }
        for (i, a) in places.iter().enumerate() {
            for b in &places[i + 1..] {
                for (x, y) in [(a.text, b.text), (a.data, b.data)] {
                    assert!(x + a.text_len + GUARD <= y || y + b.text_len + GUARD <= x, "places closer than GUARD");
                }
            }
        }
        assert!(QUOTA.is_multiple_of(PAGE));
    }

    /// #749: the group sizes and places `link_group` takes, and each it refuses (#741 O3, O4).
    #[test]
    fn groups_are_aligned_at_most_8_places_and_only_from_place_8() {
        let g8 = link_group(8, 3).unwrap();
        assert_eq!(g8, Slot::new(0x4840_0000, 0x4870_0000, 0x8_0000), "the DOOM group (#741)");
        let p = psram_place(&g8, EXEC_ARENA, DATA_ARENA, &[]).expect("a group-8 block at place 8");
        assert_eq!((p.text, p.data, p.text_len), (0x40_0000, 0x70_0000, 0x8_0000));
        // A group-8 image is accepted there, and its header picks that group; a single-place header is not.
        let img = |len: u32| {
            let w = [IMAGE_MAGIC, ABI_VERSION, g8.text as u32 + 24, g8.data as u32, g8.text as u32 + 64, len];
            let mut v: std::vec::Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
            v.resize(64, 0);
            v
        };
        assert_eq!(header_place_len(&img(0x8_0000), LINK_REGION).and_then(group_log2), Some(3));
        assert_eq!(validate(&img(0x8_0000), &g8), Ok((g8.text + 24, g8.data)));
        assert_eq!(validate(&img(0x1_0000), &g8), Err(LoadError::PlaceLen));
        assert_eq!(validate(&img(0x8_0000), &link_slot(8).unwrap()), Err(LoadError::PlaceLen));
        for (i, k) in [(8, 2), (12, 2), (8, 1), (10, 1), (14, 1), (15, 0), (0, 0), (7, 0)] {
            let s = link_group(i, k).unwrap();
            assert!(psram_place(&s, EXEC_ARENA, DATA_ARENA, &[]).is_ok(), "group {k} at {i}");
        }
        assert_eq!(link_group(9, 1), Err(LifeError::GroupAlign), "NAPOT-aligned, but not at a multiple of 2");
        assert_eq!(link_group(10, 2), Err(LifeError::GroupAlign));
        assert_eq!(link_group(12, 3), Err(LifeError::GroupAlign));
        assert_eq!(link_group(8, 4), Err(LifeError::GroupSize), "1 MiB: over the 512 KiB ceiling");
        assert_eq!(link_group(0, 3), Err(LifeError::GroupPlace), "places 0-7 take single places only");
        assert_eq!(link_group(4, 2), Err(LifeError::GroupPlace));
        assert_eq!(link_group(6, 1), Err(LifeError::GroupPlace));
        assert_eq!(link_group(16, 0), Err(LifeError::BadPlace));
        assert_eq!(link_slot(9), link_group(9, 0).ok());
        // place lens
        assert_eq!(group_log2(0x1_0000), Some(0));
        assert_eq!(group_log2(0x8_0000), Some(3));
        for bad in [0, 0x8000, 0x1_8000, 0x10_0000, 0x1_0001, usize::MAX] {
            assert_eq!(group_log2(bad), None, "{bad:#x}");
        }
        assert_eq!(quota(g8.len), 1 << 20, "a group-8 process: two 512 KiB blocks");
        assert_eq!(QUOTA, quota(LINK_REGION));
    }

    /// rev-749 L3: the header picks the group: a v1 image is one place, a group-8 header at place 8 is that group, and
    /// each refusal comes from the right check.
    #[test]
    fn the_header_picks_the_group() {
        let hdr = |abi: u32, i: usize, len: u32| {
            let s = link_slot(i).unwrap();
            let mut w = std::vec![IMAGE_MAGIC, abi, s.text as u32 + 24, s.data as u32, s.text as u32 + 64, len];
            if abi < lichen_abi::PLACE_LEN_ABI {
                w = std::vec![IMAGE_MAGIC, abi, s.text as u32 + 20, s.data as u32, s.text as u32 + 64];
            }
            let mut v: std::vec::Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
            v.resize(64, 0);
            v
        };
        let v1 = lichen_abi::PLACE_LEN_ABI - 1;
        assert_eq!(group_for(3, &hdr(v1, 3, 0)), Ok((link_slot(3).unwrap(), 0)), "an older image: one place");
        assert_eq!(group_for(8, &hdr(ABI_VERSION, 8, 0x8_0000)), Ok((link_group(8, 3).unwrap(), 3)));
        assert_eq!(group_for(12, &hdr(ABI_VERSION, 12, 0x4_0000)), Ok((link_group(12, 2).unwrap(), 2)));
        assert_eq!(group_for(4, &hdr(ABI_VERSION, 4, 0x2_0000)), Err(GroupRefusal::Life(LifeError::GroupPlace)));
        assert_eq!(group_for(9, &hdr(ABI_VERSION, 9, 0x2_0000)), Err(GroupRefusal::Life(LifeError::GroupAlign)));
        assert_eq!(group_for(8, &hdr(ABI_VERSION, 8, 0x1_8000)), Err(GroupRefusal::Life(LifeError::GroupSize)));
        assert_eq!(group_for(8, &hdr(ABI_VERSION, 8, 0x10_0000)), Err(GroupRefusal::Life(LifeError::GroupSize)));
        assert_eq!(group_for(16, &hdr(ABI_VERSION, 8, 0x1_0000)), Err(GroupRefusal::Life(LifeError::BadPlace)));
        let short = &hdr(ABI_VERSION, 8, 0x8_0000)[..22];
        assert_eq!(group_for(8, short), Err(GroupRefusal::Image(LoadError::TooSmall)), "a header cut in its place len");
        assert_eq!(group_for(8, &[0; 19]), Err(GroupRefusal::Image(LoadError::TooSmall)));
    }

    /// #749: a live group holds every place of it, though its blocks cover only half of them; the places come back on
    /// every way to Free (a failed start, a reap), and stay held while it is reaped.
    #[test]
    fn a_live_group_holds_its_places_until_its_reap() {
        let mut b = Book::<PLACES>::new();
        assert_eq!(b.begin_group(8, 3), Ok(()));
        for j in 9..16 {
            assert_eq!(b.begin_start(j), Err(LifeError::Busy(8)), "single place {j}");
        }
        assert_eq!(b.begin_group(12, 2), Err(LifeError::Busy(8)));
        assert_eq!(b.begin_group(8, 3), Err(LifeError::Phase(Phase::Starting)));
        assert_eq!(b.begin_start(7), Ok(()), "place 7 is not in it");
        b.started_at_boot(8).unwrap();
        assert_eq!((b.count(Phase::Running), b.count(Phase::Starting)), (1, 1), "the group is one process");
        b.ended(8, End::Killed).unwrap();
        assert_eq!(b.begin_start(9), Err(LifeError::Busy(8)), "held while reaping");
        assert_eq!(b.reaped(8, Reap::Done { zeroed: true }), Ok(true));
        assert_eq!(b.begin_start(9), Ok(()), "free after the reap");
        b.start_failed(9).unwrap();
        // A failed start gives the places back too.
        assert_eq!(b.begin_group(8, 2), Ok(()));
        assert_eq!(b.begin_start(11), Err(LifeError::Busy(8)));
        assert_eq!(b.begin_start(12), Ok(()), "a group of 4 leaves 12-15");
        b.start_failed(8).unwrap();
        assert_eq!(b.begin_start(11), Ok(()));
        // A group never starts over a place that is not free, nor over another group.
        assert_eq!(b.begin_group(8, 3), Err(LifeError::Busy(11)));
        b.start_failed(11).unwrap();
        assert_eq!(b.begin_group(8, 3), Err(LifeError::Busy(12)));
        b.start_failed(12).unwrap();
        b.start_failed(7).unwrap();
        assert_eq!(b.begin_group(8, 4), Err(LifeError::GroupSize));
        assert_eq!(b.begin_group(8, 3), Ok(()));
        b.start_failed(8).unwrap();
        assert!(b.settled());
    }

    /// The kernel's book has fewer process slots than places (`MAX_PROCS`): a group past them holds only those it has.
    #[test]
    fn a_group_past_the_book_holds_the_places_it_has() {
        let mut b = Book::<10>::new();
        assert_eq!(b.begin_group(8, 3), Ok(()));
        assert_eq!(b.begin_start(9), Err(LifeError::Busy(8)));
        assert_eq!(b.begin_start(10), Err(LifeError::BadPlace));
        b.start_failed(8).unwrap();
        assert_eq!(b.begin_start(9), Ok(()));
    }

    /// #749: the quota of a group is its two blocks, and palloc gives exactly those at the group's place; a single
    /// place inside the block is refused by palloc too (Busy), one past its guard is not (the book's job, above).
    #[test]
    fn a_group_quota_takes_its_two_blocks_and_no_more() {
        use crate::palloc::{Error, Kind, Palloc, Scrub};
        struct Z;
        impl Scrub for Z {
            fn zero(&mut self, _: usize, _: usize, _: Kind) -> bool {
                true
            }
        }
        let mut a = Palloc::EMPTY;
        a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
        let g = link_group(8, 3).unwrap();
        let p = psram_place(&g, EXEC_ARENA, DATA_ARENA, &[]).unwrap();
        a.set_quota(8, quota(g.len)).unwrap();
        for (kind, off, len) in p.blocks() {
            a.alloc_at(8, kind, off, len, &mut Z).unwrap();
        }
        assert_eq!(a.usage(8), quota(g.len));
        assert_eq!(a.alloc(8, Kind::Data, PAGE, &mut Z).map(|_| ()), Err(Error::Quota), "the quota is the two blocks");
        let one = |i: usize| psram_place(&link_slot(i).unwrap(), EXEC_ARENA, DATA_ARENA, &[]).unwrap();
        for i in [9, 10, 11, 12] {
            a.set_quota(i, QUOTA).unwrap();
            let (_, off, len) = one(i).blocks()[0];
            assert_eq!(a.alloc_at(i, Kind::Exec, off, len, &mut Z).map(|_| ()), Err(Error::Busy), "place {i}");
        }
        a.set_quota(13, QUOTA).unwrap();
        let (_, off, len) = one(13).blocks()[0];
        assert!(a.alloc_at(13, Kind::Exec, off, len, &mut Z).is_ok(), "place 13 is past the block: the book holds it");
    }

    #[test]
    fn a_life_goes_free_starting_running_reaping_free() {
        let mut b = Book::<4>::new();
        assert_eq!(b.begin_start(1), Ok(()));
        assert_eq!(b.begin_start(1), Err(LifeError::Phase(Phase::Starting)), "one live instance per image");
        b.sent(1, 7).unwrap();
        assert_eq!(b.started(1, true, 7), Ok(()));
        assert_eq!(b.phase(1), Some(Phase::Running));
        assert_eq!(b.ended(1, End::Exit(0)), Ok(()));
        assert_eq!(b.begin_start(1), Err(LifeError::Phase(Phase::Reaping)), "never reused before its reap");
        assert_eq!(b.reaped(1, Reap::Wait), Ok(false));
        assert_eq!(b.reaped(1, Reap::Done { zeroed: true }), Ok(true));
        assert_eq!(b.phase(1), Some(Phase::Free));
        assert!(b.settled());
        let c = b.counters;
        assert_eq!((c.started, c.exits, c.reaped, c.reap_waits), (1, 1, 1, 1));
    }

    #[test]
    fn a_refused_start_is_reaped_and_a_failed_one_is_free_at_once() {
        let mut b = Book::<2>::new();
        b.begin_start(0).unwrap();
        b.sent(0, 3).unwrap();
        assert_eq!(b.started(0, false, 3), Ok(()));
        assert_eq!(b.phase(0), Some(Phase::Reaping));
        assert!(!b.settled());
        b.reaped(0, Reap::Done { zeroed: false }).unwrap();
        b.begin_start(0).unwrap();
        assert_eq!(b.start_failed(0), Ok(()));
        assert_eq!(b.phase(0), Some(Phase::Free));
        assert!(b.settled());
        assert_eq!((b.counters.refused, b.counters.dirty_reaps, b.counters.started), (1, 1, 0));
    }

    #[test]
    fn steps_out_of_phase_and_bad_places_are_refused_without_a_change() {
        let mut b = Book::<2>::new();
        assert_eq!(b.started(0, true, 0), Err(LifeError::Phase(Phase::Free)));
        assert_eq!(b.sent(0, 1), Err(LifeError::Phase(Phase::Free)));
        assert_eq!(b.ended(0, End::Killed), Err(LifeError::Phase(Phase::Free)));
        assert_eq!(b.reaped(0, Reap::Done { zeroed: true }), Err(LifeError::Phase(Phase::Free)));
        assert_eq!(b.reaped(0, Reap::Wait), Err(LifeError::Phase(Phase::Free)));
        assert_eq!(b.kill(0), Err(LifeError::Phase(Phase::Free)));
        assert_eq!(b.begin_start(2), Err(LifeError::BadPlace));
        assert_eq!(b.kill(2), Err(LifeError::BadPlace));
        assert_eq!(b.counters, Counters::default());
        assert!(b.settled());
    }

    #[test]
    fn a_kill_is_sent_once_per_life() {
        let mut b = Book::<1>::new();
        b.begin_start(0).unwrap();
        b.started_at_boot(0).unwrap();
        assert_eq!(b.kill(0), Ok(true));
        assert_eq!(b.kill(0), Ok(false));
        b.ended(0, End::Killed).unwrap();
        assert_eq!(b.kill(0), Err(LifeError::Phase(Phase::Reaping)));
        b.reaped(0, Reap::Done { zeroed: true }).unwrap();
        b.begin_start(0).unwrap();
        b.started_at_boot(0).unwrap();
        assert_eq!(b.kill(0), Ok(true), "the next life gets its own kill");
        assert_eq!(b.counters.kills, 1);
    }

    #[test]
    fn every_end_kind_is_counted_once() {
        let mut b = Book::<4>::new();
        let ends = [End::Exit(77), End::Fault { cause: 7, tval: 0, pc: 0, frame: false }, End::Budget, End::Killed];
        for (i, e) in ends.into_iter().enumerate() {
            b.begin_start(i).unwrap();
            b.started_at_boot(i).unwrap();
            b.ended(i, e).unwrap();
        }
        let c = b.counters;
        assert_eq!((c.exits, c.faults, c.budgets, c.kills, c.ends()), (1, 1, 1, 1, 4));
        assert_eq!(b.reaping().collect::<std::vec::Vec<_>>(), [0, 1, 2, 3]);
        assert!(!b.settled());
        for i in 0..4 {
            b.reaped(i, Reap::Done { zeroed: true }).unwrap();
        }
        assert!(b.settled());
    }

    /// #750 L3 regression (check-b life.fault_perf 30 of 31 on every scrub image): a rogue that faults at once sends
    /// OP_END on the data queue right after its OP_START reply on the control queue. Core 0 drains the data queue
    /// first, so when a 2.3 ms scrub pass held it, it books the end first (which books the start) and the reply after
    /// it then came back as an error: `reaper::on_reply` turned it into `Event::Unknown` and the caller never learned
    /// the start succeeded (the driver timed out and counted that life as odd). The late reply of the start an end
    /// already booked is acknowledged, changing nothing, while the place is reaped and after; a reply with another
    /// sequence number is still an error.
    #[test]
    fn the_start_reply_an_end_overtook_is_acknowledged() {
        let mut b = Book::<1>::new();
        b.begin_start(0).unwrap();
        b.sent(0, 7).unwrap();
        b.ended(0, End::Fault { cause: 7, tval: 0x40, pc: 0, frame: false }).unwrap();
        assert_eq!(b.phase(0), Some(Phase::Reaping));
        assert_eq!(b.started(0, true, 6), Err(LifeError::Phase(Phase::Reaping)), "not this start's reply");
        assert_eq!(b.started(0, true, 7), Ok(()), "the overtaken start's own reply");
        assert_eq!(b.phase(0), Some(Phase::Reaping), "acknowledged, nothing booked twice");
        assert_eq!(b.started(0, true, 7), Err(LifeError::Phase(Phase::Reaping)), "once");
        assert_eq!((b.counters.started, b.counters.faults), (1, 1));
        b.reaped(0, Reap::Done { zeroed: true }).unwrap();
        // a reply that comes after the reap is acknowledged too
        b.begin_start(0).unwrap();
        b.sent(0, 8).unwrap();
        b.ended(0, End::Exit(0)).unwrap();
        b.reaped(0, Reap::Done { zeroed: true }).unwrap();
        assert_eq!(b.started(0, true, 8), Ok(()));
        assert_eq!(b.phase(0), Some(Phase::Free));
        assert_eq!(b.counters.started, 2);
    }

    /// review-659-2c M1: life A's OP_START reply, held back on core 1 while A ran and ended, must not book life B.
    #[test]
    fn a_late_start_reply_never_books_the_next_life() {
        let mut b = Book::<1>::new();
        b.begin_start(0).unwrap();
        b.sent(0, 10).unwrap();
        // A's end overtakes its reply: A was installed.
        b.ended(0, End::Exit(0)).unwrap();
        b.reaped(0, Reap::Done { zeroed: true }).unwrap();
        b.begin_start(0).unwrap();
        b.sent(0, 11).unwrap();
        assert_eq!(b.started(0, true, 10), Err(LifeError::Stale), "A's late reply");
        assert_eq!(b.phase(0), Some(Phase::Starting));
        // B is refused: its own reply sends it to the reap, so the place cannot leak.
        assert_eq!(b.started(0, false, 11), Ok(()));
        assert_eq!(b.phase(0), Some(Phase::Reaping));
        b.reaped(0, Reap::Done { zeroed: true }).unwrap();
        assert!(b.settled());
        assert_eq!((b.counters.started, b.counters.refused, b.counters.exits), (1, 1, 1));
    }

    /// review-659-2c L4: a reap that keeps waiting is counted once per life, a failure reported once per life.
    #[test]
    fn waits_and_failures_count_once_per_life() {
        let mut b = Book::<1>::new();
        b.begin_start(0).unwrap();
        b.started_at_boot(0).unwrap();
        b.ended(0, End::Killed).unwrap();
        for _ in 0..5 {
            assert_eq!(b.reaped(0, Reap::Wait), Ok(false));
        }
        assert!(b.first_failure(0));
        assert!(!b.first_failure(0));
        assert_eq!(b.counters.reap_waits, 1);
        b.reaped(0, Reap::Done { zeroed: true }).unwrap();
        b.begin_start(0).unwrap();
        b.started_at_boot(0).unwrap();
        b.ended(0, End::Killed).unwrap();
        b.reaped(0, Reap::Wait).unwrap();
        assert!(b.first_failure(0), "the next life reports again");
        assert_eq!(b.counters.reap_waits, 2);
    }

    #[test]
    fn a_snapshot_survives_the_mailbox() {
        let s = Snap { proc: 7, state: SNAP_BLOCKED, ticks: 9, syscalls: 3, cycles: 0x1_2345_6789 };
        assert_eq!(Snap::decode(s.encode()), Some(s));
        assert!(s.alive());
        assert_eq!(Snap::decode([0, 4, 0, 0, 0, 0]), None);
        assert_eq!(Snap::decode([12, SNAP_BAD, 0, 0, 0, 0]), None, "no such process is not a READY one");
        assert!(!Snap::decode([0, SNAP_ENDED, 0, 0, 0, 0]).unwrap().alive());
    }

    extern crate std;
    use proptest::prelude::*;

    proptest! {
        /// Any sequence of lifecycle steps keeps the book consistent: a place is in exactly one phase, the counters
        /// add up (every start ended, is running or was reaped), and a refused step changes nothing.
        #[test]
        fn any_sequence_keeps_the_counters_consistent(ops in proptest::collection::vec((0usize..5, 0u8..6), 1..200)) {
            let mut b = Book::<4>::new();
            for (i, op) in ops {
                let before = (b.phase(i), b.counters);
                let r = match op {
                    0 => b.begin_start(i).map(|_| ()),
                    1 => b.started_at_boot(i),
                    2 => b.sent(i, 9).and_then(|_| b.started(i, false, 9)),
                    3 => b.kill(i).map(|_| ()),
                    4 => b.ended(i, End::Killed),
                    _ => b.reaped(i, Reap::Done { zeroed: true }).map(|_| ()),
                };
                if r.is_err() {
                    prop_assert_eq!((b.phase(i), b.counters), before);
                }
                let c = b.counters;
                let running = b.count(Phase::Running) as u32;
                let reaping = b.count(Phase::Reaping) as u32;
                prop_assert_eq!(c.started, c.ends() + running);
                prop_assert_eq!(c.reaped + reaping, c.ends() + c.refused);
            }
        }
    }
}
