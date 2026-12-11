//! The storage job slot (#836, #640): one thing the kernel wants fs to do, and the data that goes with it. The kernel
//! is not an IPC client of a U-mode service, so fs asks (`svc::blk` JOB) and this is what it gets. Pure logic.
//!
//! Data ingress is transport independent: a source (the dev console today; a network or the updater later) streams into
//! the staging memory the kernel lends (`begin_put`, `push`), and only data whose SHA-256 matches what the source
//! announced becomes a job (`commit`). fs then pulls it (`take`, `read`) and says how it went (`done`).
//!
//! One job at a time. A job fs has taken is its own until `done` or until that fs life ends (`consumer_gone`).
use lichen_abi::err;
use lichen_abi::svc::blk::{Job, JOB_DATA_MAX, JOB_PATH_MAX};

/// Why the source's request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A job is waiting or running, or an upload is open.
    Busy,
    /// No upload is open for these data.
    Order,
    /// The upload is empty or larger than the staging memory.
    Size,
    /// More data than announced, or fewer at the commit.
    Length,
    /// The staged data does not hash to what the source announced: dropped.
    Digest,
    /// The path is empty or too long.
    Path,
}

impl Refusal {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Order => "order",
            Self::Size => "size",
            Self::Length => "length",
            Self::Digest => "digest",
            Self::Path => "path",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Receiving,
    Pending,
    Taken,
}

pub struct Ingress {
    phase: Phase,
    job: Job,
    /// The job's argument; for a Put the announced length.
    arg: u32,
    /// Bytes staged so far.
    got: u32,
    path: [u8; JOB_PATH_MAX],
    path_len: u8,
}

impl Ingress {
    pub const fn new() -> Self {
        Self { phase: Phase::Idle, job: Job::None, arg: 0, got: 0, path: [0; JOB_PATH_MAX], path_len: 0 }
    }

    fn open(&mut self, job: Job, arg: u32, path: &str, phase: Phase) -> Result<(), Refusal> {
        if self.phase != Phase::Idle {
            return Err(Refusal::Busy);
        }
        let slot = self.path.get_mut(..path.len()).ok_or(Refusal::Path)?;
        slot.copy_from_slice(path.as_bytes());
        self.path_len = path.len() as u8;
        (self.job, self.arg, self.got, self.phase) = (job, arg, 0, phase);
        Ok(())
    }

    /// A job that carries no data.
    pub fn request(&mut self, job: Job, arg: u32, path: &str) -> Result<(), Refusal> {
        self.open(job, arg, path, Phase::Pending)
    }

    /// An upload of `len` bytes to `path` begins, into staging memory of `room` bytes.
    pub fn begin_put(&mut self, len: u32, room: usize, path: &str) -> Result<(), Refusal> {
        if len == 0 || len as usize > room {
            return Err(Refusal::Size);
        }
        if path.is_empty() {
            return Err(Refusal::Path);
        }
        self.open(Job::Put, len, path, Phase::Receiving)
    }

    /// The next piece of the upload; the bytes staged so far.
    pub fn push(&mut self, staging: &mut [u8], data: &[u8]) -> Result<u32, Refusal> {
        if self.phase != Phase::Receiving {
            return Err(Refusal::Order);
        }
        let end = (self.got as usize).checked_add(data.len()).filter(|&e| e <= self.arg as usize);
        let slot = end.and_then(|e| staging.get_mut(self.got as usize..e)).ok_or(Refusal::Length)?;
        slot.copy_from_slice(data);
        self.got += data.len() as u32;
        Ok(self.got)
    }

    /// The upload is complete: it becomes a job (of the returned length) when `hash` of the staged bytes is `digest`,
    /// else it is dropped.
    pub fn commit(
        &mut self,
        staging: &[u8],
        digest: &[u8; 32],
        hash: impl FnOnce(&[u8]) -> [u8; 32],
    ) -> Result<u32, Refusal> {
        if self.phase != Phase::Receiving {
            return Err(Refusal::Order);
        }
        if self.got != self.arg {
            return Err(Refusal::Length);
        }
        let data = staging.get(..self.arg as usize).ok_or(Refusal::Size)?;
        if hash(data) != *digest {
            self.phase = Phase::Idle;
            return Err(Refusal::Digest);
        }
        self.phase = Phase::Pending;
        Ok(self.arg)
    }

    /// Drops an open upload or a job nobody has taken, if there is one. A taken job is fs's: false.
    pub fn abort(&mut self) -> bool {
        let ours = self.phase != Phase::Taken;
        if ours {
            self.phase = Phase::Idle;
        }
        ours
    }

