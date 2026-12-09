//! Non-invasive Windows process queries. FILETIME identities remain compatible
//! with earlier Get-Process StartTime.ToFileTimeUtc registry values.
//! Signatures verified against Microsoft Learn and windows-sys 0.61.2.
use std::{ffi::c_void, io};

const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const WAIT_FAILED: u32 = u32::MAX;
const ERROR_INVALID_PARAMETER: i32 = 87;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;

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
    /// cannot spawn a child outside the job. A normal job lets services from a
    /// successful login profile survive. Its owner can terminate it on timeout.
    pub(crate) fn spawn_helper(
        &self,
        command: &mut std::process::Command,
    ) -> io::Result<std::process::Child> {
        use std::os::windows::{
            io::AsRawHandle,
            process::{ChildExt, CommandExt},
        };
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = command
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        let resumed = self.assign(child.as_raw_handle()).and_then(|()| {
            // SAFETY: Child owns the handle to the suspended main thread.
            if unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } == u32::MAX {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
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
mod tests {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};

    #[test]
    fn quotes_arguments_with_the_visual_c_runtime_rules() {
        assert_eq!(quote_argument(""), "\"\"");
        assert_eq!(quote_argument("plain"), "plain");
        assert_eq!(quote_argument("two words"), "\"two words\"");
        assert_eq!(quote_argument(r#"a"b"#), r#""a\"b""#);
        assert_eq!(
            quote_argument(r"C:\path with space\"),
            r#""C:\path with space\\""#
        );
        assert_eq!(
            build_command_line(&["cmd.exe", "/C", "echo", "two words"]),
            "cmd.exe /C echo \"two words\""
        );
    }
    #[test]
    fn filetime_is_unsigned_64_bit_not_dotnet_epoch() {
        assert_eq!(
            FileTime {
                low: 0x89abcdef,
                high: 0x01234567
            }
            .ticks(),
            0x0123456789abcdef
        );
    }
    #[test]
    fn live_identity_matches_powershell_filetime_and_remains_stable() {
        let pid = std::process::id();
        let expected=Command::new("powershell.exe").args(["-NoProfile","-NonInteractive","-Command",&format!("[Console]::Out.Write((Get-Process -Id {pid}).StartTime.ToUniversalTime().ToFileTimeUtc())")]).output().unwrap();
        assert!(expected.status.success());
        let actual = identity(pid).unwrap().unwrap();
        assert_eq!(actual, String::from_utf8(expected.stdout).unwrap().trim());
        assert_eq!(identity(pid).unwrap().as_deref(), Some(actual.as_str()));
        assert!(presence(pid).unwrap());
    }
    #[test]
    fn reaped_child_is_dead_even_when_handle_is_still_owned() {
        // 259 is STILL_ACTIVE for GetExitCodeProcess: waiting on the handle
        // avoids mistaking an exited process with that code for a live one.
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/C", "exit 259"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert_eq!(presence(pid).unwrap(), false);
        assert_eq!(identity(pid).unwrap(), None);
    }
    #[test]
    fn impossible_pid_is_absent_without_spawning_or_waiting() {
        for pid in [0, u32::MAX] {
            assert_eq!(presence(pid).unwrap(), false);
            assert_eq!(identity(pid).unwrap(), None);
        }
    }

    #[test]
    fn kill_on_close_job_accepts_and_terminates_a_child() {
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let job = JobHandle::kill_on_close().unwrap();
        job.assign(child.as_raw_handle().cast()).unwrap();
        job.terminate(1).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
    }

    #[test]
    fn a_rejected_snapshot_helper_is_reaped_before_its_image_is_released() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("snapshot-probe.exe");
        let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        std::fs::copy(cmd, &exe).unwrap();
        let job = JobHandle::create().unwrap();
        const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 8;
        let limit = JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation {
                limit_flags: JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
                active_process_limit: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: this test configures only its own unnamed job.
        assert_ne!(
            unsafe {
                SetInformationJobObject(
                    job.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const limit).cast(),
                    std::mem::size_of_val(&limit) as u32,
                )
            },
            0
        );
        let mut command = Command::new(&exe);
        command
            .args(["/D", "/C", "echo ran>unexpected"])
            .current_dir(root.path());
        assert!(job.spawn_helper(&mut command).is_err());
        assert!(!root.path().join("unexpected").exists());
        // Windows refuses to delete the image of a surviving suspended process.
        std::fs::remove_file(exe).unwrap();
    }
}
