//! Ethernet channel (channel 7, #870): one raw Ethernet frame per payload, 14..=1514 bytes (MTU 1500), no prefix, so
//! the transport can DMA a frame straight into the IP stack's buffer.
//!
//! A payload of 1..=13 bytes is a signal, not a frame (no Ethernet frame is that short):
//!
//! | byte | name   | direction      | meaning                                                                       |
//! |------|--------|----------------|-------------------------------------------------------------------------------|
//! | 0x01 | NOT_UP | device to host | the station is not associated: the frame just sent was dropped; sent at most once per transition |
//!
//! A signal is exactly one byte; anything else short, an empty payload, or an unknown signal byte is a refusal. The
//! device queues about 8 received frames and drops the newest when full (tail drop, never blocking control); a frame
//! the link refuses for missing credit is dropped by the sender, IP retransmits. The channel runs below Wi-Fi
//! control and above diag in the transmit order ([`crate::sched::PRIORITY`]). Both ends refuse a frame whose
//! destination or source address field is shorter than the header; they do not inspect anything else (the IP stack
//! does, this is a transport).

use crate::frame::MAX_PAYLOAD;

/// Shortest Ethernet frame: destination, source, ethertype.
pub const MIN_ETH: usize = 14;
/// Longest frame: header plus 1500 bytes of payload (no FCS).
pub const MAX_ETH: usize = MAX_PAYLOAD;
/// Signal byte: the station is not up.
pub const SIG_NOT_UP: u8 = 1;

/// What a channel-7 payload is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NetMsg<'a> {
    Frame(&'a [u8]),
    NotUp,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NetRefusal {
    Empty,
    /// 2..=13 bytes, or a signal byte with a tail.
    BadSignal,
    UnknownSignal,
    Oversize,
}

/// Classifies a received channel-7 payload.
pub fn decode(payload: &[u8]) -> Result<NetMsg<'_>, NetRefusal> {
    match payload.len() {
        0 => Err(NetRefusal::Empty),
        1 => match payload.first() {
            Some(&SIG_NOT_UP) => Ok(NetMsg::NotUp),
            _ => Err(NetRefusal::UnknownSignal),
        },
        n if n < MIN_ETH => Err(NetRefusal::BadSignal),
        n if n > MAX_ETH => Err(NetRefusal::Oversize),
        _ => Ok(NetMsg::Frame(payload)),
    }
}

/// Checks a frame about to be sent: the payload is the frame itself, so there is nothing to build.
pub fn check_frame(frame: &[u8]) -> Result<(), NetRefusal> {
    match decode(frame)? {
        NetMsg::Frame(_) => Ok(()),
        NetMsg::NotUp => Err(NetRefusal::BadSignal),
    }
}

/// The NOT_UP payload.
pub const NOT_UP: [u8; 1] = [SIG_NOT_UP];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_every_length_class() {
        assert_eq!(decode(&[]), Err(NetRefusal::Empty));
        assert_eq!(decode(&NOT_UP), Ok(NetMsg::NotUp));
        assert_eq!(decode(&[2]), Err(NetRefusal::UnknownSignal));
        assert_eq!(decode(&[1, 0]), Err(NetRefusal::BadSignal));
        assert_eq!(decode(&[0; 13]), Err(NetRefusal::BadSignal));
        assert!(matches!(decode(&[0; 14]), Ok(NetMsg::Frame(f)) if f.len() == 14));
        assert!(matches!(decode(&[0; 1514]), Ok(NetMsg::Frame(_))));
        assert_eq!(decode(&[0; 1515]), Err(NetRefusal::Oversize));
        assert_eq!(check_frame(&NOT_UP), Err(NetRefusal::BadSignal));
        assert_eq!(check_frame(&[0; 60]), Ok(()));
    }
}
