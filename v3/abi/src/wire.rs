//! Byte-level wire encoding for service messages and copy-in/copy-out structs (#624).
//!
//! Rules, the same for every layout in this crate: little endian, no padding, fields in declared order, widths
//! fixed (never `usize`, never a Rust layout: host tests run on 64-bit, the badge is RV32). Strings and byte strings
//! are a `u16` length then the bytes. Booleans are one byte, 0 or 1. Decoding is strict: an unknown enum value, a
//! bool other than 0/1, a set reserved bit, invalid UTF-8, an over-long field or a trailing byte is an error. So a
//! decode that succeeds re-encodes to exactly the same bytes (one encoding per value), which the tests check.
use crate::err;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The input ended inside a field.
    Short,
    /// Bytes left over after the last field.
    Trailing,
    /// A length field is over its limit.
    TooLong,
    /// An enum, bool or reserved field holds a value this version does not define.
    BadValue,
    /// A string is not UTF-8 or holds a NUL.
    BadUtf8,
    /// The op is not one this service defines (for this message kind).
    UnknownOp,
    /// The message header does not match: service, kind, status or length.
    Header,
    /// The header's protocol version is not the one this decoder speaks: a server answers ENOTSUP.
    Version,
    /// Encoding: the output buffer is too small.
    NoRoom,
}

impl WireError {
    /// The error code a server replies with (or a library returns) for this failure.
    pub fn errno(self) -> isize {
        match self {
            WireError::UnknownOp | WireError::Version => err::ENOTSUP,
            WireError::NoRoom => err::E2BIG,
            WireError::TooLong => err::E2BIG,
            _ => err::EPROTO,
        }
    }
}

pub type WireResult<T> = Result<T, WireError>;

/// A cursor that reads fixed-width little-endian fields out of a byte slice.
pub struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.b.len() - self.pos
    }
    pub fn raw(&mut self, n: usize) -> WireResult<&'a [u8]> {
        if n > self.remaining() {
            return Err(WireError::Short);
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self) -> WireResult<[u8; N]> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.raw(N)?);
        Ok(a)
    }
    pub fn u8(&mut self) -> WireResult<u8> {
        Ok(self.arr::<1>()?[0])
    }
    pub fn i8(&mut self) -> WireResult<i8> {
        Ok(self.u8()? as i8)
    }
    pub fn u16(&mut self) -> WireResult<u16> {
        Ok(u16::from_le_bytes(self.arr()?))
    }
    pub fn u32(&mut self) -> WireResult<u32> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    pub fn i32(&mut self) -> WireResult<i32> {
        Ok(i32::from_le_bytes(self.arr()?))
    }
    pub fn u64(&mut self) -> WireResult<u64> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    pub fn i64(&mut self) -> WireResult<i64> {
        Ok(i64::from_le_bytes(self.arr()?))
    }
    pub fn bool(&mut self) -> WireResult<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(WireError::BadValue),
        }
    }
    /// A `u16`-length byte string of at most `max` bytes.
    pub fn bytes(&mut self, max: usize) -> WireResult<&'a [u8]> {
        let n = self.u16()? as usize;
        if n > max {
            return Err(WireError::TooLong);
        }
        self.raw(n)
    }
    /// A `u16`-length UTF-8 string of at most `max` bytes, without NUL (C callers pass it on as a C string).
    pub fn str(&mut self, max: usize) -> WireResult<&'a str> {
        let b = self.bytes(max)?;
        if b.contains(&0) {
            return Err(WireError::BadUtf8);
        }
        core::str::from_utf8(b).map_err(|_| WireError::BadUtf8)
    }
    /// A `u32` whose bits outside `allowed` must be clear.
    pub fn flags(&mut self, allowed: u32) -> WireResult<u32> {
        let v = self.u32()?;
        if v & !allowed != 0 {
            return Err(WireError::BadValue);
        }
        Ok(v)
    }
    /// The end of the layout: nothing may follow.
    pub fn finish(&self) -> WireResult<()> {
        if self.remaining() != 0 {
            return Err(WireError::Trailing);
        }
        Ok(())
    }
}

