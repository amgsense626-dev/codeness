//! Non-invasive Windows process queries. FILETIME identities remain compatible
//! with earlier Get-Process StartTime.ToFileTimeUtc registry values.
//! Signatures verified against Microsoft Learn and windows-sys 0.61.2.
#[path = "subprocess_env.rs"]
pub(crate) mod subprocess_env;

use std::{ffi::c_void, io};

const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const WAIT_FAILED: u32 = u32::MAX;
const ERROR_INVALID_PARAMETER: i32 = 87;
const ERROR_NO_MORE_FILES: i32 = 18;
const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
const THREAD_SUSPEND_RESUME: u32 = 0x0002;
const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x0800;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
pub(crate) const PROCESS_CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PROCESS_CREATE_SUSPENDED: u32 = 0x0000_0004;

fn helper_creation_flags(caller_flags: u32) -> u32 {
    PROCESS_CREATE_SUSPENDED | PROCESS_CREATE_NO_WINDOW | caller_flags
}

const INVALID_HANDLE_VALUE: isize = -1;

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}
impl FileTime {
    fn ticks(&self) -> u64 {
        (u64::from(self.high) << 32) | u64::from(self.low)
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetProcessTimes(
        handle: *mut c_void,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, timeout: u32) -> u32;
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(
        job: *mut c_void,
        class: i32,
        information: *const c_void,
        length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn ResumeThread(thread: *mut c_void) -> u32;
    fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> isize;
    fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry32) -> i32;
    fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry32) -> i32;
    fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> *mut c_void;
    fn GetProcessIdOfThread(thread: *mut c_void) -> u32;
}

#[repr(C)]
#[derive(Default)]
struct ThreadEntry32 {
    _size: u32,
    _usage_count: u32,
    thread_id: u32,
    owner_process_id: u32,
    _base_priority: i32,
    _delta_priority: i32,
    _flags: u32,
}

struct OwnedHandle(*mut c_void);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one successful Win32 handle and closes it
        // exactly once, including every early-return path.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn open_suspended_main_thread(process_id: u32) -> io::Result<OwnedHandle> {
    // `CREATE_SUSPENDED` prevents the process entry point from running. The
    // initial thread is therefore the process's only thread until it resumes.
    // Toolhelp provides that thread ID on stable Rust versions that do not yet
    // expose `std::process::ChildExt::main_thread_handle`.
    // SAFETY: scalar arguments; a successful snapshot is one owned handle.
    let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw_snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = OwnedHandle(raw_snapshot as *mut c_void);
    let mut entry = ThreadEntry32 {
        _size: std::mem::size_of::<ThreadEntry32>() as u32,
        ..ThreadEntry32::default()
    };
    // SAFETY: `snapshot` remains open and `entry` points to a correctly sized
    // writable THREADENTRY32 for both enumeration calls.
    if unsafe { Thread32First(snapshot.0, &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut thread_id = None;
    loop {
        if entry.owner_process_id == process_id && thread_id.replace(entry.thread_id).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "suspended child unexpectedly has multiple threads",
            ));
        }
        // SAFETY: same live snapshot and writable entry as Thread32First.
        if unsafe { Thread32Next(snapshot.0, &mut entry) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
                break;
            }
            return Err(error);
        }
    }
    let thread_id = thread_id.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "could not find the suspended child process's initial thread",
        )
    })?;
    // SAFETY: the thread ID came from a live system snapshot. The requested
    // right is limited to resuming the suspended initial thread.
    let raw_thread = unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
            0,
            thread_id,
        )
    };
    if raw_thread.is_null() {
        return Err(io::Error::last_os_error());
    }
    let thread = OwnedHandle(raw_thread);
    // Protect against PID reuse or a stale snapshot before resuming anything.
    // SAFETY: `thread` is live and was opened with THREAD_QUERY_LIMITED_INFORMATION.
    let actual_process_id = unsafe { GetProcessIdOfThread(thread.0) };
    if actual_process_id == 0 {
        return Err(io::Error::last_os_error());
    }
    if actual_process_id != process_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("thread handle belongs to process {actual_process_id}, expected {process_id}"),
        ));
    }
    Ok(thread)
}

struct ProcessHandle(*mut c_void);
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: owns exactly one successful OpenProcess handle; never shared,
        // inherited or closed elsewhere. Close on every early-return path.
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn open(pid: u32, access: u32) -> io::Result<Option<ProcessHandle>> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(None);
    }
    // SAFETY: scalar arguments; no debug privilege enabled, no memory access.
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) {
            Ok(None)
        } else {
            Err(error)
        }
    } else {
        Ok(Some(ProcessHandle(raw)))
    }
}

/// `JOBOBJECT_BASIC_LIMIT_INFORMATION` (`winnt.h`). Only `LimitFlags` is set;
/// the remaining fields keep their zeroed defaults.
#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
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
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

/// A Windows job object. Children a process starts after assignment join the
/// job by default. A kill-on-close job also reaps members on handle close.
pub(crate) struct JobHandle(*mut c_void);

// A Windows HANDLE is a process-wide kernel object reference and may be closed
// from any thread. `JobHandle` uniquely owns the handle, never exposes it, and
// `Drop` closes exactly that owned reference. Moving ownership between threads
// therefore cannot race an access through another `JobHandle` instance.
// SAFETY: this is the sole owned handle value; callers cannot clone its raw
// value, and none of the Job APIs used here are thread-affine.
unsafe impl Send for JobHandle {}

