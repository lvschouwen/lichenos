//! The packet as it goes on air: header byte, optional transport codes, path length byte, path, payload. The same bytes
//! as `mesh::Packet::writeTo` and `readFrom` (transport codes little endian, as the firmware's memcpy on ESP32 and nRF).
use crate::{MAX_HASH_SIZE, MAX_PACKET_PAYLOAD, MAX_PATH_SIZE, MAX_TRANS_UNIT};
use sha2::{Digest, Sha256};

pub const ROUTE_TRANSPORT_FLOOD: u8 = 0x00;
pub const ROUTE_FLOOD: u8 = 0x01;
pub const ROUTE_DIRECT: u8 = 0x02;
pub const ROUTE_TRANSPORT_DIRECT: u8 = 0x03;

pub const TYPE_REQ: u8 = 0x00;
pub const TYPE_RESPONSE: u8 = 0x01;
pub const TYPE_TXT_MSG: u8 = 0x02;
pub const TYPE_ACK: u8 = 0x03;
pub const TYPE_ADVERT: u8 = 0x04;
pub const TYPE_GRP_TXT: u8 = 0x05;
pub const TYPE_GRP_DATA: u8 = 0x06;
pub const TYPE_ANON_REQ: u8 = 0x07;
pub const TYPE_PATH: u8 = 0x08;
pub const TYPE_TRACE: u8 = 0x09;
pub const TYPE_MULTIPART: u8 = 0x0A;
pub const TYPE_CONTROL: u8 = 0x0B;
pub const TYPE_RAW_CUSTOM: u8 = 0x0F;

const PH_ROUTE_MASK: u8 = 0x03;
const PH_TYPE_SHIFT: u8 = 2;
const PH_TYPE_MASK: u8 = 0x0F;
const PH_VER_SHIFT: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketError {
    /// Empty, longer than `MAX_TRANS_UNIT`, or cut inside the transport codes, the path length byte or the path.
    Truncated,
    /// A path length byte the format refuses (hash size 4 is reserved; the path is over `MAX_PATH_SIZE`).
    BadPathLen,
    /// More payload than `MAX_PACKET_PAYLOAD`.
    PayloadTooLong,
    /// The output buffer is too small.
    NoRoom,
}

/// Whether a path length byte is valid: bits 0..5 the hash count, bits 6..7 the hash size minus one (size 4 reserved).
pub const fn is_valid_path_len(path_len: u8) -> bool {
    let (count, size) = ((path_len & 63) as usize, (path_len >> 6) as usize + 1);
    size != 4 && count * size <= MAX_PATH_SIZE
}

/// The bytes the path takes for a valid path length byte.
pub const fn path_byte_len(path_len: u8) -> usize {
    (path_len & 63) as usize * ((path_len >> 6) as usize + 1)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub header: u8,
    /// Only on the wire when the route type has transport codes.
    pub transport_codes: [u16; 2],
    pub path_len: u8,
    path: [u8; MAX_PATH_SIZE],
    payload: [u8; MAX_PACKET_PAYLOAD],
    payload_len: usize,
}

impl Packet {
    /// A packet with this header, path length byte, path bytes and payload; the same limits as `read_from`.
    pub fn new(header: u8, path_len: u8, path: &[u8], payload: &[u8]) -> Result<Packet, PacketError> {
        if !is_valid_path_len(path_len) || path.len() != path_byte_len(path_len) {
            return Err(PacketError::BadPathLen);
        }
        if payload.len() > MAX_PACKET_PAYLOAD {
            return Err(PacketError::PayloadTooLong);
        }
        let mut p = Packet {
            header,
            transport_codes: [0; 2],
            path_len,
            path: [0; MAX_PATH_SIZE],
            payload: [0; MAX_PACKET_PAYLOAD],
            payload_len: payload.len(),
        };
        p.path[..path.len()].copy_from_slice(path);
        p.payload[..payload.len()].copy_from_slice(payload);
        Ok(p)
    }

