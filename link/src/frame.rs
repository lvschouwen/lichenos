//! Frame header, channels, CRC-32 and the stateless decoder.
//!
//! Wire header, 22 bytes, all multi-byte fields little endian, never a Rust layout:
//!
//! | off | size | field   | meaning                                                                       |
//! |-----|------|---------|-------------------------------------------------------------------------------|
//! | 0   | 1    | major   | protocol major; the only byte that is a contract across majors                |
//! | 1   | 1    | minor   | protocol minor, informational (a newer minor stays compatible)                |
//! | 2   | 1    | channel | [`Channel`] number                                                            |
//! | 3   | 1    | flags   | reserved, must be 0                                                           |
//! | 4   | 2    | length  | payload bytes, at most [`MAX_PAYLOAD`]                                        |
//! | 6   | 2    | session | 0 during the handshake, else a tag derived from both nonces (staleness, not auth) |
//! | 8   | 4    | seq     | sender's per-direction sequence number of this frame                          |
//! | 12  | 4    | ack     | cumulative: the next sequence number the sender expects from the receiver     |
//! | 16  | 2    | credit  | credits granted to the receiver for `channel`, added to what it holds         |
//! | 18  | 4    | crc     | CRC-32 (IEEE) over bytes 0..18 then the payload                               |
//!
//! Refusal precedence of [`decode`] (the C codec must give the same name): Short, Oversize, LengthMismatch, BadCrc,
//! Version, BadFlags, UnknownChannel. The CRC comes before every field it protects, so a garbled frame is never
//! counted as a version or channel error.

/// Header length in bytes.
pub const HEADER_LEN: usize = 22;
/// Largest frame (header and payload): three 512-byte SDIO blocks.
pub const MAX_FRAME: usize = 1536;
/// Largest payload: exactly one 1514-byte Ethernet frame.
pub const MAX_PAYLOAD: usize = MAX_FRAME - HEADER_LEN;
/// Protocol major spoken by this crate.
pub const VERSION_MAJOR: u8 = 1;
/// Protocol minor spoken by this crate.
/// Minor 1 (#636): QUIESCE, QUIESCE_ACK and ERROR control messages, the control window reserve, heartbeats, and
/// channel 6 never granted. A minor-0 peer is still accepted, but is never sent a minor-1 message.
///
/// Minor 2 (#779): the TIME_REQ and TIME control messages (clock correlation, `timesync`). A minor-1 peer is never
/// sent one: it would refuse the message and see a gap on every later frame.
///
/// Minor 4 (#637): channel 3 (`Lora`) bodies, see `lora`.
///
/// Minor 3 (#870): channel 7 (`Net`, raw Ethernet frames) and one more HELLO credit (channel 7's) after the build id.
/// A HELLO of minor 3 is 2 bytes longer than a minor-2 one, which a minor-2 device refuses in silence. The minor-2
/// HELLO (33 bytes) is therefore frozen and every device accepts it: a host whose HELLO goes unanswered falls back to
/// it (`Link::set_compat`, #899), because the recovery image in the P4's `c6rec` region is not rewritten with the P4.
/// A later minor must not lengthen the HELLO again (add a control message after the handshake instead). Channel 7 is
/// enabled only when both ends' capability bitmaps carry bit 7.
pub const VERSION_MINOR: u8 = 4;
/// First minor that understands the minor-1 control messages and the window reserve.
pub const MINOR_DELTAS: u8 = 1;
/// First minor that understands TIME_REQ and TIME.
pub const MINOR_TIME: u8 = 2;
/// First minor with channel 7 and the extra HELLO credit.
pub const MINOR_NET: u8 = 3;
/// First minor whose channel 3 carries the LoRa bodies of [`crate::lora`] (#637): TX with class and priority, TX_ACK, TX_DONE,
/// RX and the airtime meter's status. The HELLO layout is minor 3's; the bump says what channel 3 means, so the P4 and the
/// C6 are installed as a pair and an old peer never sees a body it cannot parse.
pub const MINOR_LORA: u8 = 4;
/// Number of channels. Numbers are stable and append-only.
pub const CHANNELS: usize = 8;
/// Bytes of the header the CRC covers before the payload (everything but the CRC itself).
const CRC_COVERED: usize = 18;

