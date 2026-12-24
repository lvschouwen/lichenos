//! The controller's start-up and advertising, for a caller without a host stack on top.
//!
//! Every operation takes a `limit`: a future that ends when the caller has waited long enough (this library has no clock).
//! It covers the whole operation, a link without credit and a controller that sends without end included.
//!
//! After an error the controller's state is unknown, and after a failed [`Session::advertise`] it may be transmitting.
//! [`Session::start`] again: its reset also ends advertising.
use crate::transport::{HciTransport, Pipe};
use crate::Error;
use bt_hci::cmd::controller_baseband::Reset;
use bt_hci::cmd::info::ReadLocalVersionInformation;
use bt_hci::cmd::le::{LeReadBufferSize, LeSetAdvData, LeSetAdvEnable, LeSetAdvParams};
use bt_hci::cmd::SyncCmd;
use bt_hci::controller::{Controller, ControllerCmdSync, ExternalController};
use bt_hci::event::EventKind;
use bt_hci::param::{AddrKind, AdvChannelMap, AdvFilterPolicy, AdvKind, BdAddr, Duration};
use bt_hci::{ControllerToHostPacket, FixedSizeValue};
use core::future::{poll_fn, Future};
use core::pin::{pin, Pin};
use core::task::Poll;
use lichen_link::hci::{Version, ACL_MAX};

/// The least ACL data length an LE controller may report (Core Vol 4, Part E, 7.8.2).
const ACL_LEAST: u16 = 27;

/// What the controller said about itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Info {
    pub version: Version,
    /// The longest ACL data for the controller: its own word, but never more than the link carries.
    pub acl_len: usize,
    /// ACL packets the controller holds at once, at least one.
    pub acl_count: u8,
}

/// An advertisement nobody can connect to or ask more from: there is no host here to answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Advert<'a> {
    /// Time between two, in units of 625 us; see [`Advert::INTERVAL`].
    pub interval: u16,
    /// The advertising data as it goes on the air, up to [`Advert::DATA_MAX`] bytes.
    pub data: &'a [u8],
}

impl Advert<'_> {
    pub const DATA_MAX: usize = 31;
    /// 20 ms to 10.24 s.
    pub const INTERVAL: core::ops::RangeInclusive<u16> = 0x20..=0x4000;

    fn commands(&self) -> Result<(LeSetAdvParams, LeSetAdvData), Error> {
        let mut data = [0u8; Advert::DATA_MAX];
        let len = u8::try_from(self.data.len()).map_err(|_| Error::Advert)?;
        data.get_mut(..self.data.len()).ok_or(Error::Advert)?.copy_from_slice(self.data);
        if !Advert::INTERVAL.contains(&self.interval) {
            return Err(Error::Advert);
        }
        let every = Duration::from_u16(self.interval);
        let params = LeSetAdvParams::new(
            every,
            every,
            AdvKind::AdvNonconnInd,
            AddrKind::PUBLIC,
            AddrKind::PUBLIC,
            BdAddr::default(),
            AdvChannelMap::ALL,
            AdvFilterPolicy::Unfiltered,
        );
        Ok((params, LeSetAdvData::new(len, data)))
    }
}

/// A controller that answered its start-up. Making one transmits nothing.
pub struct Session<P: Pipe> {
    // one command at a time: every operation takes `&mut self`
    hci: ExternalController<HciTransport<P>, 1>,
    info: Info,
}

