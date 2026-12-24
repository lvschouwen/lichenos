//! Notification bits. SVC_CONNECT binds one of the 24 bits of a notification to a connection, and no two connections
//! of one app may share a bit (EBUSY), so the SDK hands the bits out: a `Hub` owns the app's notification and gives
//! each service connection and each timer its own bit.
use crate::abi::calls::{NOTIFY_BIT_COUNT, TIMEOUT_FOREVER};
use crate::abi::err;
use crate::handle::{Notify, Timer};
use crate::os::{Error, Os, Result, Sys};

/// Which of a notification's bits are taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BitSet(u32);

impl BitSet {
    pub const fn new() -> Self {
        BitSet(0)
    }
    /// The lowest free bit, now taken; None when all 24 are.
    pub fn alloc(&mut self) -> Option<u32> {
        let bit = (!self.0).trailing_zeros();
        if bit >= NOTIFY_BIT_COUNT {
            return None;
        }
        self.0 |= 1 << bit;
        Some(bit)
    }
    pub fn free(&mut self, bit: u32) {
        self.0 &= !(1 << bit);
    }
    pub fn is_taken(&self, bit: u32) -> bool {
        self.0 >> bit & 1 != 0
    }
}

/// An app's event hub: one notification, many sources.
#[derive(Debug)]
pub struct Hub<O: Os = Sys> {
    notify: Notify<O>,
    bits: BitSet,
    /// Bits of other sources that `drop_timer` and `wait_bit` took from the notification: the next `wait` returns them.
    carry: core::cell::Cell<u32>,
}

impl<O: Os> Hub<O> {
    pub fn new(os: O) -> Result<Self> {
        Ok(Hub { notify: Notify::new(os)?, bits: BitSet::new(), carry: core::cell::Cell::new(0) })
    }
    pub fn notify(&self) -> &Notify<O> {
        &self.notify
    }
    /// A bit for a new source (a service connection: pass it to `Client::connect`).
    pub fn alloc_bit(&mut self) -> Result<u32> {
        self.bits.alloc().ok_or(Error(err::EMFILE))
    }
    pub fn free_bit(&mut self, bit: u32) {
        self.bits.free(bit);
    }
    /// A timer that signals its own bit; returns it with the bit. Give it back with `drop_timer`, or the bit stays
    /// taken (24 per hub).
    pub fn timer(&mut self) -> Result<(Timer<O>, u32)> {
        let bit = self.alloc_bit()?;
        match Timer::new(&self.notify, 1 << bit) {
            Ok(t) => Ok((t, bit)),
            Err(e) => {
                self.free_bit(bit);
                Err(e)
            }
        }
    }
    /// Closes a timer from `timer` and frees its bit (rev-627-abi L1). The bit comes from the timer itself, and only a
    /// single bit this hub handed out is freed. A signal of the timer still pending in the notification is dropped
    /// (rev-625 L2): the notification is drained, the other sources' bits are kept for the next `wait`, so the bit's
    /// next owner never sees the old timer's signal.
    pub fn drop_timer(&mut self, t: Timer<O>) {
        let bits = t.bits();
        drop(t); // closed: the kernel's timer is gone, it signals no more
        let bit = bits.trailing_zeros();
        if bits.count_ones() != 1 || !self.bits.is_taken(bit) {
            return;
        }
        let drained = self.notify.poll().unwrap_or(0);
        self.carry.set(self.carry.get() | drained & !bits);
        self.free_bit(bit);
    }
    /// Blocks until some bit is signalled (or the timeout runs out: 0); takes and returns the bits.
    pub fn wait(&self, timeout_us: u32) -> Result<u32> {
        let carried = self.carry.take();
        if carried != 0 {
            // something is already here: no blocking, only what else came meanwhile
            return Ok(carried | self.notify.poll().unwrap_or(0));
        }
        self.notify.wait(timeout_us)
    }
    pub fn wait_forever(&self) -> Result<u32> {
        self.wait(TIMEOUT_FOREVER)
    }
    /// Waits for one source until `deadline_us` (monotonic clock): whether its bit came. The bits of the others are kept, and
    /// the next `wait` returns them.
    pub(crate) fn wait_bit(&self, bit: u32, deadline_us: u64) -> Result<bool> {
        loop {
            let mut bits = self.carry.get();
            let left = deadline_us.saturating_sub(self.notify.handle().os().time_mono()?);
            let mut timed_out = false;
            if !fired(bits, bit) {
                // one wait holds about 71 minutes at most: only the one that reaches the deadline can time out
                let most = u64::from(TIMEOUT_FOREVER - 1);
                let new = self.notify.wait(left.min(most) as u32)?;
                bits |= new;
                timed_out = new == 0 && left <= most;
            }
            self.carry.set(bits & !(1 << bit));
            if fired(bits, bit) || timed_out {
                return Ok(!timed_out);
            }
        }
    }
    /// The next `wait` returns `bit` again: whoever took it did not look at everything it may stand for.
    pub(crate) fn put_back(&self, bit: u32) {
        self.carry.set(self.carry.get() | 1 << bit);
    }
}

