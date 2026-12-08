//! The echo test service (#625, `id::ECHO`): raw bytes, no `msg` header. The first byte of a request is the op, the
//! rest is the payload; the kernel's implementation is `lichen_kcore::ipc::echo`. It exists so a real app can drive
//! every path of the IPC router: replies now and later, signals, handle moves, cancels and closes.
pub const VERSION: u8 = 1;

pub mod op {
    /// The reply is the request; a moved handle comes back as a received handle.
    pub const ECHO: u8 = 0;
    /// Held until a RELEASE from any connection, then answered as ECHO.
    pub const HOLD: u8 = 1;
    /// Answers every held call; the reply is their number (u32).
    pub const RELEASE: u8 = 2;
    /// Replies as ECHO and signals the connection's notification bit.
    pub const SIGNAL: u8 = 3;
    /// Answers EINVAL; a moved handle goes back to the caller.
    pub const REFUSE: u8 = 4;
    /// The reply is [closed connections, held calls, cancelled calls], u32 each.
    pub const STATS: u8 = 5;
}
