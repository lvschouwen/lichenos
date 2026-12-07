//! Peripheral interrupt routing (#628). Pure: the table of which peripheral source sits on which CLIC line of core 0,
//! who owns it, and the mask discipline. The kernel glues it to the interrupt matrix and the CLIC.
//!
//! Delivery model: core 0 never takes a trap for a peripheral. Its serve loop sleeps in `wfi` with MIE clear, a routed
//! line that is pending and enabled wakes it (as the tick and the doorbell do), and the dispatcher reads the lines:
//! - a pending owned line is masked at once and its bit is posted to its owner (`fired`, `take`). The owner clears the
//!   cause at the peripheral, then unmasks the line (`unmask`). Only the owner may unmask, mask or free its line, so a
//!   service that never clears its device starves that device, never core 0;
//! - a pending line nobody owns is masked and counted (`Fired::Spurious`): it cannot wake core 0 again;
//! - a line that fires more than `STORM_LIMIT` times in one window (the kernel uses 1 ms) stays masked until the
//!   window ends, whatever its owner does: a cause the owner cannot clear costs at most that many wakes per window.
//!
//! The owner's pending bits are the notification #625 brings: one bit per line, taken and cleared in one go.

/// CLIC id of external line 0: the P4 CLIC has 16 internal ids, then the 32 lines the interrupt matrix feeds.
pub const EXT_BASE: usize = 16;
/// External lines of one core's CLIC.
pub const EXT_LINES: usize = 32;
/// Peripheral sources with a map register on chip revision 1.x (interrupt_core0_reg.h: 0x000..0x1FC).
pub const SOURCES: usize = 128;
/// Owners the table tracks (services on core 0).
pub const MAX_OWNERS: usize = 8;
/// Deliveries of one line in one window before it is held masked until the next window.
pub const STORM_LIMIT: u16 = 16;
/// Priorities 1..=7: the P4 CLIC keeps 3 level bits (NLBITS) and the threshold is 0, so level 0 would never wake.
pub const PRIO_MAX: u8 = 7;

/// A service on core 0 that may own lines; `Owner(n)` with n below `MAX_OWNERS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner(pub u8);

/// How the CLIC samples the line. Peripheral sources hold their level until the cause is cleared, so `Level` is the
/// default; an `Edge` line's pending bit is cleared by the dispatcher on delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Level,
    Edge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No such peripheral source.
    Source,
    /// A source the kernel keeps (the cross-core doorbells).
    Reserved,
    /// The source is already routed.
    Taken,
    /// No free external line.
    Full,
    /// Not the line's owner, or no such owner.
    Owner,
    /// Not an allocated external line.
    Line,
    /// A priority outside 1..=7.
    Prio,
    /// The platform could not route it (the map did not read back). Never returned by the table itself.
    Route,
}

/// What the dispatcher does with a pending, enabled line: in both cases it masks the line first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fired {
    /// Posted to `owner`; for an edge line the pending bit must be cleared too.
    Deliver { owner: Owner, clear_ip: bool },
    /// Nobody owns the line: masked and counted.
    Spurious,
}

/// One allocated line, as `route` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub source: u8,
    pub owner: Owner,
    pub trigger: Trigger,
    pub prio: u8,
    /// The line is enabled (ie) as far as the table knows.
    pub enabled: bool,
    pub delivered: u32,
}

#[derive(Clone, Copy)]
struct Entry {
    route: Route,
    /// Deliveries in the current window.
    fired: u16,
    /// Over `STORM_LIMIT` in this window: an unmask waits for the next window.
    throttled: bool,
    /// The owner unmasked while throttled.
    want: bool,
}

/// The routing table of core 0.
pub struct Table {
    lines: [Option<Entry>; EXT_LINES],
    /// External lines the kernel keeps for itself (bit n = CLIC id EXT_BASE + n).
    reserved_lines: u32,
    /// Sources the kernel keeps (bit n of word n / 32).
    reserved_sources: [u32; SOURCES / 32],
    pending: [u32; MAX_OWNERS],
    window: u64,
    spurious: u32,
    storms: u32,
}

/// The CLIC ctl byte for `prio`: the level in the top NLBITS = 3 bits, the rest set (as IDF writes it).
pub const fn ctl(prio: u8) -> u8 {
    (prio << 5) | 0x1F
}