/// Pacing for a source that does not signal (#766), such as a device an app asks. Sockets need none: `net::Net::connect_with`
/// is told, and brings a timer of its own on a kernel where it is not. A `Pace` is a periodic timer on its own hub bit that runs only while the app watches something: the
/// app waits on the hub for keys, its other connections and this bit together, asks its source when `fired`, and `stop`s it
/// when there is nothing to watch, so an idle app does not wake. The cost is the period (the longest a ready source waits) and one
/// call per source per wake.
#[derive(Debug)]
pub struct Pace<O: Os = Sys> {
    timer: Timer<O>,
    bit: u32,
    period_us: u32,
    running: bool,
}

impl<O: Os> Pace<O> {
    pub fn new(hub: &mut Hub<O>, period_us: u32) -> Result<Self> {
        let (timer, bit) = hub.timer()?;
        Ok(Pace { timer, bit, period_us: period_us.max(1_000), running: false })
    }
    /// Starts waking every period from `now_us` (the monotonic clock); a no-op while running.
    pub fn start(&mut self, now_us: u64) -> Result<()> {
        if !self.running {
            self.timer.set(now_us.saturating_add(u64::from(self.period_us)), self.period_us)?;
            self.running = true;
        }
        Ok(())
    }
    /// Stops the wakes (idempotent); a signal already pending is read as a spurious wake by `fired`.
    pub fn stop(&mut self) -> Result<()> {
        if self.running {
            self.timer.cancel()?;
            self.running = false;
        }
        Ok(())
    }
    pub fn running(&self) -> bool {
        self.running
    }
    /// Whether the wake that `bits` came with is this pace's, and it is still wanted.
    pub fn fired(&self, bits: u32) -> bool {
        self.running && fired(bits, self.bit)
    }
    /// Closes the timer and gives its bit back to the hub.
    pub fn close(self, hub: &mut Hub<O>) {
        hub.drop_timer(self.timer);
    }
}

