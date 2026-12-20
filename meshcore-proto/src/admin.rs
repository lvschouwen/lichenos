//! Remote administration of a repeater, read-only half: the login (ANON_REQ), the requests (REQ) for status, telemetry and
//! neighbours, and the answers (RESPONSE). Layouts from `Mesh::createDatagram`, `createAnonDatagram`,
//! `BaseChatMesh::sendLogin`/`sendRequest`, and the repeater's `handleLoginReq` and `handleRequest` (examples/simple_repeater).
//!
//! Envelopes, both sealed with the 32-byte secret two nodes share (X25519 over their Ed25519 keys) by the group datagram's
//! cipher and MAC:
//! - REQ and RESPONSE: `dest hash (1) || src hash (1) || MAC (2) || AES blocks`;
//! - ANON_REQ (the login, from a node the repeater does not know yet): `dest hash (1) || sender public key (32) || MAC (2) ||
//!   AES blocks`.
//!
//! Plaintexts: a login is `timestamp (u32 LE) || password`, at most 15 bytes of it (a blank one asks the repeater to look the
//! sender up in its access list); a request is `tag (u32) || type || arguments`; an answer is `tag || body`, the tag being
//! what the request carried (a login's is the repeater's clock). A body is zero padded to the cipher block, so every parser
//! here reads a fixed or self-describing length and ignores the rest. Only reading is here: nothing that changes a setting.
use crate::group::Channel;
use crate::{CIPHER_BLOCK_SIZE, CIPHER_MAC_SIZE, MAX_PACKET_PAYLOAD, PUB_KEY_SIZE};

pub const REQ_GET_STATUS: u8 = 0x01;
pub const REQ_GET_TELEMETRY: u8 = 0x03;
pub const REQ_GET_NEIGHBOURS: u8 = 0x06;
/// The first byte of a login answer's body.
pub const RESP_LOGIN_OK: u8 = 0;
/// The longest password a login carries (the firmware cuts it).
pub const PASSWORD_MAX: usize = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminError {
    /// Cut short, or not addressed the way the layout needs.
    Short,
    /// More than a packet holds.
    TooLong,
    /// The output buffer is too small.
    NoRoom,
    /// The MAC does not fit the secret.
    BadMac,
    /// The body is not the answer asked for (a login code that is not OK, a count that overruns the data).
    Malformed,
}

fn seal_into(secret: &[u8; 32], out: &mut [u8], plain: &[u8]) -> Result<usize, AdminError> {
    Channel::from_key32(secret).encrypt_then_mac(out, plain).map_err(|_| AdminError::NoRoom)
}

fn check_len(head: usize, plain: &[u8]) -> Result<(), AdminError> {
    if head + plain.len() + CIPHER_MAC_SIZE + CIPHER_BLOCK_SIZE - 1 > MAX_PACKET_PAYLOAD {
        return Err(AdminError::TooLong);
    }
    Ok(())
}

/// The payload of a REQ or RESPONSE from `from` to `to` carrying `plain`.
pub fn seal_peer(
    out: &mut [u8; MAX_PACKET_PAYLOAD],
    secret: &[u8; 32],
    from: &[u8; PUB_KEY_SIZE],
    to: &[u8; PUB_KEY_SIZE],
    plain: &[u8],
) -> Result<usize, AdminError> {
    check_len(2, plain)?;
    out[0] = to[0];
    out[1] = from[0];
    Ok(2 + seal_into(secret, &mut out[2..], plain)?)
}

/// The payload of a login (ANON_REQ) from `from` to `to`: our whole public key rides along, the repeater has not met us.
pub fn seal_anon(
    out: &mut [u8; MAX_PACKET_PAYLOAD],
    secret: &[u8; 32],
    from: &[u8; PUB_KEY_SIZE],
    to: &[u8; PUB_KEY_SIZE],
    plain: &[u8],
) -> Result<usize, AdminError> {
    check_len(1 + PUB_KEY_SIZE, plain)?;
    out[0] = to[0];
    out[1..1 + PUB_KEY_SIZE].copy_from_slice(from);
    Ok(1 + PUB_KEY_SIZE + seal_into(secret, &mut out[1 + PUB_KEY_SIZE..], plain)?)
}

/// The two hashes of a REQ or RESPONSE payload: who it is for and who sent it.
pub fn peer_hashes(payload: &[u8]) -> Option<(u8, u8)> {
    match payload {
        [dest, src, _, ..] => Some((*dest, *src)),
        _ => None,
    }
}

/// Opens a REQ or RESPONSE: the plaintext (zero padding included) into `out`; its length.
pub fn open_peer(out: &mut [u8], secret: &[u8; 32], payload: &[u8]) -> Result<usize, AdminError> {
    let sealed = payload.get(2..).ok_or(AdminError::Short)?;
    Channel::from_key32(secret).mac_then_decrypt(out, sealed).map_err(|_| AdminError::BadMac)
}

