//! The real port: the fs service, connected once; without it every call says the card is unavailable.
use crate::listing::Item;
use crate::model::{FilePort, FilesError, ROOT};
use lichen_sdk::abi::err;
use lichen_sdk::abi::svc::fs::{open, FileKind};
use lichen_sdk::fs::{FileId, Fs, Inspect, Inspection};
use lichen_sdk::{Error, Os};

pub struct SdkFiles<O: Os> {
    fs: Option<Fs<O>>,
    /// The folder that is being read.
    dir: Option<FileId>,
}

impl<O: Os> SdkFiles<O> {
    pub fn connect(os: O) -> Self {
        SdkFiles { fs: Fs::connect(os).ok(), dir: None }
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
    fn open_dir(&mut self, path: &str) -> Result<(), FilesError> {
        debug_assert!(path.starts_with(ROOT));
        self.close_dir();
        self.dir = Some(self.fs()?.open(path, open::READ | open::DIR).map_err(map)?);
        Ok(())
    }
    fn next(&mut self) -> Result<Option<Item>, FilesError> {
        let Some(dir) = self.dir else { return Ok(None) };
        let r = self.fs()?.read_dir(dir).map_err(map);
        if !matches!(r, Ok(Some(_))) {
            self.close_dir();
        }
        Ok(r?.map(|e| {
            let mut item = Item::new(e.name(), e.kind == FileKind::Dir, e.size);
            item.cut |= e.truncated;
            item
        }))
    }
    fn close_dir(&mut self) {
        if let (Some(dir), Some(fs)) = (self.dir.take(), &mut self.fs) {
            let _ = fs.close(dir);
        }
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
