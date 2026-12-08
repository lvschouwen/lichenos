//! Output: the console (`print!`, `println!` over WRITE, always available, no service needed) and the system log
//! (`Logger` over the system service, with levels).
use crate::abi::svc::system::{Level, LOG_MAX};
use crate::abi::WRITE_MAX;
use crate::os::{Os, Result, Sys};
use crate::system::{clip, System};
use core::fmt::{self, Write};

/// A buffered console writer: bytes go out in WRITE calls of at most `WRITE_MAX`, and on drop.
pub struct Console<O: Os = Sys> {
    os: O,
    buf: [u8; WRITE_MAX],
    len: usize,
}

impl<O: Os> Console<O> {
    pub fn new(os: O) -> Self {
        Console { os, buf: [0; WRITE_MAX], len: 0 }
    }
    pub fn flush(&mut self) {
        if self.len > 0 {
            self.os.write(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl<O: Os> Write for Console<O> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            let n = rest.len().min(WRITE_MAX - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&rest[..n]);
            self.len += n;
            rest = &rest[n..];
            if self.len == WRITE_MAX {
                self.flush();
            }
        }
        Ok(())
    }
}

impl<O: Os> Drop for Console<O> {
    fn drop(&mut self) {
        self.flush();
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let _ = Console::new(Sys).write_fmt(args);
}

/// Prints to the console.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::log::_print(format_args!($($arg)*)) };
}

/// Prints to the console with a newline.
#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::log::_print(format_args!("{}\n", format_args!($($arg)*))) };
}

/// The system log: one call per line, cut to `LOG_MAX` bytes.
pub struct Logger<'a, O: Os = Sys> {
    sys: &'a mut System<O>,
}

impl<'a, O: Os> Logger<'a, O> {
    pub fn new(sys: &'a mut System<O>) -> Self {
        Logger { sys }
    }
    pub fn log(&mut self, level: Level, args: fmt::Arguments) -> Result<()> {
        let mut line = LineBuf { buf: [0; LOG_MAX], len: 0 };
        let _ = line.write_fmt(args);
        self.sys.log(level, clip(line.as_str(), LOG_MAX))
    }
}

/// A formatting buffer of one log line; text beyond it is dropped.
struct LineBuf {
    buf: [u8; LOG_MAX],
    len: usize,
}
impl LineBuf {
    fn as_str(&self) -> &str {
        // only whole `&str`s are copied in `write_str`, cut at a boundary
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}
impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let s = clip(s, self.buf.len() - self.len);
        self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

/// `log!(logger, Level::Info, "x = {}", x)`.
#[macro_export]
macro_rules! log {
    ($logger:expr, $level:expr, $($arg:tt)*) => { $logger.log($level, format_args!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::abi::svc::id;
    use crate::abi::svc::system::{Reply, Request};
    use crate::client::testutil::reply;
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::rc::Rc;
    use std::string::String;
    use std::vec::Vec;

    #[test]
    fn console_chunks_at_write_max_and_flushes_on_drop() {
        let os = MockOs::new();
        {
            let mut c = Console::new(&os);
            let text: String = core::iter::repeat_n('x', 600).collect();
            write!(c, "{text}!").unwrap();
            assert_eq!(os.console().len(), 512, "two full chunks are out, the rest waits");
        }
        assert_eq!(os.console().len(), 601);
    }

    #[test]
    fn the_logger_formats_and_cuts_a_line() {
        let os = MockOs::new();
        let got: Rc<RefCell<Vec<(Level, String)>>> = Rc::default();
        let g = got.clone();
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            if let Request::Log { level, text } = req.unwrap() {
                g.borrow_mut().push((level, text.into()));
            }
            reply(&h, &Reply::Logged, None)
        });
        let mut sys = System::connect(&os).unwrap();
        let mut l = Logger::new(&mut sys);
        log!(l, Level::Warn, "x = {}", 42).unwrap();
        log!(l, Level::Info, "{}", "y".repeat(500)).unwrap();
        let got = got.borrow();
        assert_eq!(got[0], (Level::Warn, "x = 42".into()));
        assert_eq!(got[1].1.len(), LOG_MAX);
    }
}