/// The key a login says it is from and the sealed part, for a node that answers logins (and for the tests).
pub fn parse_anon(payload: &[u8]) -> Result<(u8, [u8; PUB_KEY_SIZE], &[u8]), AdminError> {
    let head = payload.get(..1 + PUB_KEY_SIZE).ok_or(AdminError::Short)?;
    let mut key = [0u8; PUB_KEY_SIZE];
    key.copy_from_slice(&head[1..]);
    Ok((head[0], key, &payload[1 + PUB_KEY_SIZE..]))
}

/// Opens a login with `secret`.
pub fn open_anon(out: &mut [u8], secret: &[u8; 32], payload: &[u8]) -> Result<usize, AdminError> {
    let (_, _, sealed) = parse_anon(payload)?;
    Channel::from_key32(secret).mac_then_decrypt(out, sealed).map_err(|_| AdminError::BadMac)
}

/// The login plaintext: `timestamp || password` (cut at 15 bytes and at a NUL, which ends the firmware's string). The bytes
/// written.
pub fn login_plain(out: &mut [u8], timestamp: u32, password: &str) -> Result<usize, AdminError> {
    let pw = password.as_bytes();
    let pw = &pw[..pw.iter().position(|&b| b == 0).unwrap_or(pw.len()).min(PASSWORD_MAX)];
    let o = out.get_mut(..4 + pw.len()).ok_or(AdminError::NoRoom)?;
    o[..4].copy_from_slice(&timestamp.to_le_bytes());
    o[4..].copy_from_slice(pw);
    Ok(4 + pw.len())
}

/// A request without arguments (status, telemetry): `tag || type || 4 reserved zeros || 4 random bytes` (13 bytes).
pub fn request_plain(out: &mut [u8; 13], tag: u32, req_type: u8, random: [u8; 4]) {
    out[..4].copy_from_slice(&tag.to_le_bytes());
    out[4] = req_type;
    out[5..9].fill(0);
    out[9..].copy_from_slice(&random);
}

/// How a neighbours answer is ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    NewestFirst = 0,
    OldestFirst = 1,
    StrongestFirst = 2,
    WeakestFirst = 3,
}

/// The neighbours request: `tag || 6 || version 0 || count || offset (u16 LE) || order || key prefix length || 4 random
/// bytes` (15 bytes). `count` is how many entries to send from `offset` on, each `prefix_len + 5` bytes.
pub fn neighbours_request_plain(
    out: &mut [u8; 15],
    tag: u32,
    count: u8,
    offset: u16,
    order: Order,
    prefix_len: u8,
    random: [u8; 4],
) {
    out[..4].copy_from_slice(&tag.to_le_bytes());
    out[4] = REQ_GET_NEIGHBOURS;
    out[5] = 0;
    out[6] = count;
    out[7..9].copy_from_slice(&offset.to_le_bytes());
    out[9] = order as u8;
    out[10] = prefix_len;
    out[11..].copy_from_slice(&random);
}

/// An answer: the tag the request carried and the body after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Response<'a> {
    pub tag: u32,
    pub body: &'a [u8],
}

impl<'a> Response<'a> {
    pub fn parse(plain: &'a [u8]) -> Result<Response<'a>, AdminError> {
        let t = plain.get(..4).ok_or(AdminError::Short)?;
        Ok(Response { tag: u32::from_le_bytes([t[0], t[1], t[2], t[3]]), body: &plain[4..] })
    }
}

/// What a repeater says about us after a login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginReply {
    pub is_admin: bool,
    /// The access bits: the low two the role (0 guest, 1 read only, 2 read write, 3 admin).
    pub permissions: u8,
    /// 0 when the repeater is too old to say.
    pub firmware_level: u8,
}

impl LoginReply {
    pub fn parse(body: &[u8]) -> Result<LoginReply, AdminError> {
        match body {
            [RESP_LOGIN_OK, _, admin, perms, _, _, _, _, rest @ ..] => Ok(LoginReply {
                is_admin: *admin != 0,
                permissions: *perms,
                firmware_level: rest.first().copied().unwrap_or(0),
            }),
            [..] if body.len() >= 8 => Err(AdminError::Malformed),
            _ => Err(AdminError::Short),
        }
    }
}

/// Bytes of the statistics answer (`RepeaterStats`).
pub const STATS_LEN: usize = 56;

/// The repeater's statistics (`RepeaterStats` as the firmware memcpys it, little endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub battery_mv: u16,
    pub tx_queue: u16,
    pub noise_floor_dbm: i16,
    pub last_rssi_dbm: i16,
    pub packets_recv: u32,
    pub packets_sent: u32,
    pub air_time_s: u32,
    pub uptime_s: u32,
    pub sent_flood: u32,
    pub sent_direct: u32,
    pub recv_flood: u32,
    pub recv_direct: u32,
    pub err_events: u16,
    pub last_snr_q4: i16,
    pub direct_dups: u16,
    pub flood_dups: u16,
    pub rx_air_time_s: u32,
    pub recv_errors: u32,
}

