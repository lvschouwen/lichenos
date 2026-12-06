//! The versioned service-message header (#624). Every message to or from a service (fs, gfx, input, system, proc)
//! is a 16-byte header and a payload of at most `PAYLOAD_MAX` bytes, both in the `wire` encoding:
//!
//! | offset | type | field                                                                     |
//! |--------|------|---------------------------------------------------------------------------|
//! | 0      | u16  | service id (`svc::*`)                                                     |
//! | 2      | u8   | protocol version of that service (non-zero)                               |
//! | 3      | u8   | kind: 1 request, 2 reply, 3 event                                         |
//! | 4      | u16  | op (per service; a reply carries its request's op)                        |
//! | 6      | u16  | payload length in bytes                                                   |
//! | 8      | u32  | transaction id, chosen by the client, echoed in the reply; 0 in events    |
//! | 12     | i32  | status: 0, or an error code in [-4095, -1] (replies only; payload empty)  |
//!
//! A message is exactly header + payload: the length field must match the bytes received.
use crate::err;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const HEADER_LEN: usize = 16;
/// A whole message (header and payload) is at most this many bytes. It equals today's per-process bounce buffer
/// (`WRITE_MAX`, kernel/src/forward.rs), so a message crosses cores without a new buffer. Bulk data goes in shared
/// memory (`SHM_*`), not in a message.
pub const MSG_MAX: usize = 256;
pub const PAYLOAD_MAX: usize = MSG_MAX - HEADER_LEN;

