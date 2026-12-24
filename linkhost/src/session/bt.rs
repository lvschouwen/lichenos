//! Bluetooth (#873, feature `bt`): the switch (`BT_SET`, `BT_STATE` on the control channel) and the HCI channel (5), one packet
//! waiting each way. The C6 runs the controller only while this session wants it, and says every change with `HostEvent::Bt`.
//!
//! **The slots are shared, and not the session's.** They lie in the kernel's PSRAM ([`BtSlots`], all-zero is empty): the session
//! holds one end and whoever talks HCI the other. A Bluetooth library waits inside its own future, so it cannot borrow the
//! session. Both ends are on one core and take turns, hence the cells.
use super::{ReqError, Session};
use core::cell::Cell;
use lichen_link::{hci, Channel, CAP_BT};

/// The longest HCI packet: a command with all its parameters, its indicator included.
pub const HCI_MAX: usize = 4 + hci::CMD_PARAMS_MAX;
const _: () = assert!(HCI_MAX >= 3 + hci::EVENT_PARAMS_MAX && HCI_MAX >= 5 + hci::ACL_MAX);

/// Packets that crossed, and payloads from the C6 that fit no packet. Never reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BtCounts {
    pub tx: u32,
    pub rx: u32,
    pub bad: u32,
}

const ASK_NONE: u8 = 0;
const ASK_OFF: u8 = 1;
const ASK_ON: u8 = 2;

pub struct BtSlots {
    /// The channel exists in the session that is up.
    live: Cell<bool>,
    ask: Cell<u8>,
    tx: Cell<[u8; HCI_MAX]>,
    tx_len: Cell<usize>,
    rx: Cell<[u8; HCI_MAX]>,
    rx_len: Cell<usize>,
    /// A packet was taken: its credit goes back at the next pass.
    taken: Cell<bool>,
    counts: Cell<BtCounts>,
}

impl Default for BtSlots {
    fn default() -> Self {
        BtSlots::new()
    }
}

/// `src` into the start of `dst`; false, and nothing written, when it does not fit.
#[inline(always)]
fn put(dst: &Cell<[u8; HCI_MAX]>, src: &[u8]) -> bool {
    let dst: &Cell<[u8]> = dst;
    let Some(d) = dst.as_slice_of_cells().get(..src.len()) else { return false };
    d.iter().zip(src).for_each(|(d, s)| d.set(*s));
    true
}

impl BtSlots {
    pub const fn new() -> BtSlots {
        BtSlots {
            live: Cell::new(false),
            ask: Cell::new(ASK_NONE),
            tx: Cell::new([0; HCI_MAX]),
            tx_len: Cell::new(0),
            rx: Cell::new([0; HCI_MAX]),
            rx_len: Cell::new(0),
            taken: Cell::new(false),
            counts: Cell::new(BtCounts { tx: 0, rx: 0, bad: 0 }),
        }
    }

    // This one, `send` and `recv` are inlined where they are used: that may be resident code, and this crate is cold code in the
    // kernel.
    /// Packets can cross: a session is up and its device agreed to the channel.
    #[inline(always)]
    pub fn is_live(&self) -> bool {
        self.live.get()
    }

    pub fn counts(&self) -> BtCounts {
        self.counts.get()
    }

    /// One packet for the controller; `Busy` while the previous one has not left.
    #[inline(always)]
    pub fn send(&self, packet: &[u8]) -> Result<(), ReqError> {
        if self.tx_len.get() != 0 {
            return Err(ReqError::Busy);
        }
        if packet.is_empty() || !put(&self.tx, packet) {
            return Err(ReqError::TooLong);
        }
        self.tx_len.set(packet.len());
        Ok(())
    }

    /// The controller's packet, if one waits, copied to the start of `out`. One that does not fit is dropped.
    #[inline(always)]
    pub fn recv(&self, out: &mut [u8]) -> Option<Result<usize, ReqError>> {
        let n = self.rx_len.replace(0);
        if n == 0 {
            return None;
        }
        self.taken.set(true);
        let rx: &Cell<[u8]> = &self.rx;
        let (Some(d), Some(s)) = (out.get_mut(..n), rx.as_slice_of_cells().get(..n)) else {
            return Some(Err(ReqError::TooLong));
        };
        d.iter_mut().zip(s).for_each(|(d, s)| *d = s.get());
        Some(Ok(n))
    }