/// A link channel. Numbers are part of the wire format.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Channel {
    Control = 0,
    Diag = 1,
    Backlight = 2,
    Lora = 3,
    Wifi = 4,
    Hci = 5,
    /// Reserved for the A/B update image channel.
    Image = 6,
    /// Raw Ethernet frames, one per payload (#870); see [`crate::net`].
    Net = 7,
}

impl Channel {
    pub const ALL: [Channel; CHANNELS] = [
        Channel::Control,
        Channel::Diag,
        Channel::Backlight,
        Channel::Lora,
        Channel::Wifi,
        Channel::Hci,
        Channel::Image,
        Channel::Net,
    ];

    pub const fn from_u8(n: u8) -> Option<Channel> {
        match n {
            0 => Some(Channel::Control),
            1 => Some(Channel::Diag),
            2 => Some(Channel::Backlight),
            3 => Some(Channel::Lora),
            4 => Some(Channel::Wifi),
            5 => Some(Channel::Hci),
            6 => Some(Channel::Image),
            7 => Some(Channel::Net),
            _ => None,
        }
    }

    pub const fn index(self) -> usize {
        self as usize
    }

    /// The capability bit of this channel: bit n of the capability bitmap enables channel n.
    pub const fn cap(self) -> u32 {
        1u32 << (self as u32)
    }
}

/// Capability bits that can be granted; others are masked off in the intersection. Channel 6 (`Image`) is reserved
/// for the A/B update image channel and is never granted: its bit stays 0 until a later minor defines it. The bits above
/// the channels' say that an end knows more than its minor promises ([`CAP_BT`]).
pub const KNOWN_CAPS: u32 = ((1u32 << CHANNELS as u32) - 1 - Channel::Image.cap()) | CAP_BT;

/// This end knows BT_SET and BT_STATE (#873), with which a host switches the device's Bluetooth on and off. Whether the
/// device has a Bluetooth controller is another matter: its image offers [`Channel::Hci`] only then. An end that does not
/// know the bit never agrees to it, so it is never sent either message.
pub const CAP_BT: u32 = 1 << 8;
const _: () = assert!(CAP_BT >= 1 << CHANNELS);

/// The channels and messages through which a host puts a radio on air. A device grants them only to a peer that has
/// heartbeats ([`MINOR_DELTAS`]), because only such a peer's silence can be told from its absence.
pub const RADIO_CAPS: u32 =
    Channel::Lora.cap() | Channel::Wifi.cap() | Channel::Hci.cap() | Channel::Net.cap() | CAP_BT;

/// Why a frame was refused. Fieldless so it indexes the counters. Order is append-only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Refusal {
    /// Fewer bytes than a header.
    Short,
    /// The length field exceeds [`MAX_PAYLOAD`] or the agreed frame size.
    Oversize,
    /// The buffer is not exactly header plus length.
    LengthMismatch,
    BadCrc,
    /// Foreign protocol major.
    Version,
    /// Reserved flag bits set.
    BadFlags,
    UnknownChannel,
    /// A known channel that the handshake did not enable.
    ChannelOff,
    /// A session frame while no session is up.
    NotUp,
    /// A session tag that is not the current session (replay from an old nonce).
    StaleSession,
    Duplicate,
    Gap,
    /// An ack that points outside what is in flight.
    BadAck,
    /// Data without a credit, or a grant above the announced maximum.
    CreditOverflow,
    /// More frames in flight than the window.
    WindowOverflow,
    /// A control payload that does not parse.
    BadControl,
    /// A well-formed message that is not allowed here (wrong role, state, direction or handshake fields).
    NotAllowed,
    /// Local, not a peer fault: the caller's reply buffer cannot hold the answer (see `link::REPLY_MIN`).
    ReplyBuffer,
}

impl Refusal {
    pub const COUNT: usize = 18;
}

/// The decoded header of a frame; the length is the payload slice's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub major: u8,
    pub minor: u8,
    pub channel: Channel,
    pub session: u16,
    pub seq: u32,
    pub ack: u32,
    pub credit: u16,
}

/// A frame that passed every stateless check.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Frame<'a> {
    pub header: Header,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EncodeError {
    TooLarge,
    BufferTooSmall,
}

#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // evaluated at compile time: a mistake is a build error
const fn make_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC_TABLE: [u32; 256] = make_table();

