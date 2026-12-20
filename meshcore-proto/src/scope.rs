//! Flood scope (a region, `TransportKey`): the 16-byte key of a region name and the 2-byte transport code a scoped packet
//! carries, so only repeaters that know the region pass it on. The key is SHA-256 of the region name with its `#`, cut to
//! 16 bytes (`TransportKeyStore::getAutoKeyFor`); the code is HMAC-SHA256 over the payload type byte and the payload with
//! that key, its first two bytes as they lie in memory (little endian), 0x0000 and 0xFFFF reserved
//! (`TransportKey::calcTransportCode`). A scoped flood is `ROUTE_TRANSPORT_FLOOD` with `[code, 0]`; a scoped zero-hop is
//! `ROUTE_TRANSPORT_DIRECT` with an empty path (`Mesh::sendFlood` and `sendZeroHop` with transport codes).
use crate::packet::{Packet, ROUTE_DIRECT, ROUTE_FLOOD, ROUTE_TRANSPORT_DIRECT, ROUTE_TRANSPORT_FLOOD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub const SCOPE_KEY_SIZE: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ScopeKey([u8; SCOPE_KEY_SIZE]);

impl core::fmt::Debug for ScopeKey {
    /// A scope key is public (derived from a public name) but not worth printing in full in a log.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ScopeKey({:02x}{:02x}..)", self.0[0], self.0[1])
    }
}

impl ScopeKey {
    pub const fn from_bytes(key: [u8; SCOPE_KEY_SIZE]) -> Self {
        ScopeKey(key)
    }

    /// The key of region `name`, given with or without its leading `#` (`nl-hhw` and `#nl-hhw` are the same region).
    pub fn from_name(name: &str) -> Self {
        let mut h = Sha256::new();
        if !name.starts_with('#') {
            h.update(b"#");
        }
        h.update(name.as_bytes());
        let d = h.finalize();
        let mut key = [0u8; SCOPE_KEY_SIZE];
        key.copy_from_slice(&d[..SCOPE_KEY_SIZE]);
        ScopeKey(key)
    }

    pub fn as_bytes(&self) -> &[u8; SCOPE_KEY_SIZE] {
        &self.0
    }

    /// The transport code for a packet of `payload_type` carrying `payload`.
    pub fn code(&self, payload_type: u8, payload: &[u8]) -> u16 {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(&[payload_type]);
        mac.update(payload);
        let d = mac.finalize().into_bytes();
        match u16::from_le_bytes([d[0], d[1]]) {
            0 => 1,
            0xFFFF => 0xFFFE,
            c => c,
        }
    }
}

impl Packet {
    fn set_route(&mut self, route: u8) {
        self.header = (self.header & !0x03) | route;
    }

    /// Flooded within `scope`: `ROUTE_TRANSPORT_FLOOD` with the scope's code, no path (`sendFlood` with transport codes).
    pub fn into_scoped_flood(mut self, scope: &ScopeKey) -> Packet {
        self.transport_codes = [scope.code(self.payload_type(), self.payload()), 0];
        self.set_route(ROUTE_TRANSPORT_FLOOD);
        self.path_len = 0;
        self
    }

    /// One hop only, within `scope`: `ROUTE_TRANSPORT_DIRECT` with an empty path (`sendZeroHop` with transport codes).
    pub fn into_scoped_zero_hop(mut self, scope: &ScopeKey) -> Packet {
        self.transport_codes = [scope.code(self.payload_type(), self.payload()), 0];
        self.set_route(ROUTE_TRANSPORT_DIRECT);
        self.path_len = 0;
        self
    }

    /// One hop only, unscoped: `ROUTE_DIRECT` with an empty path (`sendZeroHop`).
    pub fn into_zero_hop(mut self) -> Packet {
        self.set_route(ROUTE_DIRECT);
        self.path_len = 0;
        self
    }

    /// Flooded without a scope (`sendFlood`): every repeater passes it on.
    pub fn into_flood(mut self) -> Packet {
        self.set_route(ROUTE_FLOOD);
        self.path_len = 0;
        self
    }
}