impl<P: Pipe> Session<P> {
    /// Resets the controller and reads its version and buffer sizes. What an earlier session left in the pipe is dropped first.
    pub async fn start(pipe: P, limit: impl Future<Output = ()>) -> Result<Self, Error> {
        let transport = HciTransport::new(pipe);
        let mut limit = pin!(limit);
        drain(&transport, limit.as_mut()).await?;
        let hci = ExternalController::new(transport);
        run(&hci, Reset::new(), limit.as_mut()).await?;
        let v = run(&hci, ReadLocalVersionInformation::new(), limit.as_mut()).await?;
        let b = run(&hci, LeReadBufferSize::new(), limit.as_mut()).await?;
        // zero means "shared with the classic buffers", which an LE-only controller does not have
        if b.le_acl_data_packet_length < ACL_LEAST || b.total_num_le_acl_data_packets == 0 {
            return Err(Error::Buffers);
        }
        let info = Info {
            version: Version {
                hci_version: v.hci_version.into_inner(),
                hci_revision: v.hci_subversion,
                lmp_version: v.lmp_version.into_inner(),
                manufacturer: v.company_identifier,
                lmp_subversion: v.lmp_subversion,
            },
            acl_len: usize::from(b.le_acl_data_packet_length).min(ACL_MAX),
            acl_count: b.total_num_le_acl_data_packets,
        };
        Ok(Session { hci, info })
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// Starts advertising: from here on the badge transmits, until [`Session::stop_advertising`] or a reset.
    pub async fn advertise(&mut self, advert: &Advert<'_>, limit: impl Future<Output = ()>) -> Result<(), Error> {
        let (params, data) = advert.commands()?;
        let mut limit = pin!(limit);
        run(&self.hci, params, limit.as_mut()).await?;
        run(&self.hci, data, limit.as_mut()).await?;
        run(&self.hci, LeSetAdvEnable::new(true), limit).await
    }

    pub async fn stop_advertising(&mut self, limit: impl Future<Output = ()>) -> Result<(), Error> {
        run(&self.hci, LeSetAdvEnable::new(false), pin!(limit)).await
    }

    /// Reads between two operations, so that the channel does not fill up. Ends only with an error; may be dropped any time.
    pub async fn watch(&mut self) -> Error {
        read_until_error(&self.hci).await
    }
}

async fn drain<P: Pipe>(t: &HciTransport<P>, mut limit: Pin<&mut impl Future<Output = ()>>) -> Result<(), Error> {
    let mut empty = pin!(t.drain());
    poll_fn(|cx| {
        if let Poll::Ready(r) = empty.as_mut().poll(cx) {
            return Poll::Ready(r);
        }
        limit.as_mut().poll(cx).map(|()| Err(Error::Timeout))
    })
    .await
}

/// Runs one command. bt-hci delivers its answer from the reader, so both run here, and the limit beside them.
async fn run<P: Pipe, C, L>(
    hci: &ExternalController<HciTransport<P>, 1>,
    cmd: C,
    mut limit: Pin<&mut L>,
) -> Result<C::Return, Error>
where
    C: SyncCmd,
    C::Return: FixedSizeValue,
    L: Future<Output = ()>,
{
    let mut answer = pin!(ControllerCmdSync::exec(hci, &cmd));
    let mut reader = pin!(read_until_error(hci));
    poll_fn(|cx| {
        if let Poll::Ready(r) = answer.as_mut().poll(cx) {
            return Poll::Ready(r.map_err(Error::from));
        }
        if let Poll::Ready(e) = reader.as_mut().poll(cx) {
            return Poll::Ready(Err(e));
        }
        // an answer read just now counts, also when the limit has come
        if let Poll::Ready(r) = answer.as_mut().poll(cx) {
            return Poll::Ready(r.map_err(Error::from));
        }
        limit.as_mut().poll(cx).map(|()| Err(Error::Timeout))
    })
    .await
}

/// Events nobody asked for are dropped; a hardware error, and data without a connection, end it.
async fn read_until_error<P: Pipe>(hci: &ExternalController<HciTransport<P>, 1>) -> Error {
    loop {
        let mut buf = match hci.alloc_buf() {
            Ok(buf) => buf,
            Err(e) => return e,
        };
        match hci.read(&mut buf).await {
            Err(e) => return e,
            Ok(ControllerToHostPacket::Event(e)) if e.kind == EventKind::HardwareError => {
                return e.data.first().map_or(Error::Content, |code| Error::Hardware(*code));
            }
            Ok(ControllerToHostPacket::Event(_)) => {}
            Ok(_) => return Error::Content,
        }
    }
}
