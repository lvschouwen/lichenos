//! The real port: the system service's LOG_READ.
use crate::model::{Chunk, LogError, LogPort};
use lichen_sdk::abi::err;
use lichen_sdk::system::System;
use lichen_sdk::Os;

pub struct SystemLogs<O: Os> {
    system: Option<System<O>>,
}

impl<O: Os> SystemLogs<O> {
    pub fn connect(os: O) -> Self {
        SystemLogs { system: System::connect(os).ok() }
    }
}

impl<O: Os> LogPort for SystemLogs<O> {
    fn read(&mut self, from: u32, out: &mut [u8]) -> Result<Chunk, LogError> {
        let sys = self.system.as_mut().ok_or(LogError::Unavailable)?;
        match sys.log_read(from, out) {
            Ok(c) => Ok(Chunk { at: c.at, total: c.total, len: c.len }),
            Err(e) if e.0 == err::EPERM => Err(LogError::Denied),
            Err(_) => Err(LogError::Unavailable),
        }
    }
}
