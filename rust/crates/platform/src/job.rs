//! A job object that ends its processes when it is closed, also when we crash.

use std::ffi::c_void;
use std::io;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::core::PCWSTR;

/// Owns the handle; dropping it ends every process in the job.
pub(crate) struct Job(HANDLE);

impl Job {
    pub fn new() -> io::Result<Self> {
        // SAFETY: no attributes and no name; the handle is owned by the returned value.
        let handle = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(io::Error::other)?;
        let job = Self(handle);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        // SAFETY: `limits` lives across the call and `size` is its size.
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size,
            )
        }
        .map_err(io::Error::other)?;
        Ok(job)
    }

    /// Puts a running process into the job. `process` must be a valid process handle.
    pub fn assign(&self, process: *mut c_void) -> io::Result<()> {
        // SAFETY: the caller passes the handle of a child it still owns.
        unsafe { AssignProcessToJobObject(self.0, HANDLE(process)) }.map_err(io::Error::other)
    }

    /// Ends every process in the job now.
    pub fn terminate(&self) {
        // SAFETY: the handle is valid until drop.
        if let Err(e) = unsafe { TerminateJobObject(self.0, 1) } {
            tracing::debug!("could not end the helper programs: {e}");
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: closed once, here. Closing the last handle ends the processes.
        let _ = unsafe { CloseHandle(self.0) };
    }
}
