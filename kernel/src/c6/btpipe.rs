//! The HCI channel's slots as `lichen_bt`'s pipe (#873, `dev-bt`).
//!
//! Not under `cold`, on purpose: what the library is made of for this pipe (5 KB, bt-hci's command machinery) then stays in resident
//! code. Only a dev image has it, and that one is shorter of KCOLD than of LOAD. The slots' calls are inlined, so nothing
//! here calls into cold code (tools/check_image.py would refuse the image).
use core::task::{Context, Poll};
use lichen_bt::{Pipe, PipeError};
use lichen_link_host::{BtSlots, ReqError};

pub struct Channel(pub &'static BtSlots);

impl Pipe for Channel {
    fn poll_recv(&self, _: &mut Context<'_>, out: &mut [u8]) -> Poll<Result<usize, PipeError>> {
        if !self.0.is_live() {
            return Poll::Ready(Err(PipeError::Down));
        }
        self.0.recv(out).map_or(Poll::Pending, |r| Poll::Ready(r.map_err(|_| PipeError::Oversize)))
    }

    fn poll_send(&self, _: &mut Context<'_>, packet: &[u8]) -> Poll<Result<(), PipeError>> {
        if !self.0.is_live() {
            return Poll::Ready(Err(PipeError::Down));
        }
        match self.0.send(packet) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(ReqError::Busy) => Poll::Pending,
            Err(ReqError::TooLong) => Poll::Ready(Err(PipeError::Oversize)),
        }
    }
}