    fn count(&self, f: impl FnOnce(&mut BtCounts)) {
        let mut c = self.counts.get();
        f(&mut c);
        self.counts.set(c);
    }

    fn clear(&self) {
        self.live.set(false);
        self.ask.set(ASK_NONE);
        self.tx_len.set(0);
        self.rx_len.set(0);
        self.taken.set(false);
    }

    /// A payload of the HCI channel. True: its credit goes back now. There is one credit, so the place is free unless the C6
    /// ignores the rule; then the packet that waits stays.
    fn received(&self, payload: &[u8]) -> bool {
        let fits = !payload.is_empty() && self.rx_len.get() == 0 && put(&self.rx, payload);
        if fits {
            self.rx_len.set(payload.len());
            self.count(|c| c.rx = c.rx.saturating_add(1));
        } else {
            self.count(|c| c.bad = c.bad.saturating_add(1));
        }
        !fits
    }
}

impl Session {
    /// The device of this session has the switch.
    pub fn bt_known(&self) -> bool {
        self.is_up() && self.link.caps() & CAP_BT != 0
    }

    /// Gives the channel its slots, once.
    pub fn bt_attach(&mut self, slots: &'static BtSlots) {
        if self.bt.is_none() {
            self.bt = Some(slots);
            self.bt_up();
        }
    }

    /// Switches the C6's controller on or off for this session; the newest wish counts, and a packet for the
    /// controller of the last one goes. The answer is a `HostEvent::Bt`.
    /// `Busy` without slots, or when the device does not know the switch.
    pub fn bt_switch(&mut self, on: bool) -> Result<(), ReqError> {
        let b = self.bt.filter(|_| self.bt_known()).ok_or(ReqError::Busy)?;
        b.ask.set(if on { ASK_ON } else { ASK_OFF });
        b.tx_len.set(0);
        Ok(())
    }

    /// The session is up (or the slots just came): whether the channel is there.
    pub(super) fn bt_up(&mut self) {
        if let Some(b) = self.bt {
            b.live.set(self.is_up() && self.link.caps() & Channel::Hci.cap() != 0);
        }
    }

    pub(super) fn bt_reset(&mut self) {
        if let Some(b) = self.bt {
            b.clear();
        }
    }

    /// A payload on the HCI channel; without slots there is nobody to read it. True: the credit goes back now.
    pub(super) fn bt_received(bt: Option<&BtSlots>, payload: &[u8]) -> bool {
        bt.is_none_or(|b| b.received(payload))
    }

    /// Gives the credit of a packet back that was taken since the last pass.
    pub(super) fn bt_credit(&mut self) {
        if self.bt.is_some_and(|b| b.taken.replace(false)) {
            let _ = self.link.grant(Channel::Hci, 1);
        }
    }

    pub(super) fn bt_wants(&self) -> bool {
        self.bt.is_some_and(|b| b.ask.get() != ASK_NONE || b.tx_len.get() != 0)
    }

    pub(super) fn build_bt(&mut self, now: u32) -> bool {
        let Some(b) = self.bt else { return false };
        let ask = b.ask.get();
        if ask != ASK_NONE
            && let Ok(n) = self.link.send_bt_set(ask == ASK_ON, &mut self.tx)
        {
            b.ask.set(ASK_NONE);
            self.commit(n, now);
            return true;
        }
        let len = b.tx_len.get();
        if len != 0 && self.link.may_send(Channel::Hci) {
            let packet = b.tx.get();
            if let Ok(n) = self.link.send(Channel::Hci, packet.get(..len).unwrap_or(&[]), &mut self.tx) {
                b.tx_len.set(0);
                b.count(|c| c.tx = c.tx.saturating_add(1));
                self.commit(n, now);
                return true;
            }
        }
        false
    }
}