impl JobHandle {
    pub(crate) fn create() -> io::Result<Self> {
        // SAFETY: null attributes/name ask for an unnamed job with default
        // security. A non-null return is one owned handle.
        let raw = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }

    pub(crate) fn kill_on_close() -> io::Result<Self> {
        let job = Self::create()?;
        let information = JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation {
                limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                ..JobObjectBasicLimitInformation::default()
            },
            ..JobObjectExtendedLimitInformation::default()
        };
        // SAFETY: `job.0` is live; the information pointer/length describe the
        // initialized repr(C) structure for the requested information class.
        let configured = unsafe {
            SetInformationJobObject(
                job.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const information).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        } != 0;
        if !configured {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Assign a helper before its first instruction, so a short-lived wrapper
    /// cannot spawn a child outside the job. `creation_flags` is the complete
    /// set of caller-requested Windows creation flags; it is applied together
    /// with the helper's required `CREATE_SUSPENDED | CREATE_NO_WINDOW` flags.
    /// Do not set flags on `command` separately: std exposes a setter but no
    /// getter, so this method cannot recover them after the fact. A normal job
    /// lets services from a successful login profile survive; its owner can
    /// terminate it on timeout.
    pub(crate) fn spawn_helper(
        &self,
        command: &mut std::process::Command,
        creation_flags: u32,
    ) -> io::Result<std::process::Child> {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};
        let mut child = command
            .creation_flags(helper_creation_flags(creation_flags))
            .spawn()?;
        let resumed = self.assign(child.as_raw_handle()).and_then(|()| {
            let thread = open_suspended_main_thread(child.id())?;
            // SAFETY: `thread` is an owned handle to the child's suspended
            // initial thread. The process was created with exactly one suspend
            // count, so any other result means it did not become runnable.
            match unsafe { ResumeThread(thread.0) } {
                u32::MAX => Err(io::Error::last_os_error()),
                1 => Ok(()),
                count => Err(io::Error::other(format!(
                    "unexpected initial thread suspend count: {count}"
                ))),
            }
        });
        if let Err(error) = resumed {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }

    pub(crate) fn assign(&self, process: *mut c_void) -> io::Result<()> {
        if process.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot assign a null process handle to a job",
            ));
        }
        // SAFETY: both handles remain live for the duration of the call; the
        // caller retains ownership of `process`.
        if unsafe { AssignProcessToJobObject(self.0, process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: `self.0` is an owned live job handle.
        if unsafe { TerminateJobObject(self.0, exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        // SAFETY: owns one job handle. Jobs configured with KILL_ON_JOB_CLOSE
        // reclaim remaining members when their last handle closes.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Quote one argument with the MSVCRT / `CommandLineToArgvW` rules, so a
/// `CreateProcessW` command line round-trips through normal `argv` parsing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn quote_argument(argument: &str) -> String {
    if argument.is_empty() {
        return "\"\"".to_owned();
    }
    if !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in argument.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(ch);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn build_command_line(arguments: &[&str]) -> String {
    arguments
        .iter()
        .map(|argument| quote_argument(argument))
        .collect::<Vec<_>>()
        .join(" ")
}
fn signaled(handle: &ProcessHandle) -> io::Result<bool> {
    // SAFETY: live owned process handle with SYNCHRONIZE; zero timeout.
    match unsafe { WaitForSingleObject(handle.0, 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        code => Err(io::Error::other(format!(
            "unexpected process wait result: {code}"
        ))),
    }
}

pub fn identity(pid: u32) -> io::Result<Option<String>> {
    let Some(handle) = open(pid, QUERY_LIMITED_INFORMATION | SYNCHRONIZE)? else {
        return Ok(None);
    };
    if signaled(&handle)? {
        return Ok(None);
    }
    let (mut creation, mut exit, mut kernel, mut user) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    // SAFETY: valid process handle with QUERY_LIMITED_INFORMATION; four distinct
    // initialized repr(C) FILETIME buffers live throughout the synchronous call.
    if unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if signaled(&handle)? {
        return Ok(None);
    }
    Ok(Some(creation.ticks().to_string()))
}

pub fn presence(pid: u32) -> io::Result<bool> {
    // No timestamp access is needed to test termination. A protected process
    // returns Err (Unknown to caller), never a fabricated dead answer.
    let Some(handle) = open(pid, SYNCHRONIZE)? else {
        return Ok(false);
    };
    Ok(!signaled(&handle)?)
}

/// `PROCESS_MEMORY_COUNTERS` (psapi.h), for [`get_process_memory`].
#[repr(C)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
}

#[link(name = "psapi")]
unsafe extern "system" {
    fn K32GetProcessMemoryInfo(
        handle: *mut c_void,
        counters: *mut ProcessMemoryCounters,
        size: u32,
    ) -> i32;
}

/// Current process working-set size in bytes. Relocated here from the
/// deleted `perf::system_collector` (its only production caller is the
/// agent executor's process-global memory gauge).
pub fn get_process_memory() -> Option<u64> {
    unsafe {
        let handle = GetCurrentProcess();
        let mut counters = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
        };
        if K32GetProcessMemoryInfo(
            handle,
            &mut counters,
            std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ) != 0
        {
            Some(counters.working_set_size as u64)
        } else {
            None
        }
    }
}

#[cfg(test)]
#[path = "../tests/windows_process_regressions.rs"]
mod tests;
