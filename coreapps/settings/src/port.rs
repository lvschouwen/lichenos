//! The Wi-Fi page's real port: the system service's Wi-Fi ops (scan, join, the saved networks) and the net service's
//! addresses, each connected on its own so a missing one costs only its part (no net service: no addresses).
use crate::wifi::{Addresses, PortError, WifiPort};
use lichen_sdk::net::Net;
use lichen_sdk::system::{SavedNetwork, System, WifiNetwork, WifiStatus};
use lichen_sdk::{Os, Result};

pub struct SystemPort<O: Os> {
    system: Option<System<O>>,
    net: Option<Net<O>>,
}

impl<O: Os> SystemPort<O> {
    pub fn connect(os: O) -> Self {
        SystemPort { system: System::connect(os).ok(), net: Net::connect(os).ok() }
    }

    fn sys(&mut self) -> core::result::Result<&mut System<O>, PortError> {
        self.system.as_mut().ok_or(PortError::Unavailable)
    }
}

fn map<T>(r: Result<T>) -> core::result::Result<T, PortError> {
    r.map_err(PortError::from)
}

impl<O: Os> WifiPort for SystemPort<O> {
    fn scan(&mut self) -> core::result::Result<(), PortError> {
        map(self.sys()?.wifi_scan())
    }
    fn status(&mut self) -> core::result::Result<WifiStatus, PortError> {
        map(self.sys()?.wifi_status())
    }
    fn network(&mut self, index: u8) -> core::result::Result<Option<WifiNetwork>, PortError> {
        map(self.sys()?.wifi_ap(index))
    }
    fn join(&mut self, ssid: &[u8], psk: &[u8]) -> core::result::Result<(), PortError> {
        map(self.sys()?.wifi_join(ssid, psk))
    }
    fn leave(&mut self) -> core::result::Result<(), PortError> {
        map(self.sys()?.wifi_leave())
    }
    fn addresses(&mut self) -> Addresses {
        let Some(a) = self.net.as_mut().and_then(|n| n.addrs().ok()) else { return Addresses::default() };
        Addresses { v4: a.ipv4, v6: a.global6.map(|(a, _)| a).or(a.link_local) }
    }
    fn saved(&mut self, index: u8) -> core::result::Result<Option<SavedNetwork>, PortError> {
        map(self.sys()?.wifi_saved(index))
    }
    fn forget(&mut self, ssid: &[u8]) -> core::result::Result<(), PortError> {
        map(self.sys()?.wifi_forget(ssid))
    }
    fn join_saved(&mut self, ssid: &[u8]) -> core::result::Result<(), PortError> {
        map(self.sys()?.wifi_join_saved(ssid))
    }
}