/// External line index of CLIC id `id`, if it is one.
pub const fn ext(id: usize) -> Option<usize> {
    if id >= EXT_BASE && id < EXT_BASE + EXT_LINES {
        Some(id - EXT_BASE)
    } else {
        None
    }
}

impl Table {
    pub const fn new(reserved_lines: u32, reserved_sources: [u32; SOURCES / 32]) -> Self {
        Self {
            lines: [None; EXT_LINES],
            reserved_lines,
            reserved_sources,
            pending: [0; MAX_OWNERS],
            window: 0,
            spurious: 0,
            storms: 0,
        }
    }

    fn source_reserved(&self, s: usize) -> bool {
        self.reserved_sources[s / 32] & (1 << (s % 32)) != 0
    }

    /// Give `owner` a free line for `source`, masked. Returns its CLIC id; the caller configures and routes it.
    pub fn alloc(&mut self, source: u8, owner: Owner, trigger: Trigger, prio: u8) -> Result<usize, Error> {
        let s = source as usize;
        if s >= SOURCES {
            return Err(Error::Source);
        }
        if self.source_reserved(s) {
            return Err(Error::Reserved);
        }
        if owner.0 as usize >= MAX_OWNERS {
            return Err(Error::Owner);
        }
        if prio == 0 || prio > PRIO_MAX {
            return Err(Error::Prio);
        }
        if self.lines.iter().flatten().any(|e| e.route.source == source) {
            return Err(Error::Taken);
        }
        let free = (0..EXT_LINES).find(|&n| self.reserved_lines & (1 << n) == 0 && self.lines[n].is_none());
        let n = free.ok_or(Error::Full)?;
        let route = Route { source, owner, trigger, prio, enabled: false, delivered: 0 };
        self.lines[n] = Some(Entry { route, fired: 0, throttled: false, want: false });
        Ok(EXT_BASE + n)
    }

    /// The owner's entry for CLIC id `id`.
    fn owned(&mut self, id: usize, owner: Owner) -> Result<&mut Entry, Error> {
        let e = ext(id).and_then(|n| self.lines[n].as_mut()).ok_or(Error::Line)?;
        if e.route.owner != owner {
            return Err(Error::Owner);
        }
        Ok(e)
    }

    /// Free the owner's line; returns its source. The caller masks the line and unroutes the source first. A bit
    /// still pending for it is dropped.
    pub fn free(&mut self, id: usize, owner: Owner) -> Result<u8, Error> {
        let source = self.owned(id, owner)?.route.source;
        let n = id - EXT_BASE;
        self.lines[n] = None;
        self.pending[owner.0 as usize] &= !(1 << n);
        Ok(source)
    }

    /// The owner has cleared the cause: may the line be enabled now? `Ok(false)` while it is throttled; it is then
    /// enabled at the next window (`window`).
    pub fn unmask(&mut self, id: usize, owner: Owner) -> Result<bool, Error> {
        let e = self.owned(id, owner)?;
        if e.throttled {
            e.want = true;
            return Ok(false);
        }
        e.route.enabled = true;
        Ok(true)
    }

    /// The owner masks its line (the caller clears ie). A deferred unmask is dropped with it.
    pub fn mask(&mut self, id: usize, owner: Owner) -> Result<(), Error> {
        let e = self.owned(id, owner)?;
        e.route.enabled = false;
        e.want = false;
        Ok(())
    }

    /// Line `id` was pending and enabled: it is masked whatever this returns.
    pub fn fired(&mut self, id: usize) -> Fired {
        let Some(n) = ext(id) else {
            self.spurious = self.spurious.wrapping_add(1);
            return Fired::Spurious;
        };
        let Some(e) = self.lines[n].as_mut() else {
            self.spurious = self.spurious.wrapping_add(1);
            return Fired::Spurious;
        };
        e.route.enabled = false;
        e.route.delivered = e.route.delivered.wrapping_add(1);
        e.fired = e.fired.saturating_add(1);
        if e.fired > STORM_LIMIT && !e.throttled {
            e.throttled = true;
            self.storms = self.storms.wrapping_add(1);
        }
        let owner = e.route.owner;
        self.pending[owner.0 as usize] |= 1 << n;
        Fired::Deliver { owner, clear_ip: e.route.trigger == Trigger::Edge }
    }

