//! The real port: the notices ops of the gfx service, which keeps them.
use crate::model::{NoticeError, NoticePort};
use lichen_sdk::notices::{Notice, Notices};
use lichen_sdk::{Error, Os};

pub struct Service<O: Os>(Option<Notices<O>>);

impl<O: Os> Service<O> {
    pub fn connect(os: O) -> Self {
        Service(Notices::connect(os).ok())
    }
}

fn why(e: Error) -> NoticeError {
    if e == Error::PERM {
        NoticeError::Denied
    } else {
        NoticeError::Unavailable
    }
}

impl<O: Os> NoticePort for Service<O> {
    fn read(&mut self, before: u32, seen: bool) -> Result<Option<Notice>, NoticeError> {
        self.0.as_mut().ok_or(NoticeError::Unavailable)?.read(before, seen).map_err(why)
    }
    fn remove(&mut self, id: u32) -> Result<(), NoticeError> {
        match self.0.as_mut().ok_or(NoticeError::Unavailable)?.remove(id) {
            // gone already is what was asked for
            Ok(()) | Err(Error::NOENT) => Ok(()),
            Err(e) => Err(why(e)),
        }
    }
    fn open(&mut self, id: u32) -> Result<bool, NoticeError> {
        match self.0.as_mut().ok_or(NoticeError::Unavailable)?.open(id) {
            Ok(()) => Ok(true),
            Err(Error::NOENT) => Ok(false),
            Err(e) => Err(why(e)),
        }
    }
}
