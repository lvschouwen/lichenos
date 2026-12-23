//! The radio service (lora, service 16, #637): MeshCore frames to and from the LoRa radio. An app hands the service a frame
//! and a priority and takes the frames it heard; whether a frame may go on air is the C6's policy (region cap, airplane
//! mode), reported back as a refusal. Sending needs the `LORA` capability (inside the SD ceiling: an ordinary SD app may ask for it, the user approves at install); listening and
//! reading the airtime need none. Choosing the radio preset needs `LORA_CONFIG`, measuring the band (`sweep`) `LORA_SWEEP`.
//!
//! Frames are up to 255 bytes and a message holds 240, so this client sends and receives them in parts; the caller never
//! sees that. Nothing waits: no frame heard is `AGAIN`, a radio that is off `NODEV`, a full transmit queue `BUSY`.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::lora::{Reply, Request, CHUNK, SWEEP_NO_LEVEL, SWEEP_STEPS_MAX};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::lora::{
    Budget, Info, Params, ParamsInfo, ParamsLast, ParamsRefusal, Prio, RadioState, Refusal, SweepLast, SweepRefusal,
    TxState, FRAME_MAX, SWEEP_BW_HZ,
};

/// A frame heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    /// Pass this as `after` next time.
    pub seq: u32,
    /// Frames dropped before this one (the service's queue was full) since the caller's `after`.
    pub lost: u32,
    pub rssi_dbm: i16,
    pub snr_q4: i8,
    pub len: usize,
}

/// The last measurement of the band (#954) and how the last `sweep` ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sweep {
    /// The C6 knows sweeps. False while `info()` says `Ready`: its firmware is too old.
    pub known: bool,
    pub pending: bool,
    pub last: SweepLast,
    /// 0: nothing measured yet; a change: a new measurement. A refusal leaves the last one.
    pub seq: u32,
    /// How long until `sweep` is taken again.
    pub wait_ms: u16,
    /// How long the mesh was not heard for it.
    pub took_ms: u16,
    start_khz: u32,
    step_khz: u16,
    count: usize,
    levels: [u8; SWEEP_STEPS_MAX],
}

impl Sweep {
    /// The carriers measured, in kHz, and the level at each in half dBm (-221 is -110.5 dBm). Every step is there; `None`
    /// is a carrier the radio gave no level for, which is not a quiet one.
    pub fn levels(&self) -> impl ExactSizeIterator<Item = (u32, Option<i16>)> + '_ {
        let at = |(i, v): (usize, &u8)| {
            let level = (*v != SWEEP_NO_LEVEL).then(|| -i16::from(*v));
            (self.start_khz + u32::from(self.step_khz) * i as u32, level)
        };
        self.levels[..self.count].iter().enumerate().map(at)
    }
}

#[derive(Debug)]
pub struct Lora<O: Os = Sys> {
    c: Client<O>,
}