    /// Start window `w` (any id that changes once per window, the kernel uses milliseconds) if it is a new one.
    /// Returns the external lines (bit n = CLIC id EXT_BASE + n) whose deferred unmask is due: enable them.
    pub fn window(&mut self, w: u64) -> u32 {
        if w == self.window {
            return 0;
        }
        self.window = w;
        let mut due = 0;
        for (n, e) in self.lines.iter_mut().enumerate() {
            let Some(e) = e else { continue };
            e.fired = 0;
            if e.throttled {
                e.throttled = false;
                if e.want {
                    e.want = false;
                    e.route.enabled = true;
                    due |= 1 << n;
                }
            }
        }
        due
    }

    /// The owner's pending lines (bit n = CLIC id EXT_BASE + n), cleared.
    pub fn take(&mut self, owner: Owner) -> u32 {
        match self.pending.get_mut(owner.0 as usize) {
            Some(p) => core::mem::take(p),
            None => 0,
        }
    }

    pub fn route(&self, id: usize) -> Option<Route> {
        ext(id).and_then(|n| self.lines[n]).map(|e| e.route)
    }

    /// Allocated external lines (bit n = CLIC id EXT_BASE + n).
    pub fn allocated(&self) -> u32 {
        self.lines.iter().enumerate().filter(|(_, e)| e.is_some()).fold(0, |m, (n, _)| m | 1 << n)
    }

    pub fn reserved_lines(&self) -> u32 {
        self.reserved_lines
    }

    /// Lines masked because nobody owned them.
    pub fn spurious(&self) -> u32 {
        self.spurious
    }

    /// Windows in which some line went over `STORM_LIMIT`.
    pub fn storms(&self) -> u32 {
        self.storms
    }
}

/// Raise-to-delivery samples of a bench row (#628): up to N, then p50 / p99 / max by nearest rank. Pure.
pub struct Latency<const N: usize> {
    v: [u32; N],
    n: usize,
}

/// What `Latency::summary` reports, in the unit the samples were taken in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub n: usize,
    pub p50: u32,
    pub p99: u32,
    pub max: u32,
}

impl<const N: usize> Latency<N> {
    pub const fn new() -> Self {
        Self { v: [0; N], n: 0 }
    }

    /// Keep `x`; a sample past N is dropped (the row sizes N to its rounds).
    pub fn push(&mut self, x: u32) {
        if self.n < N {
            self.v[self.n] = x;
            self.n += 1;
        }
    }

    /// Sorts the samples in place. None with none.
    pub fn summary(&mut self) -> Option<Summary> {
        let v = &mut self.v[..self.n];
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        let n = v.len();
        let rank = |p: usize| v[(n * p).div_ceil(100) - 1];
        Some(Summary { n, p50: rank(50), p99: rank(99), max: v[n - 1] })
    }
}

/// A bench delivery the wake path did not make (rev-628d L2): the wake that delivered it had the backstop tick
/// pending and came later than the path takes (`slow_ticks`). A tick that happens to coincide with a fast delivery is
/// not counted: the tick lands within the few microseconds the path takes only by chance.
pub const fn rescued(tick_pending: bool, latency: u32, slow: u32) -> bool {
    tick_pending && latency > slow
}

/// A latency row's verdict on its samples: none rescued by the tick and p99 within `p99_max`.
pub fn latency_ok(s: Option<Summary>, rescued: u32, p99_max: u32) -> bool {
    rescued == 0 && s.is_some_and(|s| s.p99 <= p99_max)
}

