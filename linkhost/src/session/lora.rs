//! The LoRa channel (channel 3, #637, feature `lora`): the host side of `lichen_link::lora`. One frame waits to go to the
//! C6, one heard frame waits to be taken; the acknowledgements and the meter's status come up as events. Nothing is sent
//! unless the device agreed to the channel in this session, and the class is always ordinary mesh traffic: the bulk class
//! is not reachable from here (the update service would get its own request).
//!
//! **The slots are not the session's.** A frame is 255 bytes each way, and the session lives in the kernel's internal SRAM
//! where every byte counts: the kernel gives it a block of its own PSRAM ([`Slots`], all-zero is empty) with
//! [`Session::lora_attach`], and until then the channel takes nothing (requests are `Busy`, heard frames are dropped), except that a parameter
//! report is kept.
use super::{HostEvent, ReqError, Results, Session, Stats};
use lichen_link::lora::{Class, Event, ParamsRefusal, Prio, RadioMode, RadioParams, Request, BODY_MAX, FRAME_MAX};
use lichen_link::Channel;

/// What the channel holds. All-zero is a valid empty one: the kernel takes it from a zeroed PSRAM block.
pub struct Slots {
    tx: [u8; BODY_MAX],
    tx_len: usize,
    rx: [u8; FRAME_MAX],
    rx_len: usize,
    rx_rssi: i16,
    rx_snr: i8,
}

impl Default for Slots {
    fn default() -> Self {
        Slots::new()
    }
}

impl Slots {
    pub const fn new() -> Slots {
        Slots { tx: [0; BODY_MAX], tx_len: 0, rx: [0; FRAME_MAX], rx_len: 0, rx_rssi: 0, rx_snr: 0 }
    }
}

/// A PARAMS_STATUS kept for the slots' arrival: how the last PARAMS ended and what is in force.
pub(super) type Report = (Result<(), ParamsRefusal>, RadioParams);

/// A heard frame, borrowed from the session's slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard<'a> {
    pub rssi_dbm: i16,
    pub snr_q4: i8,
    pub frame: &'a [u8],
}

impl HostEvent {
    /// The radio service's events: the kernel hands it each of these (#936: the parameter report was once left out).
    pub fn is_lora(&self) -> bool {
        matches!(
            self,
            HostEvent::LoraAck { .. }
                | HostEvent::LoraDone { .. }
                | HostEvent::LoraAirtime(_)
                | HostEvent::LoraParams { .. }
        )
    }
}

impl Session {
    /// The device agreed to the LoRa channel in this session.
    pub fn lora_on(&self) -> bool {
        self.link.caps() & Channel::Lora.cap() != 0
    }

    /// Give the channel its slots, once. Whoever calls keeps no other reference to them. A parameter report that came before
    /// them follows as an event: the device says it once per session, often before the caller has seen the link up (#936).
    pub fn lora_attach(&mut self, slots: &'static mut Slots) {
        if self.lora.is_none() {
            self.lora = Some(slots);
            if let Some((status, params)) = self.lora_early.take() {
                self.res.push(HostEvent::LoraParams { status, params });
            }
        }
    }

    pub fn lora_attached(&self) -> bool {
        self.lora.is_some()
    }

    /// A frame for the radio as ordinary mesh traffic (class 0), with the id the C6 echoes in its answers. `Busy` while the
    /// previous request has not left (or the slots are not attached); refused (`TooLong`) when it is empty or over 255 bytes.
    /// The device decides whether it goes on air.
    pub fn lora_send(&mut self, seq: u16, prio: Prio, frame: &[u8]) -> Result<(), ReqError> {
        let l = self.lora.as_deref_mut().ok_or(ReqError::Busy)?;
        if l.tx_len != 0 {
            return Err(ReqError::Busy);
        }
        let r = Request::Tx { seq, class: Class::Mesh, prio, frame };
        l.tx_len = r.encode(&mut l.tx).ok_or(ReqError::TooLong)?;
        Ok(())
    }

    /// Whether the radio may be used (`Off` or receive; there is no transmit mode). The device starts every session `Off`,
    /// so the caller asserts its mode after each link-up. The answer is `HostEvent::LoraAirtime`.
    pub fn lora_radio(&mut self, mode: RadioMode) -> Result<(), ReqError> {
        let l = self.lora.as_deref_mut().ok_or(ReqError::Busy)?;
        if l.tx_len != 0 {
            return Err(ReqError::Busy);
        }
        l.tx_len = Request::Radio { mode }.encode(&mut l.tx).ok_or(ReqError::TooLong)?;
        Ok(())
    }

    /// Drops a frame, or a receive mode, still waiting to leave: the owner switched the radio off (#952). An off mode or a
    /// parameter body stays.
    pub fn lora_drop_tx(&mut self) {
        if let Some(l) = self.lora.as_deref_mut()
            && let Ok(Request::Tx { .. } | Request::Radio { mode: RadioMode::Rx }) =
                Request::decode(l.tx.get(..l.tx_len).unwrap_or(&[]))
        {
            l.tx_len = 0;
        }
    }