wire_enum! {
    pub enum Kind {
        Request = 1,
        Reply = 2,
        Event = 3,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub service: u16,
    pub version: u8,
    pub kind: Kind,
    pub op: u16,
    pub len: u16,
    pub txn: u32,
    pub status: i32,
}

impl Header {
    pub fn put(&self, w: &mut Writer) -> WireResult<()> {
        w.u16(self.service)?;
        w.u8(self.version)?;
        self.kind.put(w)?;
        w.u16(self.op)?;
        w.u16(self.len)?;
        w.u32(self.txn)?;
        w.i32(self.status)
    }

    /// Reads and checks the header of a whole received message `buf`; routing (by `service`) can start from this.
    pub fn peek(buf: &[u8]) -> WireResult<Header> {
        if buf.len() > MSG_MAX {
            return Err(WireError::TooLong);
        }
        let mut r = Reader::new(buf);
        let service = r.u16().map_err(|_| WireError::Header)?;
        let version = r.u8().map_err(|_| WireError::Header)?;
        let kind = Kind::get(&mut r).map_err(|_| WireError::Header)?;
        let op = r.u16().map_err(|_| WireError::Header)?;
        let len = r.u16().map_err(|_| WireError::Header)?;
        let txn = r.u32().map_err(|_| WireError::Header)?;
        let status = r.i32().map_err(|_| WireError::Header)?;
        let h = Header { service, version, kind, op, len, txn, status };
        let status_ok = match kind {
            Kind::Reply => status == 0 || (status < 0 && err::is_code(status as isize) && len == 0),
            Kind::Request | Kind::Event => status == 0,
        };
        if service == 0 || version == 0 || !status_ok || len as usize != r.remaining() {
            return Err(WireError::Header);
        }
        Ok(h)
    }
}

/// A service's message body for one kind (its requests, its replies or its events).
pub trait Payload<'a>: Sized {
    const SERVICE: u16;
    const VERSION: u8;
    const KIND: Kind;
    fn op(&self) -> u16;
    fn put(&self, w: &mut Writer) -> WireResult<()>;
    /// Decodes the body of op `op`; must consume `r` completely (the caller checks with `finish`).
    fn get(op: u16, r: &mut Reader<'a>) -> WireResult<Self>;
}

/// Encodes `p` as a whole message into `buf`; returns the message length.
pub fn encode<'a, P: Payload<'a>>(p: &P, txn: u32, buf: &mut [u8]) -> WireResult<usize> {
    let lim = buf.len().min(MSG_MAX);
    let (head, body) = buf[..lim].split_at_mut(HEADER_LEN.min(lim));
    if head.len() < HEADER_LEN {
        return Err(WireError::NoRoom);
    }
    let mut w = Writer::new(body);
    p.put(&mut w)?;
    let len = w.len();
    let txn = if P::KIND == Kind::Event { 0 } else { txn };
    let h =
        Header { service: P::SERVICE, version: P::VERSION, kind: P::KIND, op: p.op(), len: len as u16, txn, status: 0 };
    h.put(&mut Writer::new(head))?;
    Ok(HEADER_LEN + len)
}

/// Encodes an error reply (status `code`, empty payload) to request `req`.
pub fn encode_error(req: &Header, code: isize, buf: &mut [u8]) -> WireResult<usize> {
    if !err::is_code(code) {
        return Err(WireError::BadValue);
    }
    let h = Header { kind: Kind::Reply, len: 0, status: code as i32, ..*req };
    let mut w = Writer::new(buf);
    h.put(&mut w)?;
    Ok(HEADER_LEN)
}

/// Decodes a whole message of payload type `P`. `Err(code)` inside the Ok is an error reply from the server.
pub fn decode<'a, P: Payload<'a>>(buf: &'a [u8]) -> WireResult<(Header, Result<P, i32>)> {
    let h = Header::peek(buf)?;
    if h.service != P::SERVICE || h.kind != P::KIND {
        return Err(WireError::Header);
    }
    if h.version != P::VERSION {
        return Err(WireError::Version);
    }
    if h.kind == Kind::Event && h.txn != 0 {
        return Err(WireError::Header);
    }
    if h.status != 0 {
        return Ok((h, Err(h.status)));
    }
    let mut r = Reader::new(&buf[HEADER_LEN..]);
    let p = P::get(h.op, &mut r)?;
    r.finish()?;
    Ok((h, Ok(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(kind: Kind, len: u16, status: i32) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        Header { service: 3, version: 1, kind, op: 7, len, txn: 9, status }.put(&mut Writer::new(&mut b)).unwrap();
        b
    }

    #[test]
    fn header_layout() {
        let b = hdr(Kind::Reply, 0, -2);
        assert_eq!(b, [3, 0, 1, 2, 7, 0, 0, 0, 9, 0, 0, 0, 0xFE, 0xFF, 0xFF, 0xFF]);
        assert_eq!(Header::peek(&b).unwrap().status, -2);
    }

    #[test]
    fn header_rejects() {
        // length field disagrees with the bytes
        assert_eq!(Header::peek(&hdr(Kind::Request, 1, 0)), Err(WireError::Header));
        // status on a request, a positive status, an error reply with a payload
        assert_eq!(Header::peek(&hdr(Kind::Request, 0, -1)), Err(WireError::Header));
        assert_eq!(Header::peek(&hdr(Kind::Reply, 0, 5)), Err(WireError::Header));
        assert_eq!(Header::peek(&hdr(Kind::Reply, 0, -5000)), Err(WireError::Header));
        let mut b = [0u8; HEADER_LEN + 1];
        b[..HEADER_LEN].copy_from_slice(&hdr(Kind::Reply, 1, -1));
        assert_eq!(Header::peek(&b), Err(WireError::Header));
        // unknown kind, zero service, zero version, short header, over-long message
        let mut k = hdr(Kind::Request, 0, 0);
        k[3] = 4;
        assert_eq!(Header::peek(&k), Err(WireError::Header));
        let mut s = hdr(Kind::Request, 0, 0);
        s[0] = 0;
        assert_eq!(Header::peek(&s), Err(WireError::Header));
        let mut v = hdr(Kind::Request, 0, 0);
        v[2] = 0;
        assert_eq!(Header::peek(&v), Err(WireError::Header));
        assert_eq!(Header::peek(&k[..HEADER_LEN - 1]), Err(WireError::Header));
        assert_eq!(Header::peek(&[0u8; MSG_MAX + 1]), Err(WireError::TooLong));
    }
}
