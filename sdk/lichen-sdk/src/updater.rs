//! The updater's calls on the system service (#640): where the P4 slot update is, the boot record's slots, and the
//! install of a signed update and its C6 pair from three files on the card. The kernel verifies and writes; this only
//! asks and reports (`lichen_abi::svc::updater`). Install and abort need `UPDATE`, which only a system app holds.
use crate::abi::svc::system::{Reply, Request};
use crate::abi::svc::updater::Install;
use crate::os::{Error, Os, Result};
use crate::system::{Label, System};

pub use crate::abi::svc::updater::{Phase, SlotState, NO_SLOT, PATH_MAX, REASON_MAX};

/// `abi::svc::updater::Status` with an owned reason.
#[derive(Clone, Copy, Debug)]
pub struct UpdaterStatus {
    pub phase: Phase,
    /// The running slot (0 = a, 1 = b), `NO_SLOT` when unknown.
    pub slot: u8,
    pub version: u32,
    pub running: SlotState,
    pub other: SlotState,
    pub preferred: u8,
    pub c6_fw: u32,
    /// How much of the P4 image is written, in permille.
    pub progress: u16,
    /// Why the last install ended in `Phase::Failed`, empty otherwise.
    pub reason: Label,
}

impl<O: Os> System<O> {
    pub fn updater_status(&mut self) -> Result<UpdaterStatus> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call(&Request::UpdaterStatus, &mut b)? {
            Reply::UpdaterStatus(s) => Ok(UpdaterStatus {
                phase: s.phase,
                slot: s.slot,
                version: s.version,
                running: s.running,
                other: s.other,
                preferred: s.preferred,
                c6_fw: s.c6_fw,
                progress: s.progress,
                reason: Label::new(s.reason),
            }),
            _ => Err(Error::PROTO),
        }
    }

    /// Starts installing the signed manifest, the P4 image and the C6 bundle at these card paths. `Ok` only means it
    /// started: EBUSY while an update runs, ENODEV without the card service, EINVAL for a bad path. The manifest's
    /// verdict and the rest arrive through `updater_status`.
    pub fn updater_install(&mut self, manifest: &str, image: &str, c6: &str) -> Result<()> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call(&Request::UpdaterInstall(Install { manifest, image, c6 }), &mut b)? {
            Reply::UpdaterAccepted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// Ends the running install; ENOENT when none runs.
    pub fn updater_abort(&mut self) -> Result<()> {
        let mut b = [0; crate::abi::msg::MSG_MAX];
        match self.call(&Request::UpdaterAbort, &mut b)? {
            Reply::UpdaterAborted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::abi::svc::id;
    use crate::abi::svc::updater::Status;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;

    #[test]
    fn status_install_abort_and_the_refusals_reach_the_caller() {
        let os = MockOs::new();
        os.serve(id::SYSTEM, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::UpdaterStatus => reply(
                    &h,
                    &Reply::UpdaterStatus(Status {
                        phase: Phase::Failed,
                        slot: 1,
                        version: 4,
                        running: SlotState::Good,
                        other: SlotState::Empty,
                        preferred: 1,
                        c6_fw: 0,
                        progress: 250,
                        reason: "sig_rollback",
                    }),
                    None,
                ),
                Request::UpdaterInstall(i) if i.image == "/u/busy" => error(&h, crate::abi::err::EBUSY),
                Request::UpdaterInstall(_) => reply(&h, &Reply::UpdaterAccepted, None),
                Request::UpdaterAbort => error(&h, crate::abi::err::ENOENT),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = System::connect(&os).unwrap();
        let st = s.updater_status().unwrap();
        assert_eq!((st.phase, st.slot, st.version, st.progress), (Phase::Failed, 1, 4, 250));
        assert_eq!(st.reason.as_str(), "sig_rollback");
        assert_eq!(s.updater_install("/u/m", "/u/p4", "/u/c6"), Ok(()));
        assert_eq!(s.updater_install("/u/m", "/u/busy", "/u/c6"), Err(Error::BUSY));
        assert_eq!(s.updater_abort(), Err(Error::NOENT));
    }
}