impl<const N: usize> Default for Latency<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delivery_only_the_tick_made_is_rescued_and_fails_the_row() {
        // SYSTIMER ticks (16 MHz): the path takes ~8 us (128 ticks); the d152e397 throttle samples were 15737 ticks.
        let slow = 50 * 16;
        assert!(!rescued(false, 15_737, slow), "a slow wake without the tick is the line's own");
        assert!(!rescued(true, 128, slow), "the tick coinciding with a fast delivery");
        assert!(rescued(true, 15_737, slow), "the 1 ms backstop picked it up");
        let fast = Some(Summary { n: 128, p50: 106, p99: 118, max: 130 });
        let tick = Some(Summary { n: 128, p50: 141, p99: 15_737, max: 15_737 });
        let p99_max = 200 * 16;
        assert!(latency_ok(fast, 0, p99_max));
        assert!(!latency_ok(fast, 1, p99_max), "one rescued delivery fails it");
        assert!(!latency_ok(tick, 0, p99_max), "p99 at a tick period fails it");
        assert!(!latency_ok(None, 0, p99_max), "no samples");
    }

    #[test]
    fn latency_percentiles_use_nearest_rank() {
        let mut l = Latency::<4>::new();
        assert_eq!(l.summary(), None);
        for x in [40, 10, 30, 20, 99] {
            l.push(x);
        }
        assert_eq!(l.summary(), Some(Summary { n: 4, p50: 20, p99: 40, max: 40 }), "the fifth is dropped");
        let mut l = Latency::<200>::new();
        (1..=200).rev().for_each(|x| l.push(x));
        assert_eq!(l.summary(), Some(Summary { n: 200, p50: 100, p99: 198, max: 200 }));
    }

    const DOORBELL: usize = 24; // external line 24 = CLIC id 40
    const BELLS: [u32; 4] = [0, 0, 0xF << (79 - 64), 0]; // sources 79..=82
    const A: Owner = Owner(0);
    const B: Owner = Owner(1);
    const GPIO: u8 = 74;
    const ALARM: u8 = 55;

    fn table() -> Table {
        Table::new(1 << DOORBELL, BELLS)
    }

    #[test]
    fn ctl_and_ext_ids() {
        assert_eq!(ctl(7), 0xFF);
        assert_eq!(ctl(3), 0x7F);
        assert_eq!(ctl(1), 0x3F);
        assert_eq!(ext(15), None);
        assert_eq!(ext(16), Some(0));
        assert_eq!(ext(47), Some(31));
        assert_eq!(ext(48), None);
    }

    #[test]
    fn alloc_takes_the_lowest_free_line_masked_and_refuses_bad_requests() {
        let mut t = table();
        assert_eq!(t.alloc(GPIO, A, Trigger::Level, 3), Ok(16));
        assert_eq!(t.alloc(ALARM, B, Trigger::Level, 3), Ok(17));
        assert_eq!(t.route(16).map(|r| (r.source, r.owner, r.enabled)), Some((GPIO, A, false)));
        assert_eq!(t.alloc(GPIO, B, Trigger::Level, 3), Err(Error::Taken), "one line per source");
        assert_eq!(t.alloc(128, A, Trigger::Level, 3), Err(Error::Source));
        assert_eq!(t.alloc(79, A, Trigger::Level, 3), Err(Error::Reserved), "core 0's doorbell");
        assert_eq!(t.alloc(82, A, Trigger::Level, 3), Err(Error::Reserved));
        assert_eq!(t.alloc(1, Owner(MAX_OWNERS as u8), Trigger::Level, 3), Err(Error::Owner));
        assert_eq!(t.alloc(1, A, Trigger::Level, 0), Err(Error::Prio), "level 0 never wakes");
        assert_eq!(t.alloc(1, A, Trigger::Level, 8), Err(Error::Prio));
        assert_eq!(t.allocated(), 0b11);
    }

    #[test]
    fn the_reserved_line_is_never_handed_out_and_the_table_fills_up() {
        let mut t = table();
        let ids: [usize; EXT_LINES - 1] = core::array::from_fn(|i| t.alloc(i as u8, A, Trigger::Level, 1).unwrap());
        assert!(!ids.contains(&(EXT_BASE + DOORBELL)));
        assert_eq!(t.alloc(100, A, Trigger::Level, 1), Err(Error::Full));
        assert_eq!(t.free(ids[3], A), Ok(3));
        assert_eq!(t.alloc(100, A, Trigger::Level, 1), Ok(ids[3]), "a freed line is reused");
    }

    #[test]
    fn only_the_owner_unmasks_masks_or_frees() {
        let mut t = table();
        let id = t.alloc(GPIO, A, Trigger::Level, 3).unwrap();
        assert_eq!(t.unmask(id, B), Err(Error::Owner));
        assert_eq!(t.mask(id, B), Err(Error::Owner));
        assert_eq!(t.free(id, B), Err(Error::Owner));
        assert_eq!(t.unmask(id + 1, A), Err(Error::Line));
        assert_eq!(t.unmask(3, A), Err(Error::Line), "an internal id is no peripheral line");
        assert_eq!(t.unmask(id, A), Ok(true));
        assert!(t.route(id).unwrap().enabled);
        assert_eq!(t.mask(id, A), Ok(()));
        assert!(!t.route(id).unwrap().enabled);
    }

    #[test]
    fn a_delivery_masks_the_line_and_posts_one_bit_to_its_owner() {
        let mut t = table();
        let g = t.alloc(GPIO, A, Trigger::Level, 3).unwrap();
        let e = t.alloc(ALARM, B, Trigger::Edge, 3).unwrap();
        t.unmask(g, A).unwrap();
        t.unmask(e, B).unwrap();
        assert_eq!(t.fired(g), Fired::Deliver { owner: A, clear_ip: false });
        assert_eq!(t.fired(e), Fired::Deliver { owner: B, clear_ip: true }, "an edge line's ip is cleared");
        assert!(!t.route(g).unwrap().enabled, "masked until the owner unmasks");
        assert_eq!(t.take(B), 1 << (e - EXT_BASE), "B sees its own line only");
        assert_eq!(t.take(A), 1 << (g - EXT_BASE));
        assert_eq!(t.take(A), 0, "taken bits are cleared");
        assert_eq!(t.route(g).unwrap().delivered, 1);
        assert_eq!(t.take(Owner(200)), 0);
    }

    #[test]
    fn an_unowned_line_is_spurious_and_counted() {
        let mut t = table();
        assert_eq!(t.fired(20), Fired::Spurious);
        assert_eq!(t.fired(7), Fired::Spurious, "the tick is no peripheral line");
        assert_eq!(t.fired(48), Fired::Spurious);
        assert_eq!(t.spurious(), 3);
        assert_eq!((0..MAX_OWNERS as u8).map(|o| t.take(Owner(o))).sum::<u32>(), 0, "nobody was told");
    }

    #[test]
    fn freeing_drops_a_pending_bit() {
        let mut t = table();
        let g = t.alloc(GPIO, A, Trigger::Level, 3).unwrap();
        t.fired(g);
        assert_eq!(t.free(g, A), Ok(GPIO));
        assert_eq!(t.take(A), 0);
        assert_eq!(t.route(g), None);
        assert_eq!(t.fired(g), Fired::Spurious, "a late level after the free is nobody's");
    }

    #[test]
    fn a_storm_holds_the_line_masked_until_the_next_window() {
        let mut t = table();
        let g = t.alloc(GPIO, A, Trigger::Level, 3).unwrap();
        t.window(1);
        for _ in 0..STORM_LIMIT {
            assert!(matches!(t.fired(g), Fired::Deliver { .. }));
            assert_eq!(t.unmask(g, A), Ok(true), "within the limit an unmask is immediate");
        }
        assert!(matches!(t.fired(g), Fired::Deliver { .. }), "the owner still hears of the one over the limit");
        assert_eq!(t.storms(), 1);
        assert_eq!(t.unmask(g, A), Ok(false), "held masked for the rest of the window");
        assert!(!t.route(g).unwrap().enabled);
        assert_eq!(t.window(1), 0, "same window: nothing due");
        assert_eq!(t.window(2), 1 << (g - EXT_BASE), "the deferred unmask is due");
        assert!(t.route(g).unwrap().enabled);
        assert_eq!(t.unmask(g, A), Ok(true));
        assert_eq!(t.storms(), 1);
    }

    #[test]
    fn a_mask_drops_a_deferred_unmask() {
        let mut t = table();
        let g = t.alloc(GPIO, A, Trigger::Level, 3).unwrap();
        for _ in 0..=STORM_LIMIT {
            t.fired(g);
        }
        assert_eq!(t.unmask(g, A), Ok(false));
        t.mask(g, A).unwrap();
        assert_eq!(t.window(5), 0, "the owner changed its mind");
        assert!(!t.route(g).unwrap().enabled);
    }

    #[test]
    fn a_throttled_line_without_an_unmask_stays_masked_and_its_count_restarts() {
        let mut t = table();
        let g = t.alloc(GPIO, A, Trigger::Level, 3).unwrap();
        for _ in 0..=STORM_LIMIT {
            t.fired(g);
        }
        assert_eq!(t.window(9), 0);
        assert_eq!(t.unmask(g, A), Ok(true), "the next window starts clean");
        t.fired(g);
        assert_eq!(t.storms(), 1);
    }
}
