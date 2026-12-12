//! What the Updater reads and does, as one seam: the system service's updater ops and the restart.
use lichen_sdk::system::{PowerOp, System};
use lichen_sdk::updater::UpdaterStatus;
use lichen_sdk::{Error, Os};

/// The files an install reads from the card (ui-standard 11: the screen names them, there is no file picker).
pub const MANIFEST: &str = "/update/manifest.sig";
pub const IMAGE: &str = "/update/p4.bin";
pub const C6_BUNDLE: &str = "/update/c6.bundle";

pub trait Platform {
    /// Where the update stands now; `None` when the service did not answer (not there, or no update path).
    fn status(&mut self) -> Option<UpdaterStatus>;
    /// Start the install of the three card files.
    fn install(&mut self) -> Result<(), Error>;
    fn abort(&mut self) -> Result<(), Error>;
    fn restart(&mut self) -> Result<(), Error>;
}

/// The real platform over the SDK's system client.
pub struct SdkPlatform<O: Os> {
    system: Option<System<O>>,
}

impl<O: Os> SdkPlatform<O> {
    pub fn connect(os: O) -> Self {
        SdkPlatform { system: System::connect(os).ok() }
    }
    fn sys(&mut self) -> Result<&mut System<O>, Error> {
        self.system.as_mut().ok_or(Error::NODEV)
    }
}

impl<O: Os> Platform for SdkPlatform<O> {
    fn status(&mut self) -> Option<UpdaterStatus> {
        self.system.as_mut()?.updater_status().ok()
    }
    fn install(&mut self) -> Result<(), Error> {
        self.sys()?.updater_install(MANIFEST, IMAGE, C6_BUNDLE)
    }
    fn abort(&mut self) -> Result<(), Error> {
        self.sys()?.updater_abort()
    }
    fn restart(&mut self) -> Result<(), Error> {
        self.sys()?.power(PowerOp::Reboot)
    }
}
