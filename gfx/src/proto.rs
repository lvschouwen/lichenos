//! The client <-> gfx surface protocol (#632a). Pure logic: encoding, decoding and boundary validation of the
//! messages an app sends the gfx system process and gets back. The transport (IPC, #625b) and the shm grant (#626)
//! are the caller's; the grant arrives as a handle beside the message, and its mapped length is what `check_attach`
//! measures. Nothing here trusts a field: a decoded message is well formed, and the `check_*` functions then test it
//! against the surface it names.
//!
//! Wire format: little-endian, `op: u8`, then the op's fields, at an exact length (a short or long message is
//! refused), at most `MSG_MAX` bytes. Reserved bytes must be zero.
use crate::compose::Rect;
use crate::frame::{HEIGHT, WIDTH};

/// The largest message either way (the IPC message bound).
pub const MSG_MAX: usize = 256;
/// Largest row pitch accepted, bytes: a surface is at most a screen wide, so more is padding nobody needs.
pub const STRIDE_MAX: u32 = 4096;

/// How a surface's pixels sit in its grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// RGB565, rows of the surface's width, top to bottom. Pitch is bytes per row.
    Rgb565 = 1,
    /// RGB565 in the panel's own order (`compose::Layout::Panel`): one run of `h` pixels per logical column. Pitch is
    /// bytes per column.
    Rgb565Panel = 2,
}

impl Format {
    fn from_u8(v: u8) -> Option<Format> {
        match v {
            1 => Some(Format::Rgb565),
            2 => Some(Format::Rgb565Panel),
            _ => None,
        }
    }
    /// Bytes of one pixel.
    pub const BPP: u32 = 2;
    /// `(pixels per line, lines)` of a `w x h` surface.
    const fn lines(self, w: u32, h: u32) -> (u32, u32) {
        match self {
            Format::Rgb565 => (w, h),
            Format::Rgb565Panel => (h, w),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter or longer than the op's exact length, or past `MSG_MAX`.
    Length,
    BadOp,
    /// An unknown format, or a reserved byte that is not zero.
    BadField,
    /// A size of 0 or past the screen, or a rectangle that is empty or leaves the surface.
    BadGeometry,
    /// Stride below the line, odd, or past `STRIDE_MAX`; or an offset that is not pixel aligned.
    BadStride,
    /// The grant is smaller than `offset + stride * lines`.
    GrantTooSmall,
}

/// Client to gfx.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Create {
        w: u32,
        h: u32,
        format: Format,
    },
    Destroy {
        id: u32,
    },
    /// Use the grant sent with this message as the surface's pixels, starting `offset` bytes in.
    Attach {
        id: u32,
        stride: u32,
        offset: u32,
    },
    /// Surface coordinates; refused (not clipped) when it leaves the surface.
    Damage {
        id: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    Present {
        id: u32,
    },
}

/// gfx to client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Created {
        id: u32,
    },
    /// The present's sequence number.
    Presented {
        id: u32,
        seq: u32,
    },
    /// The surface's size, pitch and format are now this (the shell resized or first placed it).
    Configure {
        id: u32,
        w: u32,
        h: u32,
    },
    /// The shell closes the surface; the client destroys it.
    Close {
        id: u32,
    },
    /// A call failed; `code` is the `lichen-abi` errno.
    Failed {
        code: u32,
    },
}

const CREATE: u8 = 1;
const DESTROY: u8 = 2;
const ATTACH: u8 = 3;
const DAMAGE: u8 = 4;
const PRESENT: u8 = 5;
const CREATED: u8 = 0x81;
const PRESENTED: u8 = 0x82;
const CONFIGURE: u8 = 0x83;
const CLOSE: u8 = 0x84;
const FAILED: u8 = 0x85;

/// Exact wire length of the message starting with `op`, or `None` for an unknown op.
const fn len_of(op: u8) -> Option<usize> {
    Some(match op {
        CREATE => 1 + 4 + 4 + 1 + 3,
        DESTROY | PRESENT | CREATED | CLOSE => 1 + 4,
        ATTACH => 1 + 3 * 4,
        DAMAGE => 1 + 5 * 4,
        PRESENTED => 1 + 8,
        CONFIGURE => 1 + 12,
        FAILED => 1 + 4,
        _ => return None,
    })
}
const _: () = assert!(21 <= MSG_MAX);

struct Wr {
    b: [u8; MSG_MAX],
    n: usize,
}
impl Wr {
    fn new(op: u8) -> Wr {
        let mut w = Wr { b: [0; MSG_MAX], n: 0 };
        w.u8(op);
        w
    }
    fn u8(&mut self, v: u8) {
        self.b[self.n] = v;
        self.n += 1;
    }
    fn u32(&mut self, v: u32) {
        self.b[self.n..self.n + 4].copy_from_slice(&v.to_le_bytes());
        self.n += 4;
    }
    fn done(self, out: &mut [u8; MSG_MAX]) -> usize {
        *out = self.b;
        self.n
    }
}

/// A reader over a message already checked to be exactly `len_of(op)` long, so no read can run past it.
struct Rd<'a> {
    b: &'a [u8],
    n: usize,
}
impl Rd<'_> {
    fn u8(&mut self) -> u8 {
        self.n += 1;
        self.b[self.n - 1]
    }
    fn u32(&mut self) -> u32 {
        self.n += 4;
        u32::from_le_bytes([self.b[self.n - 4], self.b[self.n - 3], self.b[self.n - 2], self.b[self.n - 1]])
    }
}

