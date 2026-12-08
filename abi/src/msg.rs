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
///
/// Versioning (#624 review M2): a service speaks every protocol version in `VERSION_MIN..=VERSION`
/// (ABI_QUERY(SERVICE_VERSION) reports both). The client puts the version it speaks in the request header, and that
/// version selects the layout both ways: the server decodes the request at it and encodes the reply at it. A server
/// never sends a field or an enum value the client's version does not define (`put` at an older version refuses one
/// with `BadValue`; the server maps it to the nearest value that version has or answers with an error). Decoders stay
/// strict at every version.
pub trait Payload<'a>: Sized {
    const SERVICE: u16;
    const VERSION_MIN: u8;
    const VERSION: u8;
    const KIND: Kind;
    fn op(&self) -> u16;
    /// Encodes the body in protocol version `version` (within the range).
    fn put(&self, version: u8, w: &mut Writer) -> WireResult<()>;
    /// Decodes the body of op `op` at protocol version `version`; must consume `r` completely (the caller checks
    /// with `finish`).
    fn get(op: u16, version: u8, r: &mut Reader<'a>) -> WireResult<Self>;
}

/// Encodes `p` as a whole message at the service's current protocol version; returns the message length.
pub fn encode<'a, P: Payload<'a>>(p: &P, txn: u32, buf: &mut [u8]) -> WireResult<usize> {
    encode_at(p, P::VERSION, txn, buf)
}

/// Encodes `p` at protocol version `version`: a server answers in the request's version (`Header::version`).
pub fn encode_at<'a, P: Payload<'a>>(p: &P, version: u8, txn: u32, buf: &mut [u8]) -> WireResult<usize> {
    if !(P::VERSION_MIN..=P::VERSION).contains(&version) {
        return Err(WireError::Version);
    }
    let lim = buf.len().min(MSG_MAX);
    let (head, body) = buf[..lim].split_at_mut(HEADER_LEN.min(lim));
    if head.len() < HEADER_LEN {
        return Err(WireError::NoRoom);
    }
    let mut w = Writer::new(body);
    p.put(version, &mut w)?;
    let len = w.len();
    let txn = if P::KIND == Kind::Event { 0 } else { txn };
    let h = Header { service: P::SERVICE, version, kind: P::KIND, op: p.op(), len: len as u16, txn, status: 0 };
    h.put(&mut Writer::new(head))?;
    Ok(HEADER_LEN + len)
}

/// Encodes an error reply (status `code`, empty payload) to request `req`.
pub fn encode_error(req: &Header, code: isize, buf: &mut [u8]) -> WireResult<usize> {
    if !err::is_code(code) || req.kind != Kind::Request {
        return Err(WireError::BadValue);
    }
    let h = Header { kind: Kind::Reply, len: 0, status: code as i32, ..*req };
    let mut w = Writer::new(buf);
    h.put(&mut w)?;
    Ok(HEADER_LEN)
}

/// Decodes a whole message of payload type `P` at the version its header names (refused outside the range with
/// `WireError::Version`, which a server answers with ENOTSUP). `Err(code)` inside the Ok is an error reply.
pub fn decode<'a, P: Payload<'a>>(buf: &'a [u8]) -> WireResult<(Header, Result<P, i32>)> {
    let h = Header::peek(buf)?;
    if h.service != P::SERVICE || h.kind != P::KIND {
        return Err(WireError::Header);
    }
    if !(P::VERSION_MIN..=P::VERSION).contains(&h.version) {
        return Err(WireError::Version);
    }
    if h.kind == Kind::Event && h.txn != 0 {
        return Err(WireError::Header);
    }
    if h.status != 0 {
        return Ok((h, Err(h.status)));
    }
    let mut r = Reader::new(&buf[HEADER_LEN..]);
    let p = P::get(h.op, h.version, &mut r)?;
    r.finish()?;
    Ok((h, Ok(p)))
}

/// ABI_QUERY(SERVICE_VERSION)'s answer: min << 8 | cur (non-negative).
pub const fn service_versions(min: u8, cur: u8) -> isize {
    ((min as u32) << 8 | cur as u32) as isize
}