/// A cursor that writes fixed-width little-endian fields into a byte slice.
pub struct Writer<'a> {
    b: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    pub fn new(b: &'a mut [u8]) -> Self {
        Self { b, pos: 0 }
    }
    /// Bytes written so far.
    pub fn len(&self) -> usize {
        self.pos
    }
    pub fn is_empty(&self) -> bool {
        self.pos == 0
    }
    pub fn raw(&mut self, s: &[u8]) -> WireResult<()> {
        if s.len() > self.b.len() - self.pos {
            return Err(WireError::NoRoom);
        }
        self.b[self.pos..self.pos + s.len()].copy_from_slice(s);
        self.pos += s.len();
        Ok(())
    }
    pub fn u8(&mut self, v: u8) -> WireResult<()> {
        self.raw(&[v])
    }
    pub fn i8(&mut self, v: i8) -> WireResult<()> {
        self.u8(v as u8)
    }
    pub fn u16(&mut self, v: u16) -> WireResult<()> {
        self.raw(&v.to_le_bytes())
    }
    pub fn u32(&mut self, v: u32) -> WireResult<()> {
        self.raw(&v.to_le_bytes())
    }
    pub fn i32(&mut self, v: i32) -> WireResult<()> {
        self.raw(&v.to_le_bytes())
    }
    pub fn u64(&mut self, v: u64) -> WireResult<()> {
        self.raw(&v.to_le_bytes())
    }
    pub fn i64(&mut self, v: i64) -> WireResult<()> {
        self.raw(&v.to_le_bytes())
    }
    pub fn bool(&mut self, v: bool) -> WireResult<()> {
        self.u8(v as u8)
    }
    /// The writer refuses what the reader would refuse, so an encoder can never produce a message its peer rejects.
    pub fn bytes(&mut self, s: &[u8], max: usize) -> WireResult<()> {
        if s.len() > max || s.len() > u16::MAX as usize {
            return Err(WireError::TooLong);
        }
        self.u16(s.len() as u16)?;
        self.raw(s)
    }
    pub fn str(&mut self, s: &str, max: usize) -> WireResult<()> {
        if s.as_bytes().contains(&0) {
            return Err(WireError::BadUtf8);
        }
        self.bytes(s.as_bytes(), max)
    }
    pub fn flags(&mut self, v: u32, allowed: u32) -> WireResult<()> {
        if v & !allowed != 0 {
            return Err(WireError::BadValue);
        }
        self.u32(v)
    }
}

/// A one-byte enum on the wire: `from_u8` refuses every value the type does not define.
pub trait WireEnum: Sized + Copy {
    fn to_u8(self) -> u8;
    fn from_u8(v: u8) -> Option<Self>;
    fn get(r: &mut Reader) -> WireResult<Self> {
        Self::from_u8(r.u8()?).ok_or(WireError::BadValue)
    }
    fn put(self, w: &mut Writer) -> WireResult<()> {
        w.u8(self.to_u8())
    }
}

/// Defines a `#[repr(u8)]` enum with its wire numbers and the `WireEnum` impl in one place.
macro_rules! wire_enum {
    ($(#[$m:meta])* pub enum $name:ident { $($(#[$vm:meta])* $v:ident = $n:expr,)+ }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $name { $($(#[$vm])* $v = $n,)+ }
        impl $crate::wire::WireEnum for $name {
            fn to_u8(self) -> u8 {
                self as u8
            }
            fn from_u8(v: u8) -> Option<Self> {
                match v {
                    $($n => Some($name::$v),)+
                    _ => None,
                }
            }
        }
    };
}
pub(crate) use wire_enum;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_endian_and_exact() {
        let mut buf = [0u8; 16];
        let mut w = Writer::new(&mut buf);
        w.u16(0x0102).unwrap();
        w.u32(0x0304_0506).unwrap();
        w.str("ab", 4).unwrap();
        let n = w.len();
        assert_eq!(&buf[..n], &[0x02, 0x01, 0x06, 0x05, 0x04, 0x03, 2, 0, b'a', b'b']);
        let mut r = Reader::new(&buf[..n]);
        assert_eq!(r.u16(), Ok(0x0102));
        assert_eq!(r.u32(), Ok(0x0304_0506));
        assert_eq!(r.str(4), Ok("ab"));
        assert_eq!(r.finish(), Ok(()));
    }

    #[test]
    fn strict_reads() {
        assert_eq!(Reader::new(&[2]).bool(), Err(WireError::BadValue));
        assert_eq!(Reader::new(&[1, 0]).u32(), Err(WireError::Short));
        assert_eq!(Reader::new(&[3, 0, b'a', b'b', b'c']).str(2), Err(WireError::TooLong));
        assert_eq!(Reader::new(&[2, 0, b'a', 0]).str(8), Err(WireError::BadUtf8));
        assert_eq!(Reader::new(&[2, 0, 0xFF, 0xFE]).str(8), Err(WireError::BadUtf8));
        assert_eq!(Reader::new(&[2, 0, 0, 0]).flags(1), Err(WireError::BadValue));
        let r = Reader::new(&[0]);
        assert_eq!(r.finish(), Err(WireError::Trailing));
    }

    #[test]
    fn writer_refuses_what_reader_refuses() {
        let mut buf = [0u8; 8];
        let mut w = Writer::new(&mut buf);
        assert_eq!(w.str("abc", 2), Err(WireError::TooLong));
        assert_eq!(w.str("a\0", 8), Err(WireError::BadUtf8));
        assert_eq!(w.flags(2, 1), Err(WireError::BadValue));
        assert_eq!(w.u64(1), Ok(()));
        assert_eq!(w.u8(1), Err(WireError::NoRoom));
    }
}