#[allow(clippy::indexing_slicing)] // the index is masked to 0..=255
fn crc_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = CRC_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// CRC-32 (IEEE 802.3: reflected, poly 0xEDB88320, init and xorout 0xFFFFFFFF) of `a` followed by `b`.
pub fn crc32(a: &[u8], b: &[u8]) -> u32 {
    !crc_update(crc_update(!0, a), b)
}

fn le16(h: &[u8; HEADER_LEN], o: usize) -> u16 {
    u16::from_le_bytes([h.get(o).copied().unwrap_or(0), h.get(o.wrapping_add(1)).copied().unwrap_or(0)])
}

fn le32(h: &[u8; HEADER_LEN], o: usize) -> u32 {
    let mut a = [0u8; 4];
    for (i, d) in a.iter_mut().enumerate() {
        *d = h.get(o.wrapping_add(i)).copied().unwrap_or(0);
    }
    u32::from_le_bytes(a)
}

/// Writes one frame into `out` and returns its length. Nothing is written on error.
pub fn encode(h: &Header, payload: &[u8], out: &mut [u8]) -> Result<usize, EncodeError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(EncodeError::TooLarge);
    }
    let total = HEADER_LEN.wrapping_add(payload.len());
    let dst = out.get_mut(..total).ok_or(EncodeError::BufferTooSmall)?;
    let (head, body) = dst.split_at_mut(HEADER_LEN);
    let mut raw = [0u8; HEADER_LEN];
    raw[0] = h.major;
    raw[1] = h.minor;
    raw[2] = h.channel as u8;
    raw[3] = 0;
    raw[4..6].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    raw[6..8].copy_from_slice(&h.session.to_le_bytes());
    raw[8..12].copy_from_slice(&h.seq.to_le_bytes());
    raw[12..16].copy_from_slice(&h.ack.to_le_bytes());
    raw[16..18].copy_from_slice(&h.credit.to_le_bytes());
    let crc = crc32(&raw[..CRC_COVERED], payload);
    raw[18..22].copy_from_slice(&crc.to_le_bytes());
    head.copy_from_slice(&raw);
    body.copy_from_slice(payload);
    Ok(total)
}

/// Stateless decode of exactly one frame (the transport trims block padding with [`frame_len`]).
pub fn decode(bytes: &[u8]) -> Result<Frame<'_>, Refusal> {
    let (head, payload) = bytes.split_at_checked(HEADER_LEN).ok_or(Refusal::Short)?;
    let h: &[u8; HEADER_LEN] = head.try_into().map_err(|_| Refusal::Short)?;
    let len = le16(h, 4) as usize;
    if len > MAX_PAYLOAD {
        return Err(Refusal::Oversize);
    }
    if payload.len() != len {
        return Err(Refusal::LengthMismatch);
    }
    if crc32(&h[..CRC_COVERED], payload) != le32(h, 18) {
        return Err(Refusal::BadCrc);
    }
    if h[0] != VERSION_MAJOR {
        return Err(Refusal::Version);
    }
    if h[3] != 0 {
        return Err(Refusal::BadFlags);
    }
    let channel = Channel::from_u8(h[2]).ok_or(Refusal::UnknownChannel)?;
    Ok(Frame {
        header: Header {
            major: h[0],
            minor: h[1],
            channel,
            session: le16(h, 6),
            seq: le32(h, 8),
            ack: le32(h, 12),
            credit: le16(h, 16),
        },
        payload,
    })
}

/// Total frame length announced by the first [`HEADER_LEN`] bytes, for a transport that must trim block padding.
/// The CRC is not checked here; [`decode`] does that.
pub fn frame_len(head: &[u8]) -> Result<usize, Refusal> {
    let h: &[u8; HEADER_LEN] = head.get(..HEADER_LEN).and_then(|s| s.try_into().ok()).ok_or(Refusal::Short)?;
    let len = le16(h, 4) as usize;
    if len > MAX_PAYLOAD {
        return Err(Refusal::Oversize);
    }
    Ok(HEADER_LEN.wrapping_add(len))
}

/// What a frame with a foreign major still tells us once its CRC and length hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Raw {
    pub major: u8,
    pub minor: u8,
    pub channel: u8,
    pub session: u16,
    pub msg_type: Option<u8>,
}