    /// Ask the device for other radio parameters (#936). Only when it said it knows them (a `HostEvent::LoraParams` in this
    /// session): an older device drops the body unread. The answer is `HostEvent::LoraParams`.
    pub fn lora_params(&mut self, params: RadioParams) -> Result<(), ReqError> {
        let l = self.lora.as_deref_mut().ok_or(ReqError::Busy)?;
        if l.tx_len != 0 {
            return Err(ReqError::Busy);
        }
        l.tx_len = Request::Params(params).encode(&mut l.tx).ok_or(ReqError::TooLong)?;
        Ok(())
    }

    /// Ask for the meter's status (the answer is `HostEvent::LoraAirtime`).
    pub fn lora_airtime_req(&mut self) -> Result<(), ReqError> {
        let l = self.lora.as_deref_mut().ok_or(ReqError::Busy)?;
        if l.tx_len != 0 {
            return Err(ReqError::Busy);
        }
        l.tx_len = Request::AirtimeReq.encode(&mut l.tx).ok_or(ReqError::TooLong)?;
        Ok(())
    }

    /// The frame the radio heard, if one waits. `lora_release` frees the slot.
    pub fn lora_take(&self) -> Option<Heard<'_>> {
        let l = self.lora.as_deref()?;
        let frame = l.rx.get(..l.rx_len).filter(|f| !f.is_empty())?;
        Some(Heard { rssi_dbm: l.rx_rssi, snr_q4: l.rx_snr, frame })
    }

    /// The heard frame is taken: the slot and the channel's credit are free again.
    pub fn lora_release(&mut self) {
        if let Some(l) = self.lora.as_deref_mut()
            && l.rx_len != 0
        {
            l.rx_len = 0;
            let _ = self.link.grant(Channel::Lora, 1);
        }
    }

    #[cfg(test)]
    pub(crate) fn lora_reset_for_test(&mut self) {
        self.lora_reset();
    }

    pub(super) fn lora_reset(&mut self) {
        self.lora_early = None;
        if let Some(l) = self.lora.as_deref_mut() {
            l.tx_len = 0;
            l.rx_len = 0;
        }
    }

    pub(super) fn lora_pending(&self) -> bool {
        self.lora.as_deref().is_some_and(|l| l.tx_len != 0)
    }

    /// A request kept for a device that did not agree to the channel goes, so nothing waits on a bus no one polls for.
    pub(super) fn lora_drop_unoffered(&mut self) {
        if !self.lora_on()
            && let Some(l) = self.lora.as_deref_mut()
        {
            l.tx_len = 0;
        }
    }

    pub(super) fn build_lora(&mut self, now: u32) -> bool {
        let Some(l) = self.lora.as_deref_mut() else { return false };
        if l.tx_len != 0 && self.link.may_send(Channel::Lora) {
            let p = l.tx.get(..l.tx_len).unwrap_or(&[]);
            if let Ok(n) = self.link.send(Channel::Lora, p, &mut self.tx) {
                l.tx_len = 0;
                self.stats.lora_tx = self.stats.lora_tx.saturating_add(1);
                self.commit(n, now);
                return true;
            }
        }
        false
    }
}

/// A body from the device. True: the credit goes back now (false for a kept frame): a heard frame is copied into the slot (a second one while
/// it is taken is dropped and counted, the ring above keeps the newest), the rest become events.
pub(super) fn on_body(
    lora: Option<&mut Slots>,
    early: &mut Option<Report>,
    stats: &mut Stats,
    res: &mut Results,
    payload: &[u8],
) -> bool {
    let Some(lora) = lora else {
        // no slots yet: only the parameter report is kept (it does not come again), the credit goes back
        if let Ok(Event::Params { status, params }) = Event::decode(payload) {
            *early = Some((status, params));
            return true;
        }
        stats.lora_dropped = stats.lora_dropped.saturating_add(1);
        return true;
    };
    match Event::decode(payload) {
        Ok(Event::Rx { rssi_dbm, snr_q4, frame }) if lora.rx_len == 0 => {
            if let Some(d) = lora.rx.get_mut(..frame.len()) {
                d.copy_from_slice(frame);
                lora.rx_len = frame.len();
                lora.rx_rssi = rssi_dbm;
                lora.rx_snr = snr_q4;
                stats.lora_rx = stats.lora_rx.saturating_add(1);
                res.push(HostEvent::LoraRx);
                // the one credit stays with the frame until it is taken (`lora_release`): the device queues the next
                return false;
            }
        }
        Ok(Event::Rx { .. }) => stats.lora_dropped = stats.lora_dropped.saturating_add(1),
        Ok(Event::TxAck { seq, status }) => res.push(HostEvent::LoraAck { seq, status }),
        Ok(Event::TxDone { seq, airtime_us }) => res.push(HostEvent::LoraDone { seq, airtime_us }),
        Ok(Event::Airtime(a)) => res.push(HostEvent::LoraAirtime(a)),
        Ok(Event::Params { status, params }) => res.push(HostEvent::LoraParams { status, params }),
        Err(_) => stats.lora_bad = stats.lora_bad.saturating_add(1),
    }
    true
}
