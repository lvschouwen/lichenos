//! Installing an app package from the card, removing an app (#892) and the trusted publishers (#863, #864): the calls on
//! the system service.
//! The kernel reads, judges and writes; an unknown publisher is asked about at the badge itself, and nothing here can
//! answer that question: there is no call that confirms or adds a publisher. `pkg_install` and
//! `app_remove` need `UPDATE`, `publisher_revoke` needs `SETTINGS_WRITE`; the status and the list are open.
use crate::abi::svc::pkginstall::ID_LEN;
use crate::abi::svc::pkginstall::{PkgReply, PkgRequest};
use crate::os::{Error, Os, Result};
use crate::system::{Label, System};

pub use crate::abi::svc::pkginstall::{Phase, Question, PUBLISHERS_MAX};

/// The install's state; while `phase` is `Asking`, who and what the owner is asked about.
#[derive(Clone, Copy, Debug)]
pub struct PkgStatus {
    pub phase: Phase,
    /// Why the install ended in `Phase::Failed`.
    pub reason: Label,
    pub publisher: [u8; ID_LEN],
    /// The publisher's own claim.
    pub title: Label,
    pub version: Label,
    /// The app's rights; of `Question::MoreRights` only the new ones.
    pub caps: u32,
    pub question: Question,
    /// The memory asked about in bytes (`abi::svc::pkginstall::PkgStatus`), 0 for none beyond what every app has.
    pub heap: u32,
    pub shm: u32,
    /// Service bits that give something without a capability.
    pub services: u32,
}

impl<O: Os> System<O> {
    /// Start installing app `id`'s package from the card: `packages/<id>.pkg`, where a computer puts it, else
    /// `/apps/<id>/app.pkg`. `Ok` only means it started.
    pub fn pkg_install(&mut self, id: &str) -> Result<()> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call_pkg(&PkgRequest::Install { id }, &mut b)? {
            PkgReply::Accepted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// Remove the installed app `id`, with what it kept in the secret service; `Ok` when it is gone. Its data stays, and
    /// so does the version floor. BUSY: it is running; AGAIN: the card is in use, another install or removal is under
    /// way, or an earlier removal that was cut cannot be finished yet. An app whose record is damaged goes completely, floor and record included. Waits for the end (the kernel answers INPROGRESS until then).
    pub fn app_remove(&mut self, id: &str) -> Result<()> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call_pkg(&PkgRequest::Remove { id }, &mut b)? {
            PkgReply::Removed => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    pub fn pkg_status(&mut self) -> Result<PkgStatus> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call_pkg(&PkgRequest::Status, &mut b)? {
            PkgReply::Status(s) => Ok(PkgStatus {
                phase: s.phase,
                reason: Label::new(s.reason),
                publisher: s.publisher,
                title: Label::new(s.title),
                version: Label::new(s.version),
                caps: s.caps,
                question: s.question,
                heap: s.heap,
                shm: s.shm,
                services: s.services,
            }),
            _ => Err(Error::PROTO),
        }
    }

    /// Trusted publisher `index`: its id and how many there are (None past the end).
    pub fn publisher(&mut self, index: u8) -> Result<(u8, Option<[u8; ID_LEN]>)> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call_pkg(&PkgRequest::Publishers { index }, &mut b)? {
            PkgReply::Publisher(p) => Ok((p.count, p.id)),
            _ => Err(Error::PROTO),
        }
    }

    /// Stop trusting publisher `id`. Its installed apps keep launching; its next package asks again. EIO when the
    /// change could not be saved (the publisher is still trusted).
    pub fn publisher_revoke(&mut self, id: [u8; ID_LEN]) -> Result<()> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call_pkg(&PkgRequest::Revoke { id }, &mut b)? {
            PkgReply::Revoked => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::abi::svc::id;
    use crate::abi::svc::pkginstall::{Phase as P, PkgStatus as Wire, Publisher};
    use crate::abi::svc::system::{Reply, Request};
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;

    #[test]
    fn the_package_calls_reach_the_service_and_its_refusals_the_caller() {
        let os = MockOs::new();
        let mut asked = 0;
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::PkgInstall { id: "busy" } => error(&h, crate::abi::err::EBUSY),
                Request::PkgInstall { .. } => reply(&h, &Reply::PkgAccepted, None),
                Request::AppRemove { id: "runs" } => error(&h, crate::abi::err::EBUSY),
                Request::AppRemove { .. } if asked < 2 => {
                    asked += 1;
                    error(&h, crate::abi::err::EINPROGRESS)
                }
                Request::AppRemove { .. } => reply(&h, &Reply::AppRemoved, None),
                Request::PkgStatus => reply(
                    &h,
                    &Reply::PkgStatus(Wire {
                        phase: P::Asking,
                        reason: "",
                        publisher: [3; 8],
                        title: "Tetris",
                        version: "1.0.0",
                        caps: 4,
                        question: Question::Publisher,
                        heap: 0,
                        shm: 0,
                        services: 0,
                    }),
                    None,
                ),
                Request::Publishers { index: 0 } => {
                    reply(&h, &Reply::Publisher(Publisher { count: 1, id: Some([3; 8]) }), None)
                }
                Request::Publishers { .. } => reply(&h, &Reply::Publisher(Publisher { count: 1, id: None }), None),
                Request::PublisherRevoke { id: [9, ..] } => error(&h, crate::abi::err::EIO),
                Request::PublisherRevoke { .. } => reply(&h, &Reply::PublisherRevoked, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = System::connect(&os).unwrap();
        assert_eq!(s.pkg_install("tetris"), Ok(()));
        assert_eq!(s.pkg_install("busy"), Err(Error::BUSY));
        assert_eq!(s.app_remove("tetris"), Ok(()), "asked until the kernel is done");
        assert_eq!(s.app_remove("runs"), Err(Error::BUSY));
        let st = s.pkg_status().unwrap();
        assert_eq!((st.phase, st.title.as_str(), st.version.as_str(), st.caps), (Phase::Asking, "Tetris", "1.0.0", 4));
        assert_eq!(s.publisher(0), Ok((1, Some([3; 8]))));
        assert_eq!(s.publisher(1), Ok((1, None)));
        assert_eq!(s.publisher_revoke([3; 8]), Ok(()));
        assert_eq!(s.publisher_revoke([9; 8]), Err(Error::IO));
    }
}