/// Header bytes of a frame whose [`decode`] returned [`Refusal::Version`]: the link answers a foreign-major HELLO
/// with a REFUSE instead of dropping it silently. Only meaningful after the CRC passed.
pub fn peek_raw(bytes: &[u8]) -> Option<Raw> {
    let (head, payload) = bytes.split_at_checked(HEADER_LEN)?;
    let h: &[u8; HEADER_LEN] = head.try_into().ok()?;
    Some(Raw { major: h[0], minor: h[1], channel: h[2], session: le16(h, 6), msg_type: payload.first().copied() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn hdr() -> Header {
        Header { major: VERSION_MAJOR, minor: 0, channel: Channel::Wifi, session: 0x1234, seq: 7, ack: 9, credit: 3 }
    }

    #[test]
    fn crc_check_value() {
        assert_eq!(crc32(b"1234", b"56789"), 0xCBF4_3926);
    }

    #[test]
    fn round_trip() {
        let mut buf = [0u8; MAX_FRAME];
        let n = encode(&hdr(), b"hello", &mut buf).unwrap();
        assert_eq!(n, HEADER_LEN + 5);
        let f = decode(&buf[..n]).unwrap();
        assert_eq!(f.header, hdr());
        assert_eq!(f.payload, b"hello");
        assert_eq!(frame_len(&buf[..n]), Ok(n));
    }

    #[test]
    fn max_payload_fits_and_one_more_does_not() {
        let mut buf = [0u8; MAX_FRAME + 8];
        let big = [0xA5u8; MAX_PAYLOAD];
        let n = encode(&hdr(), &big, &mut buf).unwrap();
        assert_eq!(n, MAX_FRAME);
        assert!(decode(&buf[..n]).is_ok());
        assert_eq!(encode(&hdr(), &[0u8; MAX_PAYLOAD + 1], &mut buf), Err(EncodeError::TooLarge));
        assert_eq!(encode(&hdr(), b"abc", &mut buf[..HEADER_LEN + 2]), Err(EncodeError::BufferTooSmall));
    }

    #[test]
    fn precedence_is_stable() {
        let mut buf = [0u8; 64];
        let n = encode(&hdr(), b"xy", &mut buf).unwrap();
        assert_eq!(decode(&buf[..HEADER_LEN - 1]), Err(Refusal::Short));
        assert_eq!(decode(&buf[..n - 1]), Err(Refusal::LengthMismatch));
        let mut bad = buf;
        bad[3] = 1; // flags set and the CRC now wrong: the CRC is checked first
        assert_eq!(decode(&bad[..n]), Err(Refusal::BadCrc));
        let mut bad = buf;
        bad[18] ^= 1;
        assert_eq!(decode(&bad[..n]), Err(Refusal::BadCrc));
    }

    proptest! {
        #[test]
        fn any_bytes_decode_or_refuse(bytes in proptest::collection::vec(any::<u8>(), 0..1700)) {
            let _ = decode(&bytes);
            let _ = frame_len(&bytes);
            let _ = peek_raw(&bytes);
        }

        #[test]
        fn encode_decode_round_trip(
            ch in 0u8..7, session: u16, seq: u32, ack: u32, credit: u16,
            payload in proptest::collection::vec(any::<u8>(), 0..=MAX_PAYLOAD),
        ) {
            let h = Header { major: VERSION_MAJOR, minor: 9, channel: Channel::from_u8(ch).unwrap(), session, seq, ack, credit };
            let mut buf = [0u8; MAX_FRAME];
            let n = encode(&h, &payload, &mut buf).unwrap();
            let f = decode(&buf[..n]).unwrap();
            prop_assert_eq!(f.header, h);
            prop_assert_eq!(f.payload, &payload[..]);
        }

        #[test]
        fn any_single_bit_flip_is_refused(
            payload in proptest::collection::vec(any::<u8>(), 0..64), bit in 0usize..(8 * (HEADER_LEN + 64)),
        ) {
            let mut buf = [0u8; 128];
            let n = encode(&hdr(), &payload, &mut buf).unwrap();
            let bit = bit % (8 * n);
            buf[bit / 8] ^= 1 << (bit % 8);
            prop_assert!(decode(&buf[..n]).is_err());
        }
    }
}