const _: () = assert!(MSG_MAX == crate::WRITE_MAX, "a message must fit the per-process bounce buffer");

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(kind: Kind, len: u16, status: i32) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        Header { service: 3, version: 1, kind, op: 7, len, txn: 9, status }.put(&mut Writer::new(&mut b)).unwrap();
        b
    }

    /// A test service at protocol v2 that still speaks v1: v2 added a field (`b`) and an enum value (`Mode::C`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Demo {
        mode: u8,
        b: u32,
    }
    const MODE_C: u8 = 3;
    impl<'a> Payload<'a> for Demo {
        const SERVICE: u16 = 0x7F00;
        const VERSION_MIN: u8 = 1;
        const VERSION: u8 = 2;
        const KIND: Kind = Kind::Reply;
        fn op(&self) -> u16 {
            1
        }
        fn put(&self, v: u8, w: &mut Writer) -> WireResult<()> {
            if v < 2 && (self.mode == MODE_C || self.b != 0) {
                return Err(WireError::BadValue); // v1 has neither
            }
            w.u8(self.mode)?;
            if v >= 2 {
                w.u32(self.b)?;
            }
            Ok(())
        }
        fn get(op: u16, v: u8, r: &mut Reader<'a>) -> WireResult<Self> {
            if op != 1 {
                return Err(WireError::UnknownOp);
            }
            let mode = r.u8()?;
            if mode == 0 || mode > if v >= 2 { MODE_C } else { 2 } {
                return Err(WireError::BadValue);
            }
            Ok(Demo { mode, b: if v >= 2 { r.u32()? } else { 0 } })
        }
    }

    #[test]
    fn server_answers_in_the_clients_version() {
        // a v1 client's request header says version 1; the v2 server encodes its reply at 1
        let mut buf = [0u8; MSG_MAX];
        let n = encode_at(&Demo { mode: 2, b: 0 }, 1, 5, &mut buf).unwrap();
        assert_eq!(n, HEADER_LEN + 1, "the v1 layout has no field b");
        assert_eq!(buf[2], 1);
        // what a v1-only client decodes: the v1 layout, byte for byte
        let (h, got) = decode::<Demo>(&buf[..n]).unwrap();
        assert_eq!((h.version, got), (1, Ok(Demo { mode: 2, b: 0 })));
        // the server never sends v2-only data to a v1 client
        assert_eq!(encode_at(&Demo { mode: MODE_C, b: 0 }, 1, 5, &mut buf), Err(WireError::BadValue));
        assert_eq!(encode_at(&Demo { mode: 1, b: 7 }, 1, 5, &mut buf), Err(WireError::BadValue));
        // v2 both ways, and versions outside the range
        let n = encode(&Demo { mode: MODE_C, b: 7 }, 5, &mut buf).unwrap();
        assert_eq!(decode::<Demo>(&buf[..n]).unwrap().1, Ok(Demo { mode: MODE_C, b: 7 }));
        assert_eq!(encode_at(&Demo { mode: 1, b: 0 }, 3, 5, &mut buf), Err(WireError::Version));
        assert_eq!(encode_at(&Demo { mode: 1, b: 0 }, 0, 5, &mut buf), Err(WireError::Version));
        buf[2] = 3;
        assert_eq!(decode::<Demo>(&buf[..n]).map(|_| ()), Err(WireError::Version));
        assert_eq!(service_versions(1, 2), 0x0102);
    }

    #[test]
    fn error_reply_only_to_a_request() {
        let mut buf = [0u8; MSG_MAX];
        let req = Header { service: 3, version: 1, kind: Kind::Request, op: 1, len: 0, txn: 4, status: 0 };
        assert_eq!(encode_error(&req, err::EIO, &mut buf), Ok(HEADER_LEN));
        let ev = Header { kind: Kind::Event, txn: 0, ..req };
        assert_eq!(encode_error(&ev, err::EIO, &mut buf), Err(WireError::BadValue));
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
