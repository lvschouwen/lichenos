//! fs's side of the kernel's storage jobs (#836, `svc::blk` JOB): take one, do it with the maintenance calls, report one
//! line. The job comes from the kernel itself, over fs's own connection to it, so there is no peer to check here.
use super::{CardLayout, Medium, Policy, Server, VolumeState};
use crate::blkclient::{Shared, Transport};
use crate::server::FileSum;
use crate::Backend;
use core::fmt::Write;
use lichen_abi::err;
use lichen_abi::svc::blk::{Job, JOB_PATH_MAX, JOB_TEXT_MAX, JOB_WINDOW};
use lichen_abi::svc::fs::Volume;
use lichen_abi::wire::WireEnum;

/// One report line in a fixed buffer; what does not fit is dropped.
struct Text {
    buf: [u8; JOB_TEXT_MAX],
    len: usize,
}

impl Write for Text {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(JOB_TEXT_MAX - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// A job in the place of a connection's badge (`Turn`); one that has it too would only share its turns.
const JOB: u32 = u32::MAX;

/// A job that changes the volume, taken from the kernel while the volume still looks for its free blocks. Nobody else is
/// kept waiting for that (#982), and the kernel sets no time for a job.
pub(super) struct Waiting {
    job: Job,
    arg: u32,
    path: [u8; JOB_PATH_MAX],
    len: usize,
}

/// The report of a job that ended with a file's sum: one copy of the formatting for the five jobs that do (#890).
#[inline(never)]
fn sum_line(out: &mut Text, s: FileSum) {
    let _ = write!(out, "len={} crc={:08x}", s.len, s.crc);
}

/// Takes the kernel's job, if it has one, and answers it EBUSY: the volume is being checked (`inspect`), and whoever waits
/// for the job must not wait until that ends.
pub fn refuse_job<T: Transport>(kernel: &Shared<T>) -> Result<bool, isize> {
    let (job, ..) = kernel.borrow_mut().job(&mut [0u8; JOB_PATH_MAX])?;
    if job == Job::None {
        return Ok(false);
    }
    kernel.borrow_mut().job_done(err::EBUSY as i32, "")?;
    Ok(true)
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize, B: Backend<'m, FILES, Dev = M::Dev, Token = M::Token>>
    Server<'m, M, P, FILES, B>
{
    /// Takes the kernel's job, if it has one, does it and reports it: true when one was done. One that
    /// changes the volume may have to wait: the next calls go on with it. `Err(ENOTSUP)` means this
    /// kernel has no job source (the caller stops asking).
    pub fn serve_job<T: Transport>(&mut self, kernel: &Shared<T>, layout: &CardLayout) -> Result<bool, isize> {
        // each borrow of the client ends before the volume, which reaches the card through the same client, is touched
        let next = match self.waiting.take() {
            Some(w) => w,
            None => {
                let mut path = [0u8; JOB_PATH_MAX];
                let (job, arg, len) = kernel.borrow_mut().job(&mut path)?;
                Waiting { job, arg, path, len }
            }
        };
        let (job, arg) = (next.job, next.arg);
        if job == Job::None {
            return Ok(false);
        }
        let path = core::str::from_utf8(&next.path[..next.len]).unwrap_or("");
        if matches!(job, Job::Put | Job::Append | Job::Remove)
            && self.volume().is_ok_and(|v| v.must_wait(path, job != Job::Remove))
        {
            self.search_step(JOB);
            self.waiting = Some(next);
            return Ok(false);
        }
        let mut text = Text { buf: [0; JOB_TEXT_MAX], len: 0 };
        let done = self.run_job(kernel, layout, (job, arg, path), &mut text);
        let status = done.err().map_or(0, |e| e as i32);
        let text = core::str::from_utf8(&text.buf[..text.len]).unwrap_or("");
        kernel.borrow_mut().job_done(status, text)?;
        Ok(true)
    }

    /// A job is taken and waits for the free blocks: `serve_job` does a step for it, so ask again soon.
    pub fn busy_job(&self) -> bool {
        self.waiting.is_some()
    }

    fn run_job<T: Transport>(
        &mut self,
        kernel: &Shared<T>,
        layout: &CardLayout,
        (job, arg, path): (Job, u32, &str),
        out: &mut Text,
    ) -> Result<(), isize> {
        match job {
            Job::None => Ok(()),
            Job::Check => self.job_check(arg != 0, out),
            Job::Format => {
                let expect = u8::try_from(arg).ok().and_then(Volume::from_u8).ok_or(err::EINVAL)?;
                let done = self.provision(expect.into(), layout);
                let _ = write!(out, "state={}", self.volume_state().name());
                done
            }
            Job::Put => {
                let mut source = |at: u64, buf: &mut [u8]| {
                    let at = u32::try_from(at).map_err(|_| err::EINVAL)?;
                    kernel.borrow_mut().job_read(at, buf)
                };
                let s = self.put(path, u64::from(arg), &mut source)?;
                sum_line(out, s);
                Ok(())
            }
            Job::Load => {
                let mut sink = |at: u32, data: &[u8]| kernel.borrow_mut().job_write(at, data);
                let s = self.load(path, &mut sink)?;
                sum_line(out, s);
                Ok(())
            }
            Job::Window => {
                let mut sink = |at: u32, data: &[u8]| kernel.borrow_mut().job_write(at, data);
                let s = self.load_window(path, u64::from(arg), JOB_WINDOW, &mut sink)?;
                sum_line(out, s);
                Ok(())
            }
            Job::Append => {
                let mut source = |at: u64, buf: &mut [u8]| {
                    let at = u32::try_from(at).map_err(|_| err::EINVAL)?;
                    kernel.borrow_mut().job_read(at, buf)
                };
                let s = self.append(path, u64::from(arg), &mut source)?;
                sum_line(out, s);
                Ok(())
            }
            Job::Remove => self.remove_path(path),
            Job::Sum => {
                let s = self.sum(path)?;
                sum_line(out, s);
                Ok(())
            }
        }
    }

    fn job_check(&mut self, deep: bool, out: &mut Text) -> Result<(), isize> {
        let (state, report) = self.check(deep)?;
        let r = report.unwrap_or_default();
        let _ = write!(
            out,
            "state={} deep={} dirs={} files={} bytes={} errors={}",
            state.name(),
            u8::from(deep),
            r.dirs,
            r.files,
            r.bytes,
            r.errors
        );
        // a volume that does not mount is an answer, not a failure; damage found on a mounted one is
        match (state, r.errors) {
            (VolumeState::Ok, 1..) => Err(err::EIO),
            _ => Ok(()),
        }
    }
}
