//! Controlled same-process `ConPTY` lifecycle (Windows-only).
//!
//! This module owns the narrow acceptance from `MIGRATION_PLAN` P2:
//! "controlled same-process PTY lifecycle".  It creates exactly one
//! pseudo-console for one child process in this process, drives the child
//! through the console's pipes, resizes the pseudo-console, and on drop
//! closes the console and the process handle in a fixed order.  It does not
//! provide a product shell tool and does not attach to a parent terminal.
//!
//! The implementation uses raw Win32 FFI (kernel32) with no new dependency.
//! `main.rs` rejects every non-Windows build before this module can compile
//! in production, so every cfg-gated unreachable arm is a compile error on
//! this crate's Windows-only target rather than a silent fallback.

#![allow(unused_imports)]

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::lifecycle::windows_process::JobHandle;

/// `EXTENDED_STARTUPINFO_PRESENT` is `0x0008_0000`, **not** `0x0001_0000`.
///
/// `0x0001_0000` is `INHERIT_PARENT_AFFINITY`; with that bit set and this one
/// clear, `CreateProcessW` never reads `lpAttributeList` at all, so
/// `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` is silently dropped and the child is
/// given its own fresh console instead of the pseudo-console. That child still
/// answers `mode con` with real geometry — which is why the failure looked like
/// "the console attaches but the relay is dead". Measured: `0x0001_0000` → 0
/// relayed bytes, `0x0008_0000` → the child's output arrives.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const CREATE_SUSPENDED: u32 = 0x0000_0004;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const INFINITE: u32 = u32::MAX;
/// `STARTF_USESTDHANDLES` with all three `hStd*` left NULL.
///
/// With `dwFlags == 0`, `CreateProcessW` copies the PARENT's std handles into
/// the child's process parameters, so the child writes to whatever this
/// process's stdout was (here: a pipe) instead of to the pseudo-console, and
/// the console's output pipe stays at `avail == 0` forever. Setting the flag
/// with NULL handles leaves the child's std handles NULL, and its console
/// initialisation then binds ConIn/ConOut to the attached pseudo-console.
/// This is the shape Microsoft Terminal's `ConptyConnection` uses and the one
/// `winpty-rs` documents at `src/pty/conpty/pty_impl.rs`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
/// Required whenever `environment` is a UTF-16 block, which is the only form
/// [`build_env_block`] produces. Omitting it makes `CreateProcessW` read the
/// block as ANSI and fail the whole call with `ERROR_INVALID_PARAMETER` (87),
/// measured on this host.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_PIPE_BYTES: usize = 64 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const IO_CHUNK_BYTES: usize = 4 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_WRITE_BYTES: usize = 16 * 1024 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_CAPTURED_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// A caller that writes to a child which is not reading must not park this
/// thread forever on a full `ConPTY` input pipe.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for waiting on a pending input-writer thread during shutdown or
/// `Drop`. Normal writers exit in milliseconds once `CancelSynchronousIo` fires;
/// if the OS thread remains wedged past this deadline, detach it rather than
/// hanging `Drop` forever.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const INPUT_WRITER_CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DEFAULT_COLUMNS: u16 = 120;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DEFAULT_ROWS: u16 = 30;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MIN_COLUMNS: u16 = 2;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MIN_ROWS: u16 = 2;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_COLUMNS: u16 = 10_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_ROWS: u16 = 10_000;