impl<O: Os> Lora<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Lora { c: Client::connect(os, id::LORA, None)? })
    }

    /// The radio's state and the airtime left for ordinary mesh traffic.
    pub fn info(&mut self) -> Result<Info> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Info, &mut b)? {
            Reply::Info(i) => Ok(i),
            _ => Err(Error::PROTO),
        }
    }

    /// Queues `frame` (1..=255 bytes) at `prio`; the id for `tx_status`. Needs `LORA` (`PERM` otherwise).
    pub fn send(&mut self, frame: &[u8], prio: Prio) -> Result<u16> {
        if frame.is_empty() || frame.len() > FRAME_MAX {
            return Err(Error::INVAL);
        }
        let mut off = 0;
        while off < frame.len() {
            let end = frame.len().min(off + CHUNK);
            let req = Request::Tx { prio, total: frame.len() as u8, off: off as u8, part: &frame[off..end] };
            let mut b = [0; MSG_MAX];
            match self.c.call_plain::<_, Reply>(&req, &mut b)? {
                Reply::TxMore if end < frame.len() => off = end,
                Reply::TxQueued { id } if end == frame.len() => return Ok(id),
                _ => return Err(Error::PROTO),
            }
        }
        Err(Error::PROTO)
    }

    /// Asks for other radio parameters (a preset): needs `LORA_CONFIG` (`PERM` otherwise: the preset is for every app and
    /// the next boot). Only queues the request: `NODEV` without the link, `AGAIN` until the C6 has said it knows parameters, `BUSY`
    /// while an earlier request is out. The outcome is in `params()` once `pending` is false; the C6 refuses a channel outside
    /// the band plan and a change while a frame is queued or on air.
    pub fn set_params(&mut self, p: Params) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::SetParams(p), &mut b)? {
            Reply::ParamsQueued => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// The parameters in force, whether the C6 knows parameters at all, and how the last `set_params` ended.
    pub fn params(&mut self) -> Result<ParamsInfo> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::GetParams, &mut b)? {
            Reply::Params(i) => Ok(i),
            _ => Err(Error::PROTO),
        }
    }

    /// Asks for one measurement of the signal level across the band: needs `LORA_SWEEP` (`PERM` otherwise). Receive only, but the
    /// mesh is not heard for about a sixth of a second, so the C6 takes one per 10 s for all apps together (`BUSY` until then;
    /// one already asked for serves this call too). `NODEV` when the radio is off, `IO` when it is faulty, `AGAIN` while it
    /// starts or when the C6 does not know sweeps. The outcome is in `sweep_result()` once `pending` is false.
    pub fn sweep(&mut self) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Sweep, &mut b)? {
            Reply::SweepQueued => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// This app's part of the airtime, and how long until a frame of `len` (1..=255) bytes goes. A kernel that predates
    /// it refuses the call. Needs the right to send, like `send`.
    pub fn budget(&mut self, len: u8) -> Result<Budget> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Budget { len }, &mut b)? {
            Reply::Budget(a) => Ok(a),
            _ => Err(Error::PROTO),
        }
    }

    /// The last measurement, whichever app asked for it, and how the last `sweep` ended.
    pub fn sweep_result(&mut self) -> Result<Sweep> {
        let mut b = [0; MSG_MAX];
        let Reply::Sweep(i) = self.c.call_plain::<_, Reply>(&Request::GetSweep, &mut b)? else {
            return Err(Error::PROTO);
        };
        let mut levels = [0; SWEEP_STEPS_MAX];
        levels[..i.levels.len()].copy_from_slice(i.levels);
        Ok(Sweep {
            known: i.known,
            pending: i.pending,
            last: i.last,
            seq: i.seq,
            wait_ms: i.wait_ms,
            took_ms: i.took_ms,
            start_khz: i.start_khz,
            step_khz: i.step_khz,
            count: i.levels.len(),
            levels,
        })
    }

    /// What became of a queued frame.
    pub fn tx_status(&mut self, id: u16) -> Result<TxState> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::TxStatus { id }, &mut b)? {
            Reply::TxStatus(s) => Ok(s),
            _ => Err(Error::PROTO),
        }
    }

    /// The first frame heard after `after` into `buf`; `AGAIN` when there is none.
    pub fn recv(&mut self, after: u32, buf: &mut [u8; FRAME_MAX]) -> Result<Heard> {
        let mut got = 0usize;
        let mut first: Option<Heard> = None;
        loop {
            let mut b = [0; MSG_MAX];
            let reply = self.c.call_plain::<_, Reply>(&Request::Rx { after, off: got as u8 }, &mut b)?;
            let Reply::Frame { seq, lost, rssi_dbm, snr_q4, total, off, part } = reply else {
                return Err(Error::PROTO);
            };
            let h = Heard { seq, lost, rssi_dbm, snr_q4, len: usize::from(total) };
            // every part must belong to the same frame and continue where the last one ended
            if usize::from(off) != got || first.is_some_and(|f| f != h) {
                return Err(Error::PROTO);
            }
            buf[got..got + part.len()].copy_from_slice(part);
            got += part.len();
            first = Some(h);
            if got == usize::from(total) {
                return Ok(h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::rc::Rc;
    use std::vec::Vec;

    #[test]
    fn a_preset_is_asked_for_and_its_outcome_read_back() {
        let os = MockOs::new();
        let asked: Rc<RefCell<Vec<Params>>> = Rc::default();
        let a2 = asked.clone();
        os.serve(id::LORA, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::SetParams(p) => {
                    a2.borrow_mut().push(p);
                    reply(&h, &Reply::ParamsQueued, None)
                }
                Request::GetParams => reply(
                    &h,
                    &Reply::Params(ParamsInfo {
                        known: true,
                        pending: false,
                        last: ParamsLast::Refused(ParamsRefusal::Band),
                        params: Params { freq_khz: 869_618, bw_hz: 62_500, sf: 7, cr: 5, tx_dbm: 22 },
                    }),
                    None,
                ),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut l = Lora::connect(&os).unwrap();
        let want = Params { freq_khz: 910_525, bw_hz: 62_500, sf: 7, cr: 5, tx_dbm: 22 };
        l.set_params(want).unwrap();
        assert_eq!(asked.borrow().as_slice(), [want]);
        let i = l.params().unwrap();
        assert_eq!((i.known, i.pending, i.last), (true, false, ParamsLast::Refused(ParamsRefusal::Band)));
        assert_eq!(i.params.freq_khz, 869_618, "what is in force, not what was refused");
    }

    #[test]
    fn a_sweep_is_asked_for_and_its_levels_come_with_their_frequencies() {
        let os = MockOs::new();
        os.serve(id::LORA, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Sweep => reply(&h, &Reply::SweepQueued, None),
                Request::GetSweep => reply(
                    &h,
                    &Reply::Sweep(crate::abi::svc::lora::SweepInfo {
                        known: true,
                        pending: false,
                        last: SweepLast::Done,
                        seq: 4,
                        wait_ms: 9_900,
                        took_ms: 96,
                        start_khz: 869_410,
                        step_khz: 10,
                        levels: &[221, 255, 180],
                    }),
                    None,
                ),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut l = Lora::connect(&os).unwrap();
        l.sweep().unwrap();
        let s = l.sweep_result().unwrap();
        assert_eq!((s.known, s.pending, s.last, s.seq, s.wait_ms), (true, false, SweepLast::Done, 4, 9_900));
        let got: Vec<_> = s.levels().collect();
        // the step without a level stays, on its own carrier
        assert_eq!(got, [(869_410, Some(-221)), (869_420, None), (869_430, Some(-180))]);
    }

    #[test]
    fn a_long_frame_goes_in_two_parts_and_the_last_reply_names_it() {
        let os = MockOs::new();
        let parts: Rc<RefCell<Vec<(u8, u8, usize)>>> = Rc::default();
        let p2 = parts.clone();
        os.serve(id::LORA, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let Request::Tx { total, off, part, .. } = req.unwrap() else { return error(&h, crate::abi::err::ENOSYS) };
            p2.borrow_mut().push((total, off, part.len()));
            if usize::from(off) + part.len() == usize::from(total) {
                reply(&h, &Reply::TxQueued { id: 77 }, None)
            } else {
                reply(&h, &Reply::TxMore, None)
            }
        });
        let mut l = Lora::connect(&os).unwrap();
        assert_eq!(l.send(&[9; 255], Prio::Message), Ok(77));
        assert_eq!(*parts.borrow(), [(255, 0, 200), (255, 200, 55)]);
        parts.borrow_mut().clear();
        assert_eq!(l.send(&[1, 2, 3], Prio::Advert), Ok(77));
        assert_eq!(*parts.borrow(), [(3, 0, 3)]);
        assert_eq!(l.send(&[], Prio::Message), Err(Error::INVAL));
        assert_eq!(l.send(&[0; 256], Prio::Message), Err(Error::INVAL));
    }

    #[test]
    fn a_heard_frame_is_put_back_together_from_its_parts() {
        let os = MockOs::new();
        let frame: Vec<u8> = (0..230).map(|i| i as u8).collect();
        let f2 = frame.clone();
        os.serve(id::LORA, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let Request::Rx { after, off } = req.unwrap() else { return error(&h, crate::abi::err::ENOSYS) };
            if after >= 5 {
                return error(&h, crate::abi::err::EAGAIN);
            }
            let end = f2.len().min(usize::from(off) + CHUNK);
            reply(
                &h,
                &Reply::Frame {
                    seq: 5,
                    lost: 2,
                    rssi_dbm: -97,
                    snr_q4: -4,
                    total: 230,
                    off,
                    part: &f2[usize::from(off)..end],
                },
                None,
            )
        });
        let mut l = Lora::connect(&os).unwrap();
        let mut buf = [0u8; FRAME_MAX];
        let h = l.recv(3, &mut buf).unwrap();
        assert_eq!((h.seq, h.lost, h.rssi_dbm, h.snr_q4, h.len), (5, 2, -97, -4, 230));
        assert_eq!(&buf[..230], &frame[..]);
        assert_eq!(l.recv(5, &mut buf), Err(Error::AGAIN));
    }

    #[test]
    fn a_service_that_mixes_frames_or_skips_a_part_is_not_believed() {
        let os = MockOs::new();
        let calls = Rc::new(RefCell::new(0));
        let c2 = calls.clone();
        os.serve(id::LORA, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let Request::Rx { off, .. } = req.unwrap() else { return error(&h, crate::abi::err::ENOSYS) };
            *c2.borrow_mut() += 1;
            // the second part comes from a different frame (another seq)
            let seq = if off == 0 { 1 } else { 2 };
            reply(
                &h,
                &Reply::Frame {
                    seq,
                    lost: 0,
                    rssi_dbm: 0,
                    snr_q4: 0,
                    total: 230,
                    off,
                    part: &[0; 150][..if off == 0 { 150 } else { 80 }],
                },
                None,
            )
        });
        let mut l = Lora::connect(&os).unwrap();
        assert_eq!(l.recv(0, &mut [0u8; FRAME_MAX]), Err(Error::PROTO));
    }

    #[test]
    fn the_refusals_are_the_errnos_the_service_gave_and_info_is_typed() {
        let os = MockOs::new();
        os.serve(id::LORA, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Info => reply(
                    &h,
                    &Reply::Info(Info {
                        state: RadioState::Ready,
                        region_cap_pm: 100,
                        window_s: 3600,
                        used_ms: 5,
                        left_ms: 35_995,
                    }),
                    None,
                ),
                Request::Tx { .. } => error(&h, crate::abi::err::EPERM),
                Request::TxStatus { .. } => reply(&h, &Reply::TxStatus(TxState::Refused(Refusal::Airtime)), None),
                Request::Rx { .. } => error(&h, crate::abi::err::ENODEV),
                Request::SetParams(_)
                | Request::GetParams
                | Request::Sweep
                | Request::GetSweep
                | Request::Budget { .. } => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut l = Lora::connect(&os).unwrap();
        assert_eq!(l.info().unwrap().left_ms, 35_995);
        assert_eq!(l.send(&[1], Prio::Message), Err(Error::PERM));
        assert_eq!(l.tx_status(1), Ok(TxState::Refused(Refusal::Airtime)));
        assert_eq!(l.recv(0, &mut [0u8; FRAME_MAX]), Err(Error::NODEV));
    }
}