    /// The waiting job, which is the taker's from here on; `Job::None` when there is none.
    pub fn take(&mut self) -> (Job, u32, &str) {
        if self.phase != Phase::Pending {
            return (Job::None, 0, "");
        }
        self.phase = Phase::Taken;
        let path = core::str::from_utf8(&self.path[..self.path_len as usize]).unwrap_or("");
        (self.job, self.arg, path)
    }

    /// Up to `JOB_DATA_MAX` staged bytes of the taken Put from `offset`.
    pub fn read<'a>(&self, staging: &'a [u8], offset: u32) -> Result<&'a [u8], isize> {
        if self.phase != Phase::Taken || self.job != Job::Put {
            return Err(err::ENOENT);
        }
        let data = staging.get(..self.arg as usize).ok_or(err::EIO)?;
        let rest = data.get(offset as usize..).ok_or(err::ERANGE)?;
        Ok(&rest[..rest.len().min(JOB_DATA_MAX)])
    }

    /// The taken job is finished: which one it was.
    pub fn done(&mut self) -> Option<Job> {
        (self.phase == Phase::Taken).then(|| {
            self.phase = Phase::Idle;
            self.job
        })
    }

    /// The fs life that took the job ended: the job is gone (its source decides about another try).
    pub fn consumer_gone(&mut self) -> Option<Job> {
        self.done()
    }
}

impl Default for Ingress {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha::sha256_parts;

    fn hash(d: &[u8]) -> [u8; 32] {
        sha256_parts(&[d])
    }

    #[test]
    fn an_upload_becomes_a_job_only_whole_and_with_the_announced_digest() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 600]);
        let data: [u8; 500] = core::array::from_fn(|i| i as u8);
        assert_eq!(q.push(&mut staging, &data), Err(Refusal::Order));
        q.begin_put(500, staging.len(), "/apps/a/app.elf").unwrap();
        assert_eq!(q.take().0, Job::None, "not a job before the commit");
        assert_eq!(q.push(&mut staging, &data[..300]), Ok(300));
        assert_eq!(q.commit(&staging, &hash(&data), hash), Err(Refusal::Length));
        assert_eq!(q.push(&mut staging, &data[..300]), Err(Refusal::Length), "past the announced length");
        assert_eq!(q.push(&mut staging, &data[300..]), Ok(500));
        assert_eq!(q.commit(&staging, &hash(&data), hash), Ok(500));
        assert_eq!(q.request(Job::Check, 0, ""), Err(Refusal::Busy));
        let (job, arg, path) = q.take();
        assert_eq!((job, arg, path), (Job::Put, 500, "/apps/a/app.elf"));
        assert_eq!(q.take().0, Job::None, "taken once");
        assert_eq!(q.read(&staging, 0).unwrap(), &data[..JOB_DATA_MAX]);
        assert_eq!(q.read(&staging, 448).unwrap(), &data[448..]);
        assert_eq!(q.read(&staging, 500).unwrap(), &[] as &[u8]);
        assert_eq!(q.read(&staging, 501), Err(err::ERANGE));
        assert!(!q.abort(), "fs is on it");
        assert_eq!(q.done(), Some(Job::Put));
        assert_eq!(q.read(&staging, 0), Err(err::ENOENT));
    }

    #[test]
    fn a_wrong_digest_or_an_abort_drops_the_upload() {
        let (mut q, mut staging) = (Ingress::new(), [0u8; 16]);
        assert!(q.abort(), "nothing open is nothing to drop");
        assert_eq!(q.begin_put(17, 16, "/a"), Err(Refusal::Size));
        assert_eq!(q.begin_put(0, 16, "/a"), Err(Refusal::Size));
        q.begin_put(3, 16, "/a").unwrap();
        q.push(&mut staging, b"abc").unwrap();
        assert_eq!(q.commit(&staging, &hash(b"abd"), hash), Err(Refusal::Digest));
        assert_eq!(q.take().0, Job::None);
        q.begin_put(3, 16, "/a").unwrap();
        assert!(q.abort());
        q.request(Job::Sum, 0, "/a").unwrap();
        assert_eq!(q.take().0, Job::Sum);
        assert_eq!(q.consumer_gone(), Some(Job::Sum));
        assert_eq!(q.done(), None);
        let long = core::str::from_utf8(&[b'a'; JOB_PATH_MAX + 1]).unwrap();
        assert_eq!(q.request(Job::Sum, 0, long), Err(Refusal::Path));
    }
}
