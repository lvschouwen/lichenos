//! What Status reads, as one seam: a snapshot where every part is `None` when its service did not answer.
use lichen_sdk::fs::Fs;
use lichen_sdk::net::Net as NetClient;
use lichen_sdk::system::{C6Status, Health, Info, Net, Radio, SyncInfo, System, UpdateStatus, WallTime};
use lichen_sdk::updater::UpdaterStatus;
use lichen_sdk::Os;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    Ready {
        capacity: u64,
    },
    Missing,
    /// A card is there but is not mounted.
    Unreadable,
}

/// One look at the system. `None` is "unavailable": the service is not there, refused, or did not answer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub info: Option<Info>,
    pub health: Option<Health>,
    pub c6: Option<C6Status>,
    pub net: Option<Net>,
    pub radio: Option<Radio>,
    pub update: Option<UpdateStatus>,
    /// The P4 slot update's state and the boot record's slots (#640): the real figures behind "Boot slot" and "Updates".
    pub updater: Option<UpdaterStatus>,
    pub storage: Option<Storage>,
    pub time: Option<WallTime>,
    /// How the time-sync process's last attempt ended (#872).
    pub sync: Option<SyncInfo>,
}

impl Snapshot {
    /// The radio chip stays on its recovery image (#984): Wi-Fi and LoRa are not there.
    pub fn recovery(&self) -> bool {
        self.c6.is_some_and(|c| c.recovery())
    }
}

pub trait Platform {
    /// Reads everything once. Never blocks beyond the service calls, never fails.
    fn snapshot(&mut self) -> Snapshot;
}

/// The real platform over the public SDK clients. A client that could not connect stays `None` and its rows read
/// "unavailable"; connecting is not retried, a restarted service shows up the next time Status starts.
pub struct SdkPlatform<O: Os> {
    system: Option<System<O>>,
    fs: Option<Fs<O>>,
    /// The socket service's own word on addresses (the kernel only knows the radio): `has_ip` comes from here (#770).
    net: Option<NetClient<O>>,
}

impl<O: Os> SdkPlatform<O> {
    pub fn connect(os: O) -> Self {
        SdkPlatform { system: System::connect(os).ok(), fs: Fs::connect(os).ok(), net: NetClient::connect(os).ok() }
    }
}

impl<O: Os> Platform for SdkPlatform<O> {
    fn snapshot(&mut self) -> Snapshot {
        let mut s = Snapshot::default();
        if let Some(sys) = self.system.as_mut() {
            s.info = sys.info().ok();
            s.health = sys.health().ok();
            s.c6 = sys.c6_status().ok();
            s.net = sys.net_status().ok();
            s.radio = sys.radio_status().ok();
            s.update = sys.update_status().ok();
            s.updater = sys.updater_status().ok();
            s.time = sys.time().ok();
            s.sync = sys.time_sync().ok();
        }
        // the radio is up and the net service holds an address: the kernel's `has_ip` is false until it hears from it
        if let (Some(n), Some(c)) = (s.net.as_mut(), self.net.as_mut()) {
            n.has_ip = c.info().is_ok_and(|i| i.has_v4 || i.has_v6);
        }
        s.storage = self.fs.as_mut().and_then(|f| f.card().ok()).map(|c| match c {
            c if !c.present => Storage::Missing,
            c if c.mounted => Storage::Ready { capacity: c.capacity },
            _ => Storage::Unreadable,
        });
        s
    }
}