#[repr(C)]
#[derive(Default, Clone, Copy)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct HandleInheritability {
    size: u32,
    value: u32,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct StartupInfoExW {
    startup_info: StartupInfoW,
    attribute_list: *mut c_void,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct StartupInfoW {
    cb: u32,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: u32,
    dw_y: u32,
    dw_x_size: u32,
    dw_y_size: u32,
    dw_x_count_chars: u32,
    dw_y_count_chars: u32,
    dw_fill_attribute: u32,
    dw_flags: u32,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: *mut c_void,
    h_std_output: *mut c_void,
    h_std_error: *mut c_void,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct ProcessInformation {
    process: *mut c_void,
    thread: *mut c_void,
    process_id: u32,
    thread_id: u32,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: *mut c_void,
}

#[repr(C)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct PipeHandle {
    handle: *mut c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn CreatePseudoConsole(
        size: Coord,
        input: *mut c_void,
        output: *mut c_void,
        flags: u32,
        handle: *mut *mut c_void,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn ClosePseudoConsole(console: *mut c_void);
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn ResizePseudoConsole(console: *mut c_void, size: Coord) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn CreatePipe(
        read_end: *mut *mut c_void,
        write_end: *mut *mut c_void,
        security: *const SecurityAttributes,
        size: u32,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn CloseHandle(handle: *mut c_void) -> i32;
    #[allow(clashing_extern_declarations)]
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const SecurityAttributes,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn InitializeProcThreadAttributeList(
        attributes: *mut c_void,
        count: u32,
        reserved: usize,
        size: *mut usize,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn UpdateProcThreadAttribute(
        attributes: *mut c_void,
        flags: u32,
        attribute: usize,
        value: *mut c_void,
        size: usize,
        previous: *mut c_void,
        return_size: *mut usize,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn DeleteProcThreadAttributeList(attributes: *mut c_void);
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn CreateProcessW(
        app_name: *const u16,
        command_line: *mut u16,
        process_attrs: *const SecurityAttributes,
        thread_attrs: *const SecurityAttributes,
        inherit: i32,
        flags: u32,
        environment: *const c_void,
        current_dir: *const u16,
        startup: *const StartupInfoExW,
        process: *mut ProcessInformation,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn ResumeThread(thread: *mut c_void) -> u32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn TerminateProcess(handle: *mut c_void, code: u32) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn WaitForSingleObject(handle: *mut c_void, timeout: u32) -> u32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn ReadFile(
        handle: *mut c_void,
        buffer: *mut c_void,
        count: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn WriteFile(
        handle: *mut c_void,
        buffer: *const c_void,
        count: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn CancelSynchronousIo(thread: *mut c_void) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn PeekNamedPipe(
        handle: *mut c_void,
        buffer: *mut c_void,
        count: u32,
        read: *mut u32,
        available: *mut u32,
        left: *mut u32,
    ) -> i32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn GetLastError() -> u32;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn GetCurrentProcess() -> *mut c_void;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn DuplicateHandle(
        source_process: *mut c_void,
        source_handle: *mut c_void,
        target_process: *mut c_void,
        target_handle: *mut *mut c_void,
        desired_access: u32,
        inherit_handle: i32,
        options: u32,
    ) -> i32;
    #[allow(clashing_extern_declarations)]
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn GetStdHandle(which: i32) -> *mut c_void;
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const STD_OUTPUT_HANDLE: i32 = -11;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const STD_ERROR_HANDLE: i32 = -12;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GENERIC_READ: u32 = 0x8000_0000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GENERIC_WRITE: u32 = 0x4000_0000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const FILE_SHARE_READ: u32 = 0x0000_0001;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const OPEN_EXISTING: u32 = 3;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const ERROR_NOT_FOUND: i32 = 1168;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const INVALID_HANDLE_VALUE: isize = -1;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn stdout_is_console() -> bool {
    // `GetConsoleMode` is in kernel32, but `GetStdHandle` already links it
    // through `isatty` on Windows; use `IsConsoleHandle`-free probe: a
    // console output handle reports a CONOUT$ name.  The direct Win32 call
    // below is authoritative: `GetConsoleMode` succeeds only on console
    // handles — pipes and files fail with ERROR_INVALID_HANDLE.
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle.is_null() || handle as isize == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode: u32 = 0;
        console_mode(handle, &mut mode) != 0
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
unsafe fn console_mode(handle: *mut c_void, mode: *mut u32) -> i32 {
    unsafe { GetConsoleMode(handle, mode) }
}

/// Size of a pseudo-console in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PtySize {
    pub columns: u16,
    pub rows: u16,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PtySize {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(columns: u16, rows: u16) -> Result<Self> {
        if !(MIN_COLUMNS..=MAX_COLUMNS).contains(&columns) {
            bail!("pty columns must be {MIN_COLUMNS}..={MAX_COLUMNS}, got {columns}");
        }
        if !(MIN_ROWS..=MAX_ROWS).contains(&rows) {
            bail!("pty rows must be {MIN_ROWS}..={MAX_ROWS}, got {rows}");
        }
        Ok(Self { columns, rows })
    }

    pub fn default_size() -> Self {
        Self {
            columns: DEFAULT_COLUMNS,
            rows: DEFAULT_ROWS,
        }
    }

    fn coord(self) -> Coord {
        Coord {
            x: self.columns as i16,
            y: self.rows as i16,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct ConsoleCloser(*mut c_void);

// SAFETY: HPCON may be closed on another thread. After a successful handoff
// the session never resizes or closes this handle again; it only owns the pipes.
unsafe impl Send for ConsoleCloser {}

impl ConsoleCloser {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn close(self) {
        // SAFETY: begin_final_flush transferred the sole right to close the console.
        unsafe { ClosePseudoConsole(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum ChildState {
    Running,
    Terminating,
    Exited(u32),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct PendingInputWriter {
    handle: std::thread::JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

/// One controlled pseudo-console session: one console, one child, owned pipes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PtySession {
    console: *mut c_void,
    process: *mut c_void,
    thread: *mut c_void,
    process_id: u32,
    job: Option<JobHandle>,
    input_write: *mut c_void,
    output_read: *mut c_void,
    size: PtySize,
    child: ChildState,
    output_truncated: bool,
    input_write_pending: Option<PendingInputWriter>,
}

// The session owns raw handles.  It is not marked Send/Sync: every method
// takes `&mut self` or consumes the owner, and no reader thread is stored.

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PtySession {
    /// Create the console, the pipe pair, and the child process.
    ///
    /// `command_line` is the full command line for `CreateProcessW` (the
    /// application name is null — the command line names the program, which
    /// is how git-bash / cmd / powershell are spawned elsewhere in this
    /// crate).  `cwd` is the child's working directory; empty means inherit.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn spawn(command_line: &str, cwd: &Path, size: PtySize) -> Result<Self> {
        Self::spawn_with_env(command_line, cwd, size, None)
    }

    pub fn spawn_with_env(
        command_line: &str,
        cwd: &Path,
        size: PtySize,
        env_block: Option<&[u16]>,
    ) -> Result<Self> {
        if command_line.is_empty() || command_line.contains('\0') {
            bail!("pty command line must be nonempty without NUL");
        }
        if let Some(block) = env_block {
            validate_windows_env_block(block).context("invalid pty environment block")?;
        }
        let mut input_read: *mut c_void = std::ptr::null_mut();
        let mut input_write: *mut c_void = std::ptr::null_mut();
        let mut output_read: *mut c_void = std::ptr::null_mut();
        let mut output_write: *mut c_void = std::ptr::null_mut();
        let security = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: std::ptr::null_mut(),
            inherit_handle: 0,
        };
        // SAFETY: all four handles are initialized null; each CreatePipe
        // either writes both ends or fails without writing.
        let ok = unsafe {
            CreatePipe(&mut input_read, &mut input_write, &security, 0) != 0
                && CreatePipe(&mut output_read, &mut output_write, &security, 0) != 0
        };
        if !ok {
            let error = io::Error::last_os_error();
            unsafe {
                close_if_live(input_read);
                close_if_live(input_write);
                close_if_live(output_read);
                close_if_live(output_write);
            }
            return Err(error).context("could not create pty pipes");
        }
        // The console must be handed the pipe ends the CHILD uses: it reads
        // keystrokes from `input_read` and writes screen output to
        // `output_write`. The parent keeps the opposite ends (`input_write` to
        // type, `output_read` to observe). Handing `CreatePseudoConsole` the
        // parent's ends — the `&&` ordering this replaced — created a console
        // whose input the child never read and whose output nobody ever
        // received, so every session returned zero bytes with a clean rc, which
        // is exactly what a "quiet" run looks like. `tests/pty_run.py` (the
        // Python driver that already worked in this tree) does the same thing
        // at `CreatePseudoConsole(COORD(120, 30), in_r, out_w, 0, …)`.
        let mut console: *mut c_void = std::ptr::null_mut();
        // SAFETY: `input_read`/`output_write` are live pipe handles owned
        // here; `size` is a validated cell size.
        let hr =
            unsafe { CreatePseudoConsole(size.coord(), input_read, output_write, 0, &mut console) };
        if console.is_null() || hr != 0 {
            unsafe {
                if !console.is_null() {
                    ClosePseudoConsole(console);
                }
                close_if_live(input_read);
                close_if_live(input_write);
                close_if_live(output_read);
                close_if_live(output_write);
            }
            return Err(io::Error::from_raw_os_error(hr as i32))
                .context("could not create pseudo console");
        }
        // The console owns its two ends from here; close OUR copies so the only
        // remaining references are the console's and the parent's.
        unsafe {
            close_if_live(input_read);
            close_if_live(output_write);
        }
        // Parent keeps `input_write` (to send keystrokes) and
        // `output_read` (to receive child output), both closed in `Drop`.
        #[allow(unused_assignments)]
        let mut attribute_list: *mut c_void = std::ptr::null_mut();
        let mut attribute_size: usize = 0;
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attribute_size);
        }
        if attribute_size == 0 {
            unsafe {
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            return Err(io::Error::last_os_error())
                .context("could not size the process attribute list");
        }
        let mut attribute_storage = vec![0u8; attribute_size];
        attribute_list = attribute_storage.as_mut_ptr() as *mut c_void;
        // SAFETY: the storage is `attribute_size` bytes, exactly what the
        // sizing call reported; the list lives until CreateProcessW returns.
        let list_ok = unsafe {
            InitializeProcThreadAttributeList(attribute_list, 1, 0, &mut attribute_size) != 0
        };
        if !list_ok {
            unsafe {
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            return Err(io::Error::last_os_error())
                .context("could not initialize the process attribute list");
        }
        // `lpValue` IS the `HPCON` — the handle value `CreatePseudoConsole`
        // wrote — not its address. `UpdateProcThreadAttribute` copies
        // `cbSize` bytes out of `lpValue` into the list, so passing
        // `&console` stores the *address of a stack slot* as the console
        // handle: the list is still "valid", `CreateProcessW` still succeeds,
        // and the child is silently given its own brand-new console
        // (`ConsoleWindowClass`, 120x9001, visible) instead of the
        // pseudo-console (`PseudoConsoleWindow`, 71x23). This is the defect
        // that made the relay look dead on this host. Measured on Windows 11
        // 26200: `&hpcon` -> 0 relayed bytes forever; `hpcon` -> the child's
        // output arrives. Microsoft's ConPTY sample, `winpty-rs`
        // (`src/pty/conpty/pty_impl.rs`) and Windows Terminal all pass the
        // value; both this module and `tests/pty_run.py` (which forwards
        // `ctypes.byref(hpcon)`) had the address, which is why two independent
        // drivers failed the same way and the host got blamed.
        //
        // `lpPreviousValue` and `lpReturnSize` are BOTH NULL: every non-NULL
        // combination of the two makes the call fail with
        // ERROR_INVALID_PARAMETER (87) on this host, while NULL/NULL succeeds.
        // The declaration below used to be missing `lpReturnSize` entirely, so
        // the seventh slot held whatever was in the register.
        let update_ok = unsafe {
            UpdateProcThreadAttribute(
                attribute_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                console,
                std::mem::size_of::<*mut c_void>(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) != 0
        };
        if !update_ok {
            unsafe {
                DeleteProcThreadAttributeList(attribute_list);
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            return Err(io::Error::last_os_error())
                .context("could not attach the pseudo console to the child");
        }
        let startup = StartupInfoExW {
            startup_info: StartupInfoW {
                cb: std::mem::size_of::<StartupInfoExW>() as u32,
                lp_reserved: std::ptr::null_mut(),
                lp_desktop: std::ptr::null_mut(),
                lp_title: std::ptr::null_mut(),
                dw_x: 0,
                dw_y: 0,
                dw_x_size: 0,
                dw_y_size: 0,
                dw_x_count_chars: 0,
                dw_y_count_chars: 0,
                dw_fill_attribute: 0,
                dw_flags: STARTF_USESTDHANDLES,
                w_show_window: 0,
                cb_reserved2: 0,
                lp_reserved2: std::ptr::null_mut(),
                h_std_input: std::ptr::null_mut(),
                h_std_output: std::ptr::null_mut(),
                h_std_error: std::ptr::null_mut(),
            },
            attribute_list,
        };
        let mut command_line_w: Vec<u16> = OsString::from(command_line).encode_wide().collect();
        command_line_w.push(0);
        let cwd_w: Vec<u16> = if cwd.as_os_str().is_empty() {
            Vec::new()
        } else {
            // NUL-terminated: `CreateProcessW`'s `lpCurrentDirectory` is a
            // C string, and an unterminated buffer is read past its end — the
            // failure surfaces as ERROR_INVALID_NAME (267) rather than as a bad
            // path, which is what made this look like a path problem.
            OsStr::new(cwd)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        let cwd_ptr = if cwd_w.is_empty() {
            std::ptr::null()
        } else {
            cwd_w.as_ptr()
        };
        let env_ptr = match env_block {
            Some(block) => block.as_ptr() as *const c_void,
            None => std::ptr::null(),
        };
        let mut process_info = ProcessInformation {
            process: std::ptr::null_mut(),
            thread: std::ptr::null_mut(),
            process_id: 0,
            thread_id: 0,
        };
        // SAFETY: `startup` points at a live `STARTUPINFOEXW` whose
        // attribute list is initialized; `command_line_w` is a mutable
        // NUL-terminated buffer as CreateProcessW requires; `env_ptr` is
        // either null or a UTF-16 double-NUL-terminated block validated by
        // `validate_windows_env_block`; the child inherits no handles
        // (`inherit` = 0), so the pipe ends cannot leak into unrelated
        // processes.
        //
        // `CREATE_NO_WINDOW` is deliberately ABSENT. It asks for a fresh,
        // windowless console of the child's own, and it beats
        // `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`: measured on Windows 11
        // 26200, adding it to an otherwise working flag set drops the relay
        // from 81 bytes back to 0, with the child reporting the
        // `ConsoleWindowClass` default 120x9001 instead of the pcon's
        // geometry. A pseudo-console child never needs it — the console it
        // attaches to is already headless (`conhost.exe --headless`).
        // Create suspended so no child code can spawn a descendant before
        // assignment to the kill-on-close job object.
        let created = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line_w.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_SUSPENDED
                    | if env_block.is_some() {
                        CREATE_UNICODE_ENVIRONMENT
                    } else {
                        0
                    },
                env_ptr,
                cwd_ptr,
                &startup,
                &mut process_info,
            ) != 0
        };
        unsafe {
            DeleteProcThreadAttributeList(attribute_list);
        }
        if !created {
            let error = io::Error::last_os_error();
            unsafe {
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            return Err(error).context("could not start pty child process");
        }
        if process_info.process.is_null() || process_info.thread.is_null() {
            let cleanup = terminate_and_wait(process_info.process);
            unsafe {
                close_if_live(process_info.thread);
                close_if_live(process_info.process);
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            if let Err(error) = cleanup {
                return Err(error).context("could not clean up incomplete suspended pty child");
            }
            bail!("pty child process created without handles");
        }
        let job = match JobHandle::kill_on_close() {
            Ok(job) => job,
            Err(error) => {
                let cleanup = terminate_and_wait(process_info.process);
                unsafe {
                    close_if_live(process_info.thread);
                    close_if_live(process_info.process);
                    ClosePseudoConsole(console);
                    close_if_live(input_write);
                    close_if_live(output_read);
                }
                if let Err(cleanup_error) = cleanup {
                    return Err(error).context(format!(
                        "could not create pty child job; suspended child cleanup also failed: {cleanup_error}"
                    ));
                }
                return Err(error).context("could not create pty child job");
            }
        };
        if let Err(error) = job.assign(process_info.process) {
            let cleanup = terminate_and_wait(process_info.process);
            unsafe {
                close_if_live(process_info.thread);
                close_if_live(process_info.process);
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            if let Err(cleanup_error) = cleanup {
                return Err(error).context(format!(
                    "could not assign suspended pty child to its job; child cleanup also failed: {cleanup_error}"
                ));
            }
            return Err(error).context("could not assign suspended pty child to its job");
        }
        // SAFETY: `process_info.thread` is the initial thread returned by
        // CreateProcessW and remains suspended until this call.
        let resumed = unsafe { ResumeThread(process_info.thread) };
        if resumed != 1 {
            let error = if resumed == u32::MAX {
                io::Error::last_os_error()
            } else {
                io::Error::other(format!(
                    "unexpected initial thread suspend count: {resumed}"
                ))
            };
            let _ = job.terminate(1);
            let cleanup = terminate_and_wait(process_info.process);
            drop(job);
            unsafe {
                close_if_live(process_info.thread);
                close_if_live(process_info.process);
                ClosePseudoConsole(console);
                close_if_live(input_write);
                close_if_live(output_read);
            }
            if let Err(cleanup_error) = cleanup {
                return Err(error).context(format!(
                    "could not resume suspended pty child; child cleanup also failed: {cleanup_error}"
                ));
            }
            return Err(error).context("could not resume suspended pty child");
        }
        Ok(Self {
            console,
            process: process_info.process,
            thread: process_info.thread,
            process_id: process_info.process_id,
            job: Some(job),
            input_write,
            output_read,
            size,
            child: ChildState::Running,
            output_truncated: false,
            input_write_pending: None,
        })
    }

    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    pub fn size(&self) -> PtySize {
        self.size
    }

    /// Resize the pseudo-console.  `rows`/`columns` are cell counts.
    pub fn resize(&mut self, size: PtySize) -> Result<()> {
        if self.child != ChildState::Running || self.try_wait()?.is_some() {
            bail!("pty child is no longer running; cannot resize");
        }
        // SAFETY: `self.console` is live until Drop closes it; `size` is
        // validated by `PtySize::new`.
        let hr = unsafe { ResizePseudoConsole(self.console, size.coord()) };
        if hr != 0 {
            return Err(io::Error::from_raw_os_error(hr as i32))
                .context("could not resize pseudo console");
        }
        self.size = size;
        Ok(())
    }

    /// Write keystrokes to the child's console input.
    pub fn write_input(&mut self, bytes: &[u8]) -> Result<usize> {
        self.write_input_timeout(bytes, DEFAULT_INPUT_WRITE_TIMEOUT)
    }

    /// Write keystrokes with an explicit deadline. The actual `WriteFile`
    /// runs on a helper thread because a full anonymous pipe has no supported
    /// overlapped-write path. At most one timed-out writer may remain pending;
    /// another call fails fast until it unblocks and exits.
    pub fn write_input_timeout(&mut self, bytes: &[u8], timeout: Duration) -> Result<usize> {
        if self.child != ChildState::Running || self.try_wait()?.is_some() {
            bail!("pty child is no longer running; cannot write input");
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        if bytes.len() > MAX_WRITE_BYTES {
            bail!("pty input exceeds the {MAX_WRITE_BYTES}-byte limit");
        }
        if timeout.is_zero() {
            bail!("pty input write timeout must be greater than zero");
        }
        self.reap_finished_input_writer();
        if self.input_write_pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "a previous pty input write is still blocked",
            ))
            .context("could not write to pty input pipe");
        }

        let receiver = self.start_input_writer(bytes)?;

        match receiver.recv_timeout(timeout) {
            Ok(Ok(written)) => {
                self.finish_input_writer();
                Ok(written)
            }
            Ok(Err(error)) => {
                self.finish_input_writer();
                Err(error).context("could not write to pty input pipe")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "pty input write timed out after {}ms; the input may be partially written",
                    timeout.as_millis()
                ),
            ))
            .context("could not write to pty input pipe"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.finish_input_writer();
                Err(io::Error::other(
                    "pty input writer ended without reporting a result",
                ))
                .context("could not write to pty input pipe")
            }
        }
    }

    fn start_input_writer(
        &mut self,
        bytes: &[u8],
    ) -> Result<std::sync::mpsc::Receiver<io::Result<usize>>> {
        self.reap_finished_input_writer();
        if self.input_write_pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "a previous pty input write is still blocked",
            ))
            .context("could not write to pty input pipe");
        }
        if self.input_write.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pty input pipe is already closed",
            ))
            .context("could not write to pty input pipe");
        }
        let mut owned = duplicate_input_handle(self.input_write)
            .context("could not duplicate the pty input pipe")?;
        let data = bytes.to_vec();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let writer = std::thread::Builder::new()
            .name("pty-input-write".into())
            .spawn(move || {
                let result = owned.write_all_cancellable(&data, &cancel_worker);
                let _ = sender.send(result);
            })
            .context("could not start pty input writer")?;
        self.input_write_pending = Some(PendingInputWriter {
            handle: writer,
            cancel,
        });
        Ok(receiver)
    }

    fn finish_input_writer(&mut self) {
        if let Some(writer) = self.input_write_pending.take() {
            let _ = writer.handle.join();
        }
    }

    fn reap_finished_input_writer(&mut self) {
        if self
            .input_write_pending
            .as_ref()
            .is_some_and(|writer| writer.handle.is_finished())
            && let Some(writer) = self.input_write_pending.take()
        {
            let _ = writer.handle.join();
        }
    }

    /// Stop a writer blocked in `WriteFile` before closing the console.
    ///
    /// A duplicated pipe handle keeps a synchronous write alive independently
    /// of the session's own handle. Closing `self.input_write` first ensures
    /// the pipe reaches EOF as soon as the worker exits, and
    /// `CancelSynchronousIo` plus the cancellation flag interrupts an in-flight
    /// write. Waiting is bounded by [`INPUT_WRITER_CANCEL_TIMEOUT`] so a wedged
    /// OS thread is detached instead of hanging shutdown or `Drop` forever.
    fn cancel_pending_input_writer(&mut self) {
        // SAFETY: the session owns `input_write`; replacing with null prevents double-close.
        unsafe {
            close_if_live(std::mem::replace(
                &mut self.input_write,
                std::ptr::null_mut(),
            ));
        }
        let Some(writer) = self.input_write_pending.take() else {
            return;
        };
        let _ = cancel_input_writer_with_timeout(
            writer.handle,
            Some(&writer.cancel),
            INPUT_WRITER_CANCEL_TIMEOUT,
        );
    }

    /// Read once from the child's console output.  Returns 0 on EOF.
    pub fn read_output(&mut self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let count = buffer.len().min(MAX_PIPE_BYTES) as u32;
        let mut read: u32 = 0;
        // SAFETY: `buffer` is live; `read` is a live u32 out-param.
        let ok = unsafe {
            ReadFile(
                self.output_read,
                buffer.as_mut_ptr() as *mut c_void,
                count,
                &mut read,
                std::ptr::null_mut(),
            ) != 0
        };
        if !ok {
            let error = io::Error::last_os_error();
            // A closed console surfaces as ERROR_BROKEN_PIPE or
            // ERROR_NO_MORE_FILES; both mean EOF, not failure.
            if error.raw_os_error() == Some(109) || error.raw_os_error() == Some(18) {
                return Ok(0);
            }
            return Err(error).context("could not read from pty output pipe");
        }
        Ok(read as usize)
    }

    /// Bytes waiting on the console's output pipe, without consuming them.
    ///
    /// `ReadFile` on a pipe with no data BLOCKS, so a caller that wants a
    /// deadline has to ask this first. `None` means the pipe is gone (the
    /// console was closed), which is the same answer as "no data" for a drain
    /// loop but tells the caller to stop polling.
    pub fn output_available(&self) -> Option<u32> {
        self.pending_output().ok().flatten()
    }

    fn pending_output(&self) -> io::Result<Option<u32>> {
        let mut available: u32 = 0;
        // SAFETY: the session owns the pipe handle; the count is the only requested output.
        if unsafe {
            PeekNamedPipe(
                self.output_read,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        } != 0
        {
            return Ok(Some(available));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(18 | 109 | 232 | 233) => Ok(None),
            _ => Err(error),
        }
    }

    fn begin_final_flush(&mut self) -> Result<()> {
        self.cancel_pending_input_writer();
        if self.console.is_null() {
            return Ok(());
        }
        // ClosePseudoConsole can block on a full output pipe on older Windows builds.
        // Transfer the console to the closer only if its thread starts. This thread
        // keeps the read end and drains until the console releases the write end.
        let closer = ConsoleCloser(self.console);
        std::thread::Builder::new()
            .name("pty-close".into())
            .spawn(move || closer.close())
            .context("could not start pseudo-console shutdown")?;
        self.console = std::ptr::null_mut();
        Ok(())
    }

    /// Wait for the child and drain its console through EOF, including buffered
    /// output when an earlier `try_wait` already observed the exit.
    pub fn read_until_exit(&mut self, timeout: Duration) -> Result<(Vec<u8>, u32)> {
        let started = std::time::Instant::now();
        let mut output = Vec::new();
        self.output_truncated = false;
        let mut buffer = [0u8; 8192];
        loop {
            let status = self.try_wait()?;
            if status.is_some() {
                self.begin_final_flush()?;
            }
            match self
                .pending_output()
                .context("could not inspect pty output pipe")?
            {
                Some(n) if n > 0 => {
                    let room = buffer.len().min(n as usize);
                    let n = self.read_output(&mut buffer[..room])?;
                    let available = MAX_CAPTURED_OUTPUT_BYTES.saturating_sub(output.len());
                    let keep = available.min(n);
                    output.extend_from_slice(&buffer[..keep]);
                    self.output_truncated |= keep < n;
                    if n == 0
                        && let Some(code) = status
                    {
                        return Ok((output, code));
                    }
                }
                None if status.is_some() => return Ok((output, status.unwrap())),
                _ => std::thread::sleep(
                    Duration::from_millis(5).min(timeout.saturating_sub(started.elapsed())),
                ),
            }
            if started.elapsed() >= timeout {
                self.terminate();
                bail!("pty session timed out after {}ms", timeout.as_millis());
            }
        }
    }

    /// Non-blocking exit check. A termination request is not proof of exit.
    pub fn try_wait(&mut self) -> Result<Option<u32>> {
        self.wait_for_process(0)
            .context("could not query pty child exit status")
    }

    fn wait_for_process(&mut self, millis: u32) -> io::Result<Option<u32>> {
        if let ChildState::Exited(code) = self.child {
            return Ok(Some(code));
        }
        // SAFETY: the process handle is owned by this session until Drop.
        match unsafe { WaitForSingleObject(self.process, millis) } {
            0 => {
                let mut code = 0;
                // SAFETY: the handle is signaled and the out-parameter is writable.
                if unsafe { GetExitCodeProcess(self.process, &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.child = ChildState::Exited(code);
                Ok(Some(code))
            }
            258 => Ok(None),
            u32::MAX => Err(io::Error::last_os_error()),
            result => Err(io::Error::other(format!(
                "unexpected process wait result: {result}"
            ))),
        }
    }

    /// Request termination (best-effort). `try_wait` or `read_until_exit` confirms it.
    pub fn terminate(&mut self) {
        if self.child == ChildState::Running
            && self.wait_for_process(0).is_ok_and(|code| code.is_none())
        {
            let terminated_by_job = self
                .job
                .as_ref()
                .is_some_and(|job| job.terminate(1).is_ok());
            // SAFETY: target only the child owned by this session. The Win32 call is asynchronous.
            if terminated_by_job || unsafe { TerminateProcess(self.process, 1) } != 0 {
                self.child = ChildState::Terminating;
            }
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.terminate();
        drop(self.job.take());
        self.cancel_pending_input_writer();
        // Drop discards any unread output. Release the pipes before waiting so a
        // full pipe cannot strand the console writer during shutdown.
        unsafe {
            close_if_live(std::mem::replace(
                &mut self.input_write,
                std::ptr::null_mut(),
            ));
            close_if_live(std::mem::replace(
                &mut self.output_read,
                std::ptr::null_mut(),
            ));
        }
        if self.child == ChildState::Terminating {
            let _ = self.wait_for_process(2_000);
        }
        // SAFETY: these handles are owned by the session. A console handed to
        // the final-flush thread was replaced with null before returning.
        unsafe {
            close_if_live(self.thread);
            close_if_live(self.process);
            if !self.console.is_null() {
                ClosePseudoConsole(self.console);
            }
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
unsafe fn close_if_live(handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: the caller owns a live handle; closing it is the documented
        // release path. An already-closed handle is a caller bug, as with any
        // other CloseHandle site in this module.
        unsafe {
            CloseHandle(handle);
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn terminate_and_wait(process: *mut c_void) -> io::Result<()> {
    if process.is_null() {
        return Ok(());
    }
    // SAFETY: the caller owns a live process handle created by CreateProcessW.
    // A failed termination is harmless if the process already exited; the wait
    // below decides whether it is safe to close the handle.
    unsafe {
        TerminateProcess(process, 1);
    }
    // SAFETY: the process handle remains owned and live until this completes.
    match unsafe { WaitForSingleObject(process, INFINITE) } {
        0 => Ok(()),
        u32::MAX => Err(io::Error::last_os_error()),
        result => Err(io::Error::other(format!(
            "unexpected process wait result during cleanup: {result}"
        ))),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum CancelWriterOutcome {
    Joined,
    TimedOutDetached,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn cancel_input_writer_with_timeout(
    writer: std::thread::JoinHandle<()>,
    cancel_flag: Option<&AtomicBool>,
    timeout: Duration,
) -> CancelWriterOutcome {
    if let Some(flag) = cancel_flag {
        flag.store(true, Ordering::Release);
    }
    let deadline = Instant::now() + timeout;
    let thread = writer.as_raw_handle() as *mut c_void;
    while !writer.is_finished() {
        // SAFETY: `thread` is the live OS thread handle owned by `writer` for
        // the duration of this loop prior to joining or detaching it.
        let _ = unsafe { CancelSynchronousIo(thread) };
        if writer.is_finished() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(writer);
            return CancelWriterOutcome::TimedOutDetached;
        }
        std::thread::sleep(Duration::from_millis(1).min(remaining));
    }
    let _ = writer.join();
    CancelWriterOutcome::Joined
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_all_cancellable(
    handle: *mut c_void,
    bytes: &[u8],
    cancel: Option<&AtomicBool>,
) -> io::Result<usize> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "pty input write canceled",
            ));
        }
        let end = (offset + IO_CHUNK_BYTES).min(bytes.len());
        let mut written: u32 = 0;
        // SAFETY: `bytes[offset..end]` is a live slice and `written` is a live
        // out-parameter. The handle is owned by the session for this call.
        let ok = unsafe {
            WriteFile(
                handle,
                bytes[offset..end].as_ptr() as *const c_void,
                (end - offset) as u32,
                &mut written,
                std::ptr::null_mut(),
            ) != 0
        };
        if !ok {
            return Err(io::Error::last_os_error());
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "pty input pipe accepted no bytes",
            ));
        }
        offset += written as usize;
    }
    Ok(offset)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct OwnedInputHandle(OwnedHandle);

impl OwnedInputHandle {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn write_all_cancellable(&mut self, bytes: &[u8], cancel: &AtomicBool) -> io::Result<usize> {
        write_all_cancellable(self.0.as_raw_handle().cast(), bytes, Some(cancel))
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn duplicate_input_handle(handle: *mut c_void) -> io::Result<OwnedInputHandle> {
    let mut duplicate: *mut c_void = std::ptr::null_mut();
    // SAFETY: both process handles are the current-process pseudo-handle;
    // `handle` is live and `duplicate` is a writable out-parameter.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } != 0;
    if !duplicated {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedInputHandle(OwnedHandle::from_raw_handle(duplicate as RawHandle)) })
}

/// Result of one `spawn_and_collect` run.
#[derive(Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PtyOutput {
    pub bytes: Vec<u8>,
    pub exit_code: u32,
    pub process_id: u32,
    pub size: PtySize,
    pub output_truncated: bool,
}

/// Spawn `command_line` under a pseudo-console, optionally write `input`,
/// collect output until exit (bounded by `timeout`), and tear the console
/// down.  This is the controlled lifecycle the acceptance test exercises.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn spawn_and_collect(
    command_line: &str,
    cwd: &Path,
    size: PtySize,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<PtyOutput> {
    let mut session = PtySession::spawn(command_line, cwd, size)?;
    let process_id = session.process_id();
    let size = session.size();
    if let Some(bytes) = input {
        if bytes.len() > MAX_WRITE_BYTES {
            bail!("pty input exceeds the {MAX_WRITE_BYTES}-byte limit");
        }
        if !session.input_write.is_null() {
            // The writer owns a duplicate; `read_until_exit` cancels it when
            // the child exits so console shutdown never waits on a full input
            // pipe that the child stopped reading.
            session.start_input_writer(bytes)?;
        }
    }
    let read = session.read_until_exit(timeout);
    let output_truncated = session.output_truncated;
    drop(session);
    let (bytes, exit_code) = read?;
    Ok(PtyOutput {
        bytes,
        exit_code,
        process_id,
        size,
        output_truncated,
    })
}

/// Validate a UTF-16 Windows environment block before passing it to
/// `CreateProcessW` with `CREATE_UNICODE_ENVIRONMENT`.
///
/// The block must either be an empty environment block (`[0, 0]`) or one or
/// more NUL-terminated `NAME=VALUE` UTF-16 entries followed by a terminating
/// NUL (double-NUL at the end) with no trailing bytes after the terminator.
/// Windows hidden per-drive entries such as `=C:=C:\...` (starting with `=`
/// followed by a non-empty name and a second `=`) are permitted.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_windows_env_block(block: &[u16]) -> io::Result<()> {
    const EQUALS: u16 = b'=' as u16;

    if block.len() < 2 || block[block.len() - 2..] != [0, 0] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "windows environment block must be double-NUL terminated",
        ));
    }
    if block.len() == 2 {
        return Ok(());
    }
    for entry in block[..block.len() - 2].split(|&unit| unit == 0) {
        if entry.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "windows environment block contains an empty entry or trailing data after double-NUL terminator",
            ));
        }
        if entry[0] == EQUALS {
            let has_hidden_name = matches!(
                entry[1..].iter().position(|&unit| unit == EQUALS),
                Some(pos) if pos > 0
            );
            if !has_hidden_name {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "windows environment block entry has an empty variable name",
                ));
            }
        } else if !entry.contains(&EQUALS) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "windows environment block entry is missing '='",
            ));
        }
    }
    Ok(())
}

/// Build the environment block `CreateProcessW` wants: double-NUL-terminated
/// `NAME=VALUE` UTF-16 pairs.  `None` inherits the parent environment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_env_block(pairs: &[(String, String)]) -> Option<Vec<u16>> {
    if pairs.is_empty() {
        return None;
    }
    let mut block: Vec<u16> = Vec::new();
    for (key, value) in pairs {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return None;
        }
        if value.contains('\0') {
            return None;
        }
        block.extend(OsString::from(format!("{key}={value}")).encode_wide());
        block.push(0);
    }
    block.push(0);
    Some(block)
}

/// The default interactive shell command line for this host (git-bash if
/// present, else cmd).  Kept next to the pty so the lifecycle owner and the
/// shell resolver stay in one place.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn default_shell_command() -> String {
    // The resolver in tools::shell_tools is crate-private; mirror its
    // Windows resolution here (CLAUDE_CODE_SHELL / SHELL, then git-bash)
    // rather than widening that function's visibility to serve this module.
    for key in ["CLAUDE_CODE_SHELL", "SHELL"] {
        if let Some(value) = std::env::var_os(key) {
            let path = PathBuf::from(&value);
            if path.exists() {
                return path.to_string_lossy().replace('/', "\\");
            }
        }
    }
    if let Some(shell) = find_windows_posix_shell() {
        return format!("{shell} -l").replace('/', "\\");
    }
    "cmd.exe /D /S /C".to_string()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn find_windows_posix_shell() -> Option<String> {
    let mut candidates = Vec::new();
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        candidates.push(
            PathBuf::from(program_files)
                .join("Git")
                .join("bin")
                .join("bash.exe"),
        );
    }
    if let Some(program_files_x86) = std::env::var_os("ProgramFiles(x86)") {
        candidates.push(
            PathBuf::from(program_files_x86)
                .join("Git")
                .join("bin")
                .join("bash.exe"),
        );
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local_app_data)
                .join("Programs")
                .join("Git")
                .join("bin")
                .join("bash.exe"),
        );
    }
    candidates
        .into_iter()
        .find(|path| path.exists())
        .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_tui_probe() {
        let Ok(exe) = std::env::var("CODENESS_TUI_PROBE_EXE") else {
            return;
        };
        let command = format!("\"{exe}\"");
        let mut pty = PtySession::spawn(
            &command,
            Path::new("E:\\test"),
            PtySize::new(100, 35).unwrap(),
        )
        .unwrap();
        let mut output = Vec::new();
        let drain = |pty: &mut PtySession, output: &mut Vec<u8>, duration: Duration| {
            let deadline = Instant::now() + duration;
            let mut buffer = [0u8; 8192];
            while Instant::now() < deadline {
                if pty.output_available().unwrap_or(0) > 0 {
                    let read = pty.read_output(&mut buffer).unwrap();
                    output.extend_from_slice(&buffer[..read]);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        drain(&mut pty, &mut output, Duration::from_secs(3));
        pty.write_input(b"/effort").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(800));
        output.extend_from_slice(b"\n--- IDLE EFFORT ---\n");
        pty.write_input(&[21]).unwrap();
        pty.write_input(b"hi\r").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(700));
        output.extend_from_slice(b"\n--- BUSY EFFORT ---\n");
        pty.write_input(b"/effort").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(800));
        pty.write_input(b"\r").unwrap();
        drain(&mut pty, &mut output, Duration::from_secs(3));
        let plain = String::from_utf8_lossy(&output);
        assert!(
            plain.contains("Effort"),
            "busy effort panel was not painted"
        );
        assert!(
            plain.contains("Effort set to") || plain.contains("Set effort level"),
            "busy effort confirmation did not complete"
        );
        output.extend_from_slice(b"\n--- AFTER EFFORT ---\n");
        pty.write_input(b"\x1b").unwrap();
        pty.write_input(&[21]).unwrap();
        pty.write_input(b"/status").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(500));
        pty.write_input(b"\r").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(1500));
        output.extend_from_slice(b"\n--- BUSY STATUS ---\n");
        pty.write_input(b"\x1b").unwrap();
        pty.write_input(&[21]).unwrap();
        pty.write_input(b"/model").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(700));
        pty.write_input(b"\r").unwrap();
        drain(&mut pty, &mut output, Duration::from_millis(1500));
        output.extend_from_slice(b"\n--- BUSY MODEL ---\n");
        let plain = String::from_utf8_lossy(&output);
        let directory = std::env::temp_dir().join("codeness-tui-probe");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("session.ansi"), &output).unwrap();
        assert!(
            plain.contains("Select model"),
            "busy /model did not open the model picker"
        );
        pty.write_input(b"\r").unwrap();
        drain(&mut pty, &mut output, Duration::from_secs(8));
        output.extend_from_slice(b"\n--- MODEL SELECTED ---\n");
        let directory = std::env::temp_dir().join("codeness-tui-probe");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("session.ansi"), &output).unwrap();
        let selected = String::from_utf8_lossy(&output).contains("Set model to");
        pty.write_input(b"\x1b").unwrap();
        pty.write_input(&[21]).unwrap();
        pty.write_input(b"/status\r").unwrap();
        drain(&mut pty, &mut output, Duration::from_secs(2));
        output.extend_from_slice(b"\n--- AFTER MODEL ---\n");
        let directory = std::env::temp_dir().join("codeness-tui-probe");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("session.ansi"), &output).unwrap();
        assert!(selected, "busy /model selection did not produce an outcome");
        pty.write_input(b"/exit\r").unwrap();
        let _ = pty.read_until_exit(Duration::from_secs(3));
        let directory = std::env::temp_dir().join("codeness-tui-probe");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("session.ansi"), &output).unwrap();
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn validate_env_block_accepts_valid_entries_and_build_env_block() {
        validate_windows_env_block(&utf16("FOO=bar\0\0")).expect("single entry should pass");
        validate_windows_env_block(&utf16("FOO=bar\0BAZ=1=2\0EMPTY=\0\0"))
            .expect("multiple entries with embedded '=' and empty value should pass");

        let built = build_env_block(&[
            ("FOO".to_string(), "bar".to_string()),
            ("EMPTY".to_string(), String::new()),
            ("NESTED".to_string(), "a=b=c".to_string()),
        ])
        .expect("build_env_block should succeed");
        validate_windows_env_block(&built).expect("build_env_block output must validate");
    }

    #[test]
    fn validate_env_block_accepts_empty_double_nul_block() {
        validate_windows_env_block(&[0, 0]).expect("empty environment block [0, 0] is valid");
    }

    #[test]
    fn validate_env_block_accepts_windows_drive_cwd_entries() {
        validate_windows_env_block(&utf16("=C:=C:\\Windows\0PATH=C:\\Windows\\System32\0\0"))
            .expect("drive-cwd entry should pass");
        validate_windows_env_block(&utf16("=::=::\\\0=D:=D:\\work\0=ExitCode=00000000\0\0"))
            .expect("Windows hidden '=' entries should pass");
    }

    #[test]
    fn validate_env_block_rejects_missing_or_single_nul_termination() {
        for bad in [
            Vec::new(),
            vec![0],
            utf16("FOO=bar"),
            utf16("FOO=bar\0"),
            utf16("FOO=bar\0BAZ=1\0"),
        ] {
            let err = validate_windows_env_block(&bad).expect_err("unterminated block must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn validate_env_block_rejects_trailing_bytes_and_empty_entries() {
        for bad in [
            utf16("FOO=bar\0\0X"),
            utf16("FOO=bar\0\0BAR=baz\0\0"),
            utf16("FOO=bar\0\0\0"),
            utf16("\0FOO=bar\0\0"),
            vec![0, 0, 0],
        ] {
            let err =
                validate_windows_env_block(&bad).expect_err("trailing data or empty entry fails");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn validate_env_block_rejects_missing_equals_and_empty_keys() {
        for bad in [
            utf16("FOOBAR\0\0"),
            utf16("=val\0\0"),
            utf16("=\0\0"),
            utf16("==val\0\0"),
            utf16("OK=1\0BAD\0\0"),
            utf16("OK=1\0=empty\0\0"),
        ] {
            let err = validate_windows_env_block(&bad).expect_err("malformed entry must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn spawn_with_env_rejects_invalid_env_block_fail_closed() {
        for bad in [
            utf16("FOO=bar\0"),
            utf16("=val\0\0"),
            utf16("NO_EQUALS\0\0"),
        ] {
            let err = match PtySession::spawn_with_env(
                "cmd.exe /D /S /C echo should-not-run",
                Path::new(""),
                PtySize::default_size(),
                Some(&bad),
            ) {
                Ok(_) => panic!("invalid env_block must fail before spawning"),
                Err(err) => err,
            };
            let io_err = err
                .root_cause()
                .downcast_ref::<io::Error>()
                .expect("root cause should be io::Error");
            assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn cancel_input_writer_joins_blocked_pipe_writer_promptly() {
        let mut read_end: *mut c_void = std::ptr::null_mut();
        let mut write_end: *mut c_void = std::ptr::null_mut();
        let security = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: std::ptr::null_mut(),
            inherit_handle: 0,
        };
        let ok = unsafe { CreatePipe(&mut read_end, &mut write_end, &security, 4096) != 0 };
        assert!(ok, "CreatePipe should succeed");
        let _read_guard = unsafe { OwnedHandle::from_raw_handle(read_end as RawHandle) };
        let mut write_guard =
            OwnedInputHandle(unsafe { OwnedHandle::from_raw_handle(write_end as RawHandle) });

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let writer = std::thread::Builder::new()
            .name("test-pty-blocked-writer".into())
            .spawn(move || {
                let payload = vec![b'x'; 128 * 1024];
                let _ = started_tx.send(());
                let _ = write_guard.write_all_cancellable(&payload, &cancel_worker);
            })
            .expect("spawn blocked writer thread");

        started_rx.recv().expect("writer thread started");
        std::thread::sleep(Duration::from_millis(20));

        let started = Instant::now();
        let outcome =
            cancel_input_writer_with_timeout(writer, Some(&cancel), Duration::from_secs(2));
        assert_eq!(outcome, CancelWriterOutcome::Joined);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "blocked pipe writer should cancel and join promptly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cancel_input_writer_detaches_wedged_thread_at_deadline() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let writer = std::thread::Builder::new()
            .name("test-pty-wedged-writer".into())
            .spawn(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            })
            .expect("spawn wedged writer thread");

        started_rx.recv().expect("wedged thread started");

        let started = Instant::now();
        let outcome =
            cancel_input_writer_with_timeout(writer, Some(&cancel), Duration::from_millis(50));
        let elapsed = started.elapsed();

        // Allow the detached test thread to exit cleanly.
        let _ = release_tx.send(());

        assert_eq!(outcome, CancelWriterOutcome::TimedOutDetached);
        assert!(cancel.load(Ordering::Acquire));
        assert!(
            elapsed < Duration::from_secs(1),
            "wedged writer cancellation should stay bounded, took {:?}",
            elapsed
        );
    }
}
