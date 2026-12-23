//! The real port: the fs service, connected once; without it every call says the card is unavailable.
use crate::model::{FilePort, FilesError, Item, Listing, ROOT};
use lichen_sdk::abi::err;
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::fs::{Fs, Inspect, Inspection};
use lichen_sdk::{Error, Os};

pub struct SdkFiles<O: Os> {
    fs: Option<Fs<O>>,
}

impl<O: Os> SdkFiles<O> {
    pub fn connect(os: O) -> Self {
        SdkFiles { fs: Fs::connect(os).ok() }
    }
    fn fs(&mut self) -> Result<&mut Fs<O>, FilesError> {
        self.fs.as_mut().ok_or(FilesError::Unavailable)
    }
}

fn map(e: Error) -> FilesError {
    match e.0 {
        err::ENODEV | err::EAGAIN | err::EIO | err::EPIPE => FilesError::Unavailable,
        err::EACCES | err::EPERM | err::EROFS => FilesError::Denied,
        err::ENOENT => FilesError::NotFound,
        err::ENOTEMPTY => FilesError::NotEmpty,
        err::EBUSY => FilesError::Busy,
        err::ENOTSUP => FilesError::Unsupported,
        _ => FilesError::Failed,
    }
}

impl<O: Os> FilePort for SdkFiles<O> {
    fn list(&mut self, path: &str, out: &mut Listing) -> Result<(), FilesError> {
        debug_assert!(path.starts_with(ROOT));
        let fs = self.fs()?;
        let dir = fs.open(path, open::READ | open::DIR).map_err(map)?;
        let r = loop {
            match fs.read_dir(dir) {
                Ok(Some(e)) => out.push(Item::new(e.name(), e.kind == FileKind::Dir, e.size)),
                Ok(None) => break Ok(()),
                Err(e) => break Err(map(e)),
            }
        };
        let _ = fs.close(dir);
        r
    }
    fn read(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, FilesError> {
        let fs = self.fs()?;
        let f = fs.open(path, open::READ).map_err(map)?;
        let r = fs.read_to_end(f, buf).map_err(map);
        let _ = fs.close(f);
        r
    }
    fn remove(&mut self, path: &str) -> Result<(), FilesError> {
        self.fs()?.remove(path).map_err(map)
    }
    fn inspect(&mut self, act: Inspect) -> Result<Inspection, FilesError> {
        self.fs()?.inspect(act).map_err(map)
    }
}