impl Stats {
    pub fn parse(body: &[u8]) -> Result<Stats, AdminError> {
        let b = body.get(..STATS_LEN).ok_or(AdminError::Short)?;
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let i16_at = |i: usize| i16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Ok(Stats {
            battery_mv: u16_at(0),
            tx_queue: u16_at(2),
            noise_floor_dbm: i16_at(4),
            last_rssi_dbm: i16_at(6),
            packets_recv: u32_at(8),
            packets_sent: u32_at(12),
            air_time_s: u32_at(16),
            uptime_s: u32_at(20),
            sent_flood: u32_at(24),
            sent_direct: u32_at(28),
            recv_flood: u32_at(32),
            recv_direct: u32_at(36),
            err_events: u16_at(40),
            last_snr_q4: i16_at(42),
            direct_dups: u16_at(44),
            flood_dups: u16_at(46),
            rx_air_time_s: u32_at(48),
            recv_errors: u32_at(52),
        })
    }
}

/// A neighbours answer: how many the repeater knows, and the entries it sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Neighbours<'a> {
    pub total: u16,
    pub count: u16,
    prefix_len: usize,
    entries: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Neighbour<'a> {
    /// The first bytes of its public key, as many as the request asked for.
    pub prefix: &'a [u8],
    pub heard_s_ago: u32,
    pub snr_q4: i8,
}

impl<'a> Neighbours<'a> {
    /// `prefix_len` is what the request asked for (the answer does not repeat it).
    pub fn parse(body: &'a [u8], prefix_len: u8) -> Result<Neighbours<'a>, AdminError> {
        let h = body.get(..4).ok_or(AdminError::Short)?;
        let (total, count) = (u16::from_le_bytes([h[0], h[1]]), u16::from_le_bytes([h[2], h[3]]));
        let size = usize::from(prefix_len) + 5;
        let entries = body.get(4..4 + usize::from(count) * size).ok_or(AdminError::Malformed)?;
        Ok(Neighbours { total, count, prefix_len: usize::from(prefix_len), entries })
    }

    pub fn iter(&self) -> impl Iterator<Item = Neighbour<'a>> + '_ {
        let (p, size) = (self.prefix_len, self.prefix_len + 5);
        self.entries.chunks_exact(size).map(move |e| Neighbour {
            prefix: &e[..p],
            heard_s_ago: u32::from_le_bytes([e[p], e[p + 1], e[p + 2], e[p + 3]]),
            snr_q4: e[p + 4] as i8,
        })
    }
}

/// One telemetry value (Cayenne LPP, big endian), in whole units of its encoding: no floats on a badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    /// 0.01 V steps, as millivolts.
    VoltageMv(u32),
    /// 0.1 degree steps.
    TemperatureDeci(i16),
    /// 0.5 % steps.
    HumidityHalfPercent(u8),
    /// 0.1 hPa steps.
    PressureDeciHpa(u16),
    Luminosity(u16),
    /// Degrees in 0.0001 steps, altitude in centimetres.
    Gps {
        lat_e4: i32,
        lon_e4: i32,
        alt_cm: i32,
    },
    /// A type this reader does not interpret, with its raw bytes.
    Other {
        lpp_type: u8,
        data: &'a [u8],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading<'a> {
    pub channel: u8,
    pub value: Value<'a>,
}

/// Bytes of the data of a Cayenne LPP type, None for one this reader cannot step over (the rest is not read).
fn lpp_size(t: u8) -> Option<usize> {
    Some(match t {
        0 | 1 | 102 | 104 | 120 | 142 => 1,
        2 | 3 | 101 | 103 | 115 | 116 | 117 | 121 | 125 | 128 | 132 => 2,
        100 | 118 | 130 | 131 | 133 => 4,
        113 | 134 => 6,
        135 => 3,
        136 => 9,
        _ => return None,
    })
}

fn be_signed(b: &[u8]) -> i32 {
    let v = b.iter().fold(0i32, |a, &x| a << 8 | i32::from(x));
    let bits = 8 * b.len() as u32;
    (v << (32 - bits)) >> (32 - bits)
}

/// The readings of a telemetry answer's body, in order. A pair of zero bytes (the cipher's padding) or a type this reader
/// cannot size ends it.
pub fn telemetry(body: &[u8]) -> impl Iterator<Item = Reading<'_>> + '_ {
    let mut rest = body;
    core::iter::from_fn(move || {
        let (&channel, &t) = (rest.first()?, rest.get(1)?);
        if channel == 0 && t == 0 {
            return None;
        }
        let n = lpp_size(t)?;
        let data = rest.get(2..2 + n)?;
        rest = &rest[2 + n..];
        let unsigned = || data.iter().fold(0u32, |a, &x| a << 8 | u32::from(x));
        let value = match t {
            116 => Value::VoltageMv(unsigned() * 10),
            103 => Value::TemperatureDeci(be_signed(data) as i16),
            104 => Value::HumidityHalfPercent(data[0]),
            115 => Value::PressureDeciHpa(unsigned() as u16),
            101 => Value::Luminosity(unsigned() as u16),
            136 => Value::Gps {
                lat_e4: be_signed(&data[..3]),
                lon_e4: be_signed(&data[3..6]),
                alt_cm: be_signed(&data[6..]),
            },
            _ => Value::Other { lpp_type: t, data },
        };
        Some(Reading { channel, value })
    })
}