    pub fn route_type(&self) -> u8 {
        self.header & PH_ROUTE_MASK
    }
    pub fn payload_type(&self) -> u8 {
        (self.header >> PH_TYPE_SHIFT) & PH_TYPE_MASK
    }
    pub fn payload_ver(&self) -> u8 {
        self.header >> PH_VER_SHIFT
    }
    pub fn has_transport_codes(&self) -> bool {
        matches!(self.route_type(), ROUTE_TRANSPORT_FLOOD | ROUTE_TRANSPORT_DIRECT)
    }
    pub fn is_flood(&self) -> bool {
        matches!(self.route_type(), ROUTE_FLOOD | ROUTE_TRANSPORT_FLOOD)
    }
    pub fn is_direct(&self) -> bool {
        matches!(self.route_type(), ROUTE_DIRECT | ROUTE_TRANSPORT_DIRECT)
    }
    pub fn path(&self) -> &[u8] {
        &self.path[..path_byte_len(self.path_len)]
    }
    pub fn payload(&self) -> &[u8] {
        &self.payload[..self.payload_len]
    }

    /// Bytes `write_to` produces.
    pub fn raw_len(&self) -> usize {
        2 + path_byte_len(self.path_len) + self.payload_len + if self.has_transport_codes() { 4 } else { 0 }
    }

    /// `mesh::Packet::readFrom`: strict about every length, never reads past `src`.
    pub fn read_from(src: &[u8]) -> Result<Packet, PacketError> {
        if src.is_empty() || src.len() > MAX_TRANS_UNIT {
            return Err(PacketError::Truncated);
        }
        let header = src[0];
        let mut i = 1;
        let mut p = Packet {
            header,
            transport_codes: [0; 2],
            path_len: 0,
            path: [0; MAX_PATH_SIZE],
            payload: [0; MAX_PACKET_PAYLOAD],
            payload_len: 0,
        };
        if p.has_transport_codes() {
            let codes = src.get(i..i + 4).ok_or(PacketError::Truncated)?;
            p.transport_codes = [u16::from_le_bytes([codes[0], codes[1]]), u16::from_le_bytes([codes[2], codes[3]])];
            i += 4;
        }
        p.path_len = *src.get(i).ok_or(PacketError::Truncated)?;
        i += 1;
        if !is_valid_path_len(p.path_len) {
            return Err(PacketError::BadPathLen);
        }
        let n = path_byte_len(p.path_len);
        p.path[..n].copy_from_slice(src.get(i..i + n).ok_or(PacketError::Truncated)?);
        i += n;
        let payload = &src[i..];
        if payload.len() > MAX_PACKET_PAYLOAD {
            return Err(PacketError::PayloadTooLong);
        }
        p.payload[..payload.len()].copy_from_slice(payload);
        p.payload_len = payload.len();
        Ok(p)
    }

    /// `mesh::Packet::writeTo`; the bytes written.
    pub fn write_to(&self, dest: &mut [u8]) -> Result<usize, PacketError> {
        let n = self.raw_len();
        let out = dest.get_mut(..n).ok_or(PacketError::NoRoom)?;
        out[0] = self.header;
        let mut i = 1;
        if self.has_transport_codes() {
            out[i..i + 2].copy_from_slice(&self.transport_codes[0].to_le_bytes());
            out[i + 2..i + 4].copy_from_slice(&self.transport_codes[1].to_le_bytes());
            i += 4;
        }
        out[i] = self.path_len;
        i += 1;
        let pl = path_byte_len(self.path_len);
        out[i..i + pl].copy_from_slice(&self.path[..pl]);
        i += pl;
        out[i..].copy_from_slice(self.payload());
        Ok(n)
    }

    /// `calculatePacketHash`: SHA-256 over the payload type (and, for a TRACE, the path length byte), then the payload,
    /// cut to `MAX_HASH_SIZE`: what the seen-table keys on, so a packet that came back by another route is the same one.
    pub fn hash(&self) -> [u8; MAX_HASH_SIZE] {
        let mut h = Sha256::new();
        let t = self.payload_type();
        h.update([t]);
        if t == TYPE_TRACE {
            h.update([self.path_len]);
        }
        h.update(self.payload());
        let d = h.finalize();
        let mut out = [0u8; MAX_HASH_SIZE];
        out.copy_from_slice(&d[..MAX_HASH_SIZE]);
        out
    }
}
