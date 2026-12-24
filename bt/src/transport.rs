//! The H4 transport for bt-hci over the link's HCI channel.
//!
//! - Every payload passes `hci::decode` before bt-hci sees it: its length fields must account for every byte.
//! - A packet is taken from or given to the pipe whole, in one poll. A `read` or `write` dropped halfway (a host selects
//!   over them) therefore loses no packet and leaves no half of one.
//! - bt-hci 0.10.1 copies a command's return parameters into a buffer of that command's size and panics when the
//!   controller sent more (`ControllerState::complete`). So only commands whose answer size is known here go out
//!   ([`answer_len`]), and an answer of another size is an error before bt-hci sees it. A slice that needs another command adds it.
use crate::Error;
use bt_hci::cmd::controller_baseband::Reset;
use bt_hci::cmd::info::ReadLocalVersionInformation;
use bt_hci::cmd::le::{LeReadBufferSize, LeSetAdvData, LeSetAdvEnable, LeSetAdvParams};
use bt_hci::cmd::{Cmd, CmdReturnBuf, SyncCmd};
use bt_hci::transport::{PacketKind, PacketToController, PacketToHost, Transport, WithIndicator};
use core::cell::Cell;
use core::future::poll_fn;
use core::task::{Context, Poll};
use lichen_link::hci::{self, event, HciError, Packet};

/// The longest packet either way: a command with all its parameters (indicator, opcode, length, 255 bytes). An event is
/// one byte shorter, ACL data (`hci::ACL_MAX`) three.
pub const PACKET_MAX: usize = 4 + hci::CMD_PARAMS_MAX;
const _: () = assert!(PACKET_MAX >= 5 + hci::ACL_MAX && PACKET_MAX >= 3 + hci::EVENT_PARAMS_MAX);
const _: () = assert!(PACKET_MAX <= lichen_link::frame::MAX_PAYLOAD);

/// Why the pipe took or gave nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PipeError {
    /// No session, or the C6 did not grant the HCI channel (its policy has Bluetooth off).
    Down,
    /// The payload is longer than the buffer; it is dropped.
    Oversize,
}