fn reader(msg: &[u8]) -> Result<(u8, Rd<'_>), Error> {
    let op = *msg.first().ok_or(Error::Length)?;
    let want = len_of(op).ok_or(Error::BadOp)?;
    if msg.len() != want || msg.len() > MSG_MAX {
        return Err(Error::Length);
    }
    Ok((op, Rd { b: msg, n: 1 }))
}

impl Request {
    /// Encode into `out`; the length of the message.
    pub fn encode(&self, out: &mut [u8; MSG_MAX]) -> usize {
        let w = match *self {
            Request::Create { w, h, format } => {
                let mut m = Wr::new(CREATE);
                m.u32(w);
                m.u32(h);
                m.u8(format as u8);
                (0..3).for_each(|_| m.u8(0));
                m
            }
            Request::Destroy { id } => id_msg(DESTROY, id),
            Request::Present { id } => id_msg(PRESENT, id),
            Request::Attach { id, stride, offset } => {
                let mut m = id_msg(ATTACH, id);
                m.u32(stride);
                m.u32(offset);
                m
            }
            Request::Damage { id, x, y, w, h } => {
                let mut m = id_msg(DAMAGE, id);
                m.u32(x);
                m.u32(y);
                m.u32(w);
                m.u32(h);
                m
            }
        };
        w.done(out)
    }

    /// Decode one message: exact length, known op, zero reserved bytes, a known format. Geometry is `check_*`'s.
    pub fn decode(msg: &[u8]) -> Result<Request, Error> {
        let (op, mut r) = reader(msg)?;
        Ok(match op {
            CREATE => {
                let (w, h) = (r.u32(), r.u32());
                let format = Format::from_u8(r.u8()).ok_or(Error::BadField)?;
                if (r.u8(), r.u8(), r.u8()) != (0, 0, 0) {
                    return Err(Error::BadField);
                }
                Request::Create { w, h, format }
            }
            DESTROY => Request::Destroy { id: r.u32() },
            PRESENT => Request::Present { id: r.u32() },
            ATTACH => Request::Attach { id: r.u32(), stride: r.u32(), offset: r.u32() },
            DAMAGE => Request::Damage { id: r.u32(), x: r.u32(), y: r.u32(), w: r.u32(), h: r.u32() },
            _ => return Err(Error::BadOp),
        })
    }
}

fn id_msg(op: u8, id: u32) -> Wr {
    let mut m = Wr::new(op);
    m.u32(id);
    m
}

impl Event {
    pub fn encode(&self, out: &mut [u8; MSG_MAX]) -> usize {
        let w = match *self {
            Event::Created { id } => id_msg(CREATED, id),
            Event::Close { id } => id_msg(CLOSE, id),
            Event::Failed { code } => id_msg(FAILED, code),
            Event::Presented { id, seq } => {
                let mut m = id_msg(PRESENTED, id);
                m.u32(seq);
                m
            }
            Event::Configure { id, w, h } => {
                let mut m = id_msg(CONFIGURE, id);
                m.u32(w);
                m.u32(h);
                m
            }
        };
        w.done(out)
    }

    pub fn decode(msg: &[u8]) -> Result<Event, Error> {
        let (op, mut r) = reader(msg)?;
        Ok(match op {
            CREATED => Event::Created { id: r.u32() },
            CLOSE => Event::Close { id: r.u32() },
            FAILED => Event::Failed { code: r.u32() },
            PRESENTED => Event::Presented { id: r.u32(), seq: r.u32() },
            CONFIGURE => Event::Configure { id: r.u32(), w: r.u32(), h: r.u32() },
            _ => return Err(Error::BadOp),
        })
    }
}

/// What the service keeps of a surface to validate its calls against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub w: u32,
    pub h: u32,
    pub format: Format,
}

impl Geometry {
    /// A new surface: both sides within `1..=` the screen.
    pub fn new(w: u32, h: u32, format: Format) -> Result<Geometry, Error> {
        if !(1..=WIDTH).contains(&w) || !(1..=HEIGHT).contains(&h) {
            return Err(Error::BadGeometry);
        }
        Ok(Geometry { w, h, format })
    }

    /// The smallest pitch: one line of pixels.
    pub const fn min_stride(&self) -> u32 {
        self.format.lines(self.w, self.h).0 * Format::BPP
    }

    /// Check an attach against the grant's mapped length: the pitch holds a line, is pixel aligned and bounded, the
    /// offset is pixel aligned, and `offset + stride * lines` fits the grant.
    /// Arithmetic is 64-bit, so nothing wraps.
    pub fn check_attach(&self, stride: u32, offset: u32, grant_len: u64) -> Result<(), Error> {
        if stride < self.min_stride()
            || stride > STRIDE_MAX
            || !stride.is_multiple_of(Format::BPP)
            || !offset.is_multiple_of(Format::BPP)
        {
            return Err(Error::BadStride);
        }
        let lines = self.format.lines(self.w, self.h).1 as u64;
        let need = offset as u64 + stride as u64 * lines;
        if need > grant_len {
            return Err(Error::GrantTooSmall);
        }
        Ok(())
    }

    /// Check a damage rectangle (surface coordinates): not empty and inside the surface.
    pub fn check_damage(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Rect, Error> {
        let inside = |p: u32, len: u32, max: u32| len != 0 && p as u64 + len as u64 <= max as u64;
        if !inside(x, w, self.w) || !inside(y, h, self.h) {
            return Err(Error::BadGeometry);
        }
        Ok(Rect::new(x as i32, y as i32, w, h))
    }
}