/// Whether `bits` (from `Hub::wait`) include source `bit`.
pub const fn fired(bits: u32, bit: u32) -> bool {
    bits >> bit & 1 != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg::MSG_MAX;
    use crate::abi::svc::{id, input};
    use crate::client::Client;
    use crate::mock::{Answer, MockOs};
    use std::vec::Vec;

    #[test]
    fn bits_are_unique_and_run_out_at_24() {
        let mut b = BitSet::new();
        let all: Vec<u32> = (0..24).map(|_| b.alloc().unwrap()).collect();
        assert_eq!(all, (0..24).collect::<Vec<u32>>());
        assert_eq!(b.alloc(), None);
        b.free(5);
        assert_eq!(b.alloc(), Some(5));
        assert!(b.is_taken(5) && !fired(0b10, 0));
    }

    #[test]
    fn dropped_timers_give_their_bit_back() {
        let os = MockOs::new();
        let mut hub = Hub::new(&os).unwrap();
        for _ in 0..100 {
            let (t, _) = hub.timer().unwrap();
            hub.drop_timer(t);
        }
        assert!(hub.timer().is_ok(), "100 timers made and dropped never ran the hub out");
    }

    /// rev-625 L2: a timer dropped with its signal pending does not make the bit's next owner look fired, and another
    /// source's pending bit survives the drain.
    #[test]
    fn a_reused_bit_does_not_look_fired() {
        let os = MockOs::new();
        let mut hub = Hub::new(&os).unwrap();
        let (t0, b0) = hub.timer().unwrap();
        let (t1, b1) = hub.timer().unwrap();
        t0.set(10, 0).unwrap();
        t1.set(10, 0).unwrap();
        os.advance(10); // both fired, nobody waited yet
        hub.drop_timer(t0);
        let (t2, b2) = hub.timer().unwrap();
        assert_eq!(b2, b0, "the freed bit is handed out again");
        let bits = hub.wait(0).unwrap();
        assert!(!fired(bits, b2), "the old timer's signal is gone");
        assert!(fired(bits, b1), "the other timer's signal was kept");
        assert_eq!(hub.wait(0), Ok(0));
        drop(t2);
    }

    #[test]
    fn a_timer_signals_its_own_bit() {
        let os = MockOs::new();
        let mut hub = Hub::new(&os).unwrap();
        let (_t0, b0) = hub.timer().unwrap();
        let (_t1, b1) = hub.timer().unwrap();
        assert_ne!(b0, b1);
        assert_eq!(hub.wait(0), Ok(0));
        _t1.set(500, 0).unwrap();
        os.advance(499);
        assert_eq!(hub.wait(0), Ok(0), "not yet");
        os.advance(1);
        let bits = hub.wait(0).unwrap();
        assert!(fired(bits, b1) && !fired(bits, b0), "only the timer that expired, on its own bit");
    }

    /// #766: one wait over two services, a timer and a deadline. A signal that came before the wait is not lost, any
    /// number of them is one bit (nothing queues up in the notification), and a service that ended wakes the wait, is
    /// found again by the next call on the same bit and costs no handle.
    #[test]
    fn two_services_and_a_timer_share_one_wait_and_survive_a_service_ending() {
        let os = MockOs::new();
        os.serve(id::INPUT, |_, _| Answer { bytes: Vec::new(), handle: None });
        os.serve(id::SYSTEM, |_, _| Answer { bytes: Vec::new(), handle: None });
        let mut hub = Hub::new(&os).unwrap();
        let (a, b) = (hub.alloc_bit().unwrap(), hub.alloc_bit().unwrap());
        let mut input = Client::connect(&os, id::INPUT, Some((hub.notify(), a))).unwrap();
        let _system = Client::connect(&os, id::SYSTEM, Some((hub.notify(), b))).unwrap();
        let (timer, t) = hub.timer().unwrap();
        timer.set(100, 0).unwrap();
        let open = os.open_count();

        assert_eq!(hub.wait(0), Ok(0), "a deadline with nothing signalled");
        os.signal_service(id::INPUT);
        os.signal_service(id::INPUT);
        os.signal_service(id::SYSTEM);
        os.advance(100);
        let bits = hub.wait_forever().unwrap();
        assert!(fired(bits, a) && fired(bits, b) && fired(bits, t), "all three, signalled before the wait");
        assert_eq!(hub.wait(0), Ok(0), "taken once");

        // the service ends: the kernel signals the bound bit, the app's pull answers EPIPE and drops the connection
        os.unserve(id::INPUT);
        assert!(fired(hub.wait_forever().unwrap(), a));
        os.serve(id::INPUT, |_, _| Answer { bytes: Vec::new(), handle: None });
        os.fail_next_ipc(Error(err::EPIPE));
        let mut buf = [0; MSG_MAX];
        let pull = input::Request::NextEvent;
        assert_eq!(input.call_plain::<_, input::Reply>(&pull, &mut buf).err(), Some(Error(err::EPIPE)));
        assert!(!input.is_connected());
        assert_eq!(os.open_count(), open - 1);
        assert!(fired(hub.wait_forever().unwrap(), a), "no wait hangs on the lost connection: the app calls again");
        // the next call connects again with the same bit
        let _ = input.call_plain::<_, input::Reply>(&pull, &mut buf);
        assert!(input.is_connected());
        assert_eq!(os.open_count(), open, "no handle leaked");
        os.signal_service(id::INPUT);
        assert!(fired(hub.wait_forever().unwrap(), a));
    }
}

#[cfg(test)]
mod pace_tests {
    use super::*;
    use crate::mock::MockOs;

    /// #766: keys (a connection's bit), a timer and a socket poll share one wait; an idle app (pace stopped) is not woken.
    #[test]
    fn a_pace_wakes_the_loop_only_while_something_is_watched() {
        use crate::abi::svc::id;
        let os = MockOs::new();
        os.serve(id::INPUT, |_, _| std::vec::Vec::new().into());
        let mut hub = Hub::new(&os).unwrap();
        let key_bit = hub.alloc_bit().unwrap();
        let mut input = crate::client::Client::connect(&os, id::INPUT, Some((hub.notify(), key_bit))).unwrap();
        let mut pace = Pace::new(&mut hub, 20_000).unwrap();
        assert!(!pace.running() && !pace.fired(!0), "a stopped pace is never fired");
        pace.start(0).unwrap();
        pace.start(0).unwrap();
        os.advance(25_000);
        let bits = hub.wait_forever().unwrap();
        assert!(pace.fired(bits) && !fired(bits, key_bit), "the timer alone: poll the sockets");
        // a key and the pace together are one wake
        os.advance(25_000);
        os.signal_service(id::INPUT);
        let bits = hub.wait_forever().unwrap();
        assert!(pace.fired(bits) && fired(bits, key_bit));
        // the app pulls the key, which lets the next signal out
        let pull = crate::abi::svc::input::Request::NextEvent;
        let _ = input.call_plain::<_, crate::abi::svc::input::Reply>(&pull, &mut [0; crate::abi::msg::MSG_MAX]);
        // nothing watched: stopped, and the key still wakes without the pace
        pace.stop().unwrap();
        os.advance(100_000);
        os.signal_service(id::INPUT);
        let bits = hub.wait_forever().unwrap();
        assert!(fired(bits, key_bit) && !pace.fired(bits));
        assert_eq!(hub.wait(0), Ok(0), "no timer left to wake the idle app");
        pace.close(&mut hub);
        assert!(hub.alloc_bit().is_ok(), "the bit is back");
    }
}
