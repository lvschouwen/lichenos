//! The Wi-Fi page's real port: the system service's Wi-Fi ops, the net service's addresses and the app secret service, each
//! connected on its own so a missing one costs only its part (no secret service: the network is not remembered; no net
//! service: no addresses).
use crate::wifi::{Addresses, PortError, Saved, WifiPort};
use lichen_sdk::net::Net;
use lichen_sdk::secret::{Persist, Secret};
use lichen_sdk::system::{System, WifiNetwork, WifiStatus, WIFI_PSK_MAX, WIFI_SSID_MAX};
use lichen_sdk::{Os, Result};

/// The secret service's key for the one remembered network.
pub const SAVED_KEY: &str = "wifi.saved";

pub struct SystemPort<O: Os> {
    system: Option<System<O>>,
    net: Option<Net<O>>,
    secret: Option<Secret<O>>,
}

impl<O: Os> SystemPort<O> {
    pub fn connect(os: O) -> Self {
        SystemPort { system: System::connect(os).ok(), net: Net::connect(os).ok(), secret: Secret::connect(os).ok() }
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
    fn recall(&mut self) -> Option<Saved> {
        let mut rec = [0u8; 1 + WIFI_SSID_MAX + WIFI_PSK_MAX];
        let n = self.secret.as_mut()?.get(SAVED_KEY, &mut rec).ok()?;
        let saved = rec.get(..n).and_then(Saved::from_record);
        lichen_sdk::abi::wipe(&mut rec);
        saved
    }
    fn keep(&mut self, saved: &Saved) -> bool {
        let mut rec = [0u8; 1 + WIFI_SSID_MAX + WIFI_PSK_MAX];
        let n = saved.to_record(&mut rec);
        let ok = self.secret.as_mut().is_some_and(|s| s.put(SAVED_KEY, &rec[..n], Persist::Session).is_ok());
        lichen_sdk::abi::wipe(&mut rec);
        ok
    }
    fn forget(&mut self) {
        if let Some(s) = self.secret.as_mut() {
            let _ = s.delete(SAVED_KEY);
        }
    }
}