/// The HCI channel of a link session. Whole payloads only, in order. A call that returns `Pending` has taken nothing and
/// has registered the waker.
pub trait Pipe {
    /// Takes the next payload into `out` and returns its length.
    fn poll_recv(&self, cx: &mut Context<'_>, out: &mut [u8]) -> Poll<Result<usize, PipeError>>;
    /// Gives one payload to the link; `Pending` while the channel has no credit.
    fn poll_send(&self, cx: &mut Context<'_>, payload: &[u8]) -> Poll<Result<(), PipeError>>;
}

/// The return parameters after the status byte that the answer to `opcode` may have; `None`: not a command of ours.
pub fn answer_len(opcode: u16) -> Option<usize> {
    fn of<C: SyncCmd>(opcode: u16) -> Option<usize> {
        (opcode == <C as Cmd>::OPCODE.to_raw()).then_some(<C::ReturnBuf as CmdReturnBuf>::LEN)
    }
    of::<Reset>(opcode)
        .or_else(|| of::<ReadLocalVersionInformation>(opcode))
        .or_else(|| of::<LeReadBufferSize>(opcode))
        .or_else(|| of::<LeSetAdvParams>(opcode))
        .or_else(|| of::<LeSetAdvData>(opcode))
        .or_else(|| of::<LeSetAdvEnable>(opcode))
}

/// Refuses a Command Complete bt-hci would panic on, and one that is not the whole answer. A refusal may be the bare status.
fn check_complete(params: &[u8]) -> Result<(), Error> {
    let [_credits, o0, o1, ret @ ..] = params else { return Err(Error::Content) };
    let opcode = u16::from_le_bytes([*o0, *o1]);
    // opcode 0 answers no command: the controller only hands out command credits
    let ok = match (opcode, answer_len(opcode), ret) {
        (0, _, ret) => ret.is_empty(),
        (_, Some(len), [0, ret @ ..]) => ret.len() == len,
        (_, Some(len), [_refused, ret @ ..]) => ret.len() <= len,
        _ => false,
    };
    ok.then_some(()).ok_or(Error::Answer(opcode))
}

/// Our commands all end with Command Complete. A Command Status can only refuse one; "accepted, still busy" would pass for
/// the answer in bt-hci.
fn check_status(params: &[u8]) -> Result<(), Error> {
    let [status, _credits, o0, o1] = params else { return Err(Error::Content) };
    let opcode = u16::from_le_bytes([*o0, *o1]);
    let ok = opcode == 0 || (*status != 0 && answer_len(opcode).is_some());
    ok.then_some(()).ok_or(Error::Answer(opcode))
}

/// Packets read in a row before the reader lets the rest of its task run: a controller that never stops sending must not
/// keep the caller's limit from being looked at.
const BURST: u8 = 16;

/// bt-hci's transport over the link's HCI channel.
pub struct HciTransport<P> {
    pipe: P,
    burst: Cell<u8>,
}

impl<P: Pipe> HciTransport<P> {
    pub const fn new(pipe: P) -> Self {
        HciTransport { pipe, burst: Cell::new(0) }
    }

    pub fn pipe(&self) -> &P {
        &self.pipe
    }

    /// Drops what an earlier session left in the pipe: its late answer would pass for the answer to a command of this one.
    /// Ends when the pipe is empty; a controller that never stops sending keeps it going, so the caller sets a limit.
    pub async fn drain(&self) -> Result<(), Error> {
        let mut buf = [0u8; PACKET_MAX];
        poll_fn(|cx| {
            for _ in 0..BURST {
                match self.pipe.poll_recv(cx, &mut buf) {
                    Poll::Pending => return Poll::Ready(Ok(())),
                    Poll::Ready(Err(PipeError::Down)) => return Poll::Ready(Err(PipeError::Down.into())),
                    Poll::Ready(Ok(_) | Err(PipeError::Oversize)) => {}
                }
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await
    }

    fn poll_packet(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<Result<usize, PipeError>> {
        if self.burst.get() >= BURST {
            self.burst.set(0);
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let got = self.pipe.poll_recv(cx, buf);
        self.burst.set(if got.is_ready() { self.burst.get().saturating_add(1) } else { 0 });
        got
    }
}

impl<P: Pipe> embedded_io::ErrorType for HciTransport<P> {
    type Error = Error;
}

impl<P: Pipe> Transport for HciTransport<P> {
    async fn read<'a, T: PacketToHost<'a>>(&self, rx: &'a mut [u8]) -> Result<T, Error> {
        let mut buf = [0u8; PACKET_MAX];
        let n = poll_fn(|cx| self.poll_packet(cx, &mut buf)).await?;
        // no await from here on: a packet taken from the pipe always reaches the caller, or is an error
        let payload = buf.get(..n).ok_or(Error::Pipe(PipeError::Oversize))?;
        // Command Complete for opcode 0 only hands out command credits, and bt-hci drops those (it takes them from an answer
        // with a status). As the Command Status that says the same it counts them.
        let credits;
        let payload = match payload {
            [hci::IND_EVENT, event::COMMAND_COMPLETE, 3, n, 0, 0] => {
                credits = [hci::IND_EVENT, event::COMMAND_STATUS, 4, 0, *n, 0, 0];
                credits.as_slice()
            }
            p => p,
        };
        let kind = match hci::decode(payload)? {
            Packet::Event { code, params } => {
                match code {
                    event::COMMAND_COMPLETE => check_complete(params)?,
                    event::COMMAND_STATUS => check_status(params)?,
                    _ => {}
                }
                PacketKind::Event
            }
            Packet::Acl { .. } => PacketKind::AclData,
            Packet::Command { .. } => return Err(Error::Direction),
        };
        let mut body = payload.get(1..).unwrap_or_default();
        T::read_hci(kind, &mut body, rx).map_err(|_| Error::Content)
    }

    async fn write<T: PacketToController>(&self, tx: &T) -> Result<(), Error> {
        let mut buf = [0u8; PACKET_MAX];
        let mut room = buf.as_mut_slice();
        WithIndicator::new(tx).write_hci(&mut room).map_err(|_| HciError::Oversize)?;
        let left = room.len();
        let payload = buf.get(..PACKET_MAX.saturating_sub(left)).unwrap_or_default();
        // the C6 refuses the same packets: said here, the caller learns which one it was
        if let Packet::Command { opcode, .. } = hci::decode(payload)? {
            answer_len(opcode).ok_or(Error::Command(opcode))?;
        }
        poll_fn(|cx| self.pipe.poll_send(cx, payload)).await?;
        Ok(())
    }
}
