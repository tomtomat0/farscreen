//! A Windows job object that ends ffmpeg when we end, also when we crash or are killed.
//!
//! Declared by hand: media has no `windows` dependency in `Cargo.lock`, and adding one would
//! change the lock, which belongs to the coordinator. The layout is that of `winnt.h` for 64 and
//! 32 bits; `platform/src/job.rs` does the same through the `windows` crate.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::io::RawHandle;

type Handle = *mut c_void;

const KILL_ON_JOB_CLOSE: u32 = 0x2000;
/// `JobObjectExtendedLimitInformation`.
const EXTENDED_LIMIT_INFORMATION: i32 = 9;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    counts: [u64; 6],
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, length: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn GetLastError() -> u32;
}

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STILL_ACTIVE: u32 = 259;
const ERROR_ACCESS_DENIED: u32 = 5;

/// Whether a process with this id runs. One we may not look at counts as running.
pub(crate) fn process_alive(pid: u32) -> bool {
    // SAFETY: plain query; the handle is closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: reads the error of the call above on this thread.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut code = 0;
    // SAFETY: `handle` is valid and `code` outlives the call.
    let read = unsafe { GetExitCodeProcess(handle, &raw mut code) };
    // SAFETY: closed once.
    let _ = unsafe { CloseHandle(handle) };
    read == 0 || code == STILL_ACTIVE
}

/// Owns a job handle; closing the last handle ends every process in the job.
pub(crate) struct Job(Handle);

// SAFETY: a kernel handle may be used and closed from any thread; the job is only closed in drop.
unsafe impl Send for Job {}
// SAFETY: `assign` and `terminate` are thread-safe calls on the handle.
unsafe impl Sync for Job {}

impl Job {
    /// A new job whose processes end when it is dropped.
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: no attributes and no name.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(handle);
        let mut limits = ExtendedLimits::default();
        limits.basic.limit_flags = KILL_ON_JOB_CLOSE;
        let size = u32::try_from(size_of::<ExtendedLimits>()).map_err(io::Error::other)?;
        // SAFETY: `limits` outlives the call and `size` is its size.
        let done = unsafe {
            SetInformationJobObject(
                job.0,
                EXTENDED_LIMIT_INFORMATION,
                (&raw const limits).cast(),
                size,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Puts a running process into the job. `process` must be the handle of a child we own.
    pub(crate) fn assign(&self, process: RawHandle) -> io::Result<()> {
        // SAFETY: both handles are valid; the caller still owns the child.
        if unsafe { AssignProcessToJobObject(self.0, process.cast()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process in the job now.
    pub(crate) fn terminate(&self) {
        // SAFETY: the handle is valid until drop. Failure means they are gone already.
        let _ = unsafe { TerminateJobObject(self.0, 1) };
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: closed once, here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limits_have_the_size_windows_expects() {
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION is 144 bytes on 64-bit Windows.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<ExtendedLimits>(), 144);
        assert!(Job::new().is_ok());
    }

    #[test]
    fn this_process_is_alive_and_a_made_up_one_is_not() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(0xFFFF_FFF0));
    }
}
