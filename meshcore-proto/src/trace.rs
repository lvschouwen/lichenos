//! TRACE: a direct packet that walks a route of repeaters and brings back the signal-to-noise ratio at each hop
//! (`Mesh::createTrace`, `Mesh::onRecvPacket`). The payload is `tag (u32 LE) || auth code (u32 LE) || flags (u8) || route`,
//! the route being the hashes of the nodes to pass, each `1 << (flags & 3)` bytes. The packet is sent `ROUTE_DIRECT` with an
//! empty path; each node on the route whose hash is next appends its SNR (quarter dB, `i8`) to the *path* and forwards it, so
//! the path of a returned trace holds one SNR per hop and the packet is back when the path has as many entries as the route
//! has hashes. Whether a node forwards at all is its own setting (a client does not, a repeater does).
use crate::packet::{Packet, PacketError, ROUTE_DIRECT, TYPE_TRACE};
use crate::MAX_PACKET_PAYLOAD;

pub const HEADER: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceError {
    /// Not a trace payload (shorter than the header, or a route that is not a whole number of hashes).
    Malformed,
    /// The route does not fit one packet.
    TooLong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trace<'a> {
    pub tag: u32,
    pub auth: u32,
    pub flags: u8,
    pub route: &'a [u8],
}

impl<'a> Trace<'a> {
    pub fn parse(payload: &'a [u8]) -> Result<Trace<'a>, TraceError> {
        let head = payload.get(..HEADER).ok_or(TraceError::Malformed)?;
        let t = Trace {
            tag: u32::from_le_bytes([head[0], head[1], head[2], head[3]]),
            auth: u32::from_le_bytes([head[4], head[5], head[6], head[7]]),
            flags: head[8],
            route: &payload[HEADER..],
        };
        if !t.route.len().is_multiple_of(t.hash_size()) {
            return Err(TraceError::Malformed);
        }
        Ok(t)
    }

    /// Bytes per hash of the route.
    pub fn hash_size(&self) -> usize {
        1 << (self.flags & 3)
    }

    /// Nodes on the route.
    pub fn hops(&self) -> usize {
        self.route.len() / self.hash_size()
    }

    /// The hash of hop `i`.
    pub fn hop(&self, i: usize) -> Option<&'a [u8]> {
        let s = self.hash_size();
        self.route.get(i * s..(i + 1) * s)
    }
}

/// The trace to send: `route` is the hashes back to back, each `1 << (flags & 3)` bytes; empty path, direct.
pub fn build(tag: u32, auth: u32, flags: u8, route: &[u8]) -> Result<Packet, TraceError> {
    if HEADER + route.len() > MAX_PACKET_PAYLOAD {
        return Err(TraceError::TooLong);
    }
    let mut payload = [0u8; MAX_PACKET_PAYLOAD];
    payload[..4].copy_from_slice(&tag.to_le_bytes());
    payload[4..8].copy_from_slice(&auth.to_le_bytes());
    payload[8] = flags;
    payload[HEADER..HEADER + route.len()].copy_from_slice(route);
    Trace::parse(&payload[..HEADER + route.len()])?;
    Packet::new(TYPE_TRACE << 2 | ROUTE_DIRECT, 0, &[], &payload[..HEADER + route.len()]).map_err(|e| match e {
        PacketError::PayloadTooLong => TraceError::TooLong,
        _ => TraceError::Malformed,
    })
}

/// A trace that has been all the way along its route and is back: the trace and the SNR (quarter dB) each hop measured.
/// None for any other packet, and for a trace still on its way (fewer SNRs than hops).
pub fn returned(p: &Packet) -> Option<(Trace<'_>, impl Iterator<Item = i8> + '_)> {
    if p.payload_type() != TYPE_TRACE || !p.is_direct() {
        return None;
    }
    let t = Trace::parse(p.payload()).ok()?;
    // the low six bits count the hops measured; the size bits above them describe a flood's hashes and mean nothing here
    // (the firmware compares `path_len` raw only because it never sets them on a trace)
    let measured = usize::from(p.path_len & 63);
    if measured < t.hops() {
        return None;
    }
    Some((t, p.path().iter().take(measured).map(|&b| b as i8)))
}
