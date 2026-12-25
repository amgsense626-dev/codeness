//! Terminal modes belong to input owners, including startup dialogs before the
//! main TUI exists. An inner dialog must not disable its parent's paste or raw
//! mode, and a reader may resume only after the final lease has restored it.

use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    queue,
};

#[derive(Default)]
struct PasteOwners {
    count: usize,
    restore_pending: bool,
}

impl PasteOwners {
    fn recover_pending(&mut self, mut write: impl FnMut(bool) -> io::Result<()>) -> io::Result<()> {
        if self.count == 0 && self.restore_pending {
            write(false)?;
            self.restore_pending = false;
        }
        Ok(())
    }
}

impl PasteOwners {
    fn acquire(&mut self, mut write: impl FnMut(bool) -> io::Result<()>) -> io::Result<()> {
        self.recover_pending(&mut write)?;
        if self.count == 0 {
            if let Err(error) = write(true) {
                // An output flush can fail after the enable bytes reached the
                // terminal. No guard will be returned, so unwind it here.
                if write(false).is_err() {
                    self.restore_pending = true;
                }
                return Err(error);
            }
        }
        self.count += 1;
        Ok(())
    }

    fn release(&mut self, mut write: impl FnMut(bool) -> io::Result<()>) -> io::Result<()> {
        self.count = self
            .count
            .checked_sub(1)
            .expect("paste mode lease underflow");
        if self.count == 0 {
            if let Err(error) = write(false) {
                self.restore_pending = true;
                return Err(error);
            }
            self.restore_pending = false;
        }
        Ok(())
    }
}

fn paste_owners() -> &'static Mutex<PasteOwners> {
    static OWNERS: OnceLock<Mutex<PasteOwners>> = OnceLock::new();
    OWNERS.get_or_init(|| Mutex::new(PasteOwners::default()))
}

pub(super) struct PasteGuard;

fn write_paste(out: &mut impl Write, enabled: bool) -> io::Result<()> {
    if enabled {
        queue!(out, EnableBracketedPaste)?;
    } else {
        queue!(out, DisableBracketedPaste)?;
    }
    out.flush()
}

impl PasteGuard {
    pub(super) fn new(out: &mut impl Write) -> io::Result<Self> {
        paste_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .acquire(|enabled| write_paste(out, enabled))?;
        Ok(Self)
    }

    pub(super) fn suspend(&mut self, out: &mut impl Write) -> io::Result<()> {
        write_paste(out, false)
    }

    pub(super) fn resume(&mut self, out: &mut impl Write) -> io::Result<()> {
        write_paste(out, true)
    }
}

impl Drop for PasteGuard {
    fn drop(&mut self) {
        let mut owners = paste_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut failed = owners
            .release(|enabled| write_paste(&mut io::stdout(), enabled))
            .is_err();
        if failed {
            failed = owners
                .recover_pending(|enabled| write_paste(&mut io::stdout(), enabled))
                .is_err();
        }
        if failed {
            eprintln!(
                "codeness: could not restore bracketed paste mode while dropping an input guard"
            );
        }
    }
}

const RAW_FLAGS: u32 = 0x0001 | 0x0002 | 0x0004;
const VT_INPUT: u32 = 0x0200;

#[derive(Default)]
struct InputOwners {
    original: Option<u32>,
    handle: Option<isize>,
    count: usize,
    // A nested owner can end while reading/reasserting the current console
    // mode fails. Keep the remaining owner's mode debt so the next owner or
    // reader boundary can retry without inventing a mode value.
    reassert_pending: bool,
}

#[derive(Debug)]
struct InputReleaseError {
    error: io::Error,
    // A mode read/write can fail after the lease count has already been
    // decremented. Callers must then leave the lease disarmed and let the
    // pending mode repair run independently.
    lease_released: bool,
}

impl InputOwners {
    fn acquire(
        &mut self,
        handle: isize,
        mut read: impl FnMut(isize) -> io::Result<u32>,
        mut write: impl FnMut(isize, u32) -> io::Result<()>,
    ) -> io::Result<()> {
        // A previous final restore may have failed. Retry the exact saved
        // mode on its original handle before taking a fresh baseline.
        self.recover_pending(&mut read, &mut write)?;
        if self.count != 0 && self.handle != Some(handle) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "console input handle changed while a mode lease is active",
            ));
        }

        let next_count = self
            .count
            .checked_add(1)
            .ok_or_else(|| io::Error::other("console input mode lease count overflow"))?;
        let current = read(handle)?;
        write(handle, (current & !RAW_FLAGS) | VT_INPUT)?;
        if self.count == 0 {
            self.original = Some(current);
            self.handle = Some(handle);
        }
        self.count = next_count;
        self.reassert_pending = false;
        Ok(())
    }

    fn release(
        &mut self,
        handle: isize,
        mut read: impl FnMut(isize) -> io::Result<u32>,
        mut write: impl FnMut(isize, u32) -> io::Result<()>,
    ) -> Result<(), InputReleaseError> {
        let Some(remaining) = self.count.checked_sub(1) else {
            return Err(InputReleaseError {
                error: io::Error::new(io::ErrorKind::InvalidInput, "input mode lease underflow"),
                lease_released: false,
            });
        };
        if self.handle != Some(handle) {
            return Err(InputReleaseError {
                error: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "console input handle changed while a mode lease is active",
                ),
                lease_released: false,
            });
        }
        let Some(original) = self.original else {
            return Err(InputReleaseError {
                error: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "console input mode baseline is missing",
                ),
                lease_released: false,
            });
        };

        if remaining == 0 {
            // No fresh GetConsoleMode read is needed for the final release;
            // the exact baseline is authoritative even if querying the live
            // mode would fail during terminal shutdown.
            self.count = 0;
            return match write(handle, original) {
                Ok(()) => {
                    self.clear_baseline();
                    Ok(())
                }
                Err(error) => {
                    self.reassert_pending = true;
                    Err(InputReleaseError {
                        error,
                        lease_released: true,
                    })
                }
            };
        }

        self.count = remaining;
        let current = match read(handle) {
            Ok(current) => current,
            Err(error) => {
                self.reassert_pending = true;
                return Err(InputReleaseError {
                    error,
                    lease_released: true,
                });
            }
        };
        match write(handle, (current & !RAW_FLAGS) | VT_INPUT) {
            Ok(()) => {
                self.reassert_pending = false;
                Ok(())
            }
            Err(error) => {
                self.reassert_pending = true;
                Err(InputReleaseError {
                    error,
                    lease_released: true,
                })
            }
        }
    }

    fn recover_pending(
        &mut self,
        mut read: impl FnMut(isize) -> io::Result<u32>,
        mut write: impl FnMut(isize, u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.count == 0 {
            if let Some(original) = self.original {
                let Some(handle) = self.handle else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "pending console input restore handle is missing",
                    ));
                };
                write(handle, original)?;
                self.clear_baseline();
            }
            return Ok(());
        }
        if self.reassert_pending {
            let Some(handle) = self.handle else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "active console input mode handle is missing",
                ));
            };
            let current = read(handle)?;
            write(handle, (current & !RAW_FLAGS) | VT_INPUT)?;
            self.reassert_pending = false;
        }
        Ok(())
    }

    fn reassert(
        &mut self,
        handle: isize,
        current: u32,
        mut write: impl FnMut(isize, u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        if self.handle != Some(handle) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "console input handle changed while a mode lease is active",
            ));
        }
        write(handle, (current & !RAW_FLAGS) | VT_INPUT)?;
        self.reassert_pending = false;
        Ok(())
    }

    fn suspend(
        &mut self,
        handle: isize,
        current: u32,
        mut write: impl FnMut(isize, u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        if self.handle != Some(handle) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "console input handle changed while a mode lease is active",
            ));
        }
        let original = self.original.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "console input mode baseline is missing",
            )
        })?;
        // Crossterm's cooked transition only sets echo/line/processed flags.
        // Release our VT bit as well before a child or cooked handler reads,
        // preserving every other live flag and the original restore baseline.
        write(handle, (current & !VT_INPUT) | (original & VT_INPUT))?;
        self.reassert_pending = false;
        Ok(())
    }

    fn clear_baseline(&mut self) {
        self.original = None;
        self.handle = None;
        self.reassert_pending = false;
    }
}

// The Windows adapter calls these helpers so the handle lookup, mode read,
// owner bookkeeping, and SetConsoleMode transition share one critical section.
// Keeping the seam platform-independent lets tests exercise the production
// lock ordering with an injected console.
fn acquire_input_owner(
    owners: &Mutex<InputOwners>,
    get_handle: impl FnOnce() -> io::Result<isize>,
    mut read: impl FnMut(isize) -> io::Result<u32>,
    mut write: impl FnMut(isize, u32) -> io::Result<()>,
) -> io::Result<isize> {
    let mut owners = owners.lock().unwrap_or_else(|error| error.into_inner());
    owners.recover_pending(&mut read, &mut write)?;
    let handle = get_handle()?;
    owners.acquire(handle, &mut read, &mut write)?;
    Ok(handle)
}

fn release_input_owner(
    owners: &Mutex<InputOwners>,
    handle: isize,
    mut read: impl FnMut(isize) -> io::Result<u32>,
    mut write: impl FnMut(isize, u32) -> io::Result<()>,
) -> Result<(), InputReleaseError> {
    let mut owners = owners.lock().unwrap_or_else(|error| error.into_inner());
    owners.release(handle, &mut read, &mut write)
}

fn recover_input_owner(
    owners: &Mutex<InputOwners>,
    mut read: impl FnMut(isize) -> io::Result<u32>,
    mut write: impl FnMut(isize, u32) -> io::Result<()>,
) -> io::Result<()> {
    owners
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .recover_pending(&mut read, &mut write)
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(kind: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
    }

    fn owners() -> &'static Mutex<InputOwners> {
        static OWNERS: OnceLock<Mutex<InputOwners>> = OnceLock::new();
        OWNERS.get_or_init(|| Mutex::new(InputOwners::default()))
    }

    fn write(handle: isize, mode: u32) -> io::Result<()> {
        if unsafe { SetConsoleMode(handle as *mut c_void, mode) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn read(handle: isize) -> io::Result<u32> {
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle as *mut c_void, &mut mode) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(mode)
        }
    }

    fn standard_input_handle() -> io::Result<isize> {
        let handle = unsafe { GetStdHandle(-10_i32 as u32) };
        if handle.is_null() || handle as isize == -1 {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "standard input is not a valid console handle",
            ));
        }
        Ok(handle as isize)
    }

    pub(crate) struct InputGuard {
        handle: isize,
        active: bool,
    }

    impl InputGuard {
        pub(crate) fn new() -> io::Result<Self> {
            // The helper takes the owner lock before looking up stdin and
            // keeps it through GetConsoleMode/SetConsoleMode. This prevents
            // another thread from restoring the last lease between our mode
            // read and baseline capture.
            let handle = acquire_input_owner(owners(), standard_input_handle, read, write)?;
            Ok(Self {
                handle,
                active: true,
            })
        }

        /// Release this lease and report a console-mode restoration error to
        /// the caller. The lease is disarmed once its owner count is removed;
        /// a failed mode transition remains recorded for a later recovery.
        pub(crate) fn restore(&mut self) -> io::Result<()> {
            if !self.active {
                return Ok(());
            }
            match release_input_owner(owners(), self.handle, read, write) {
                Ok(()) => {
                    self.active = false;
                    Ok(())
                }
                Err(error) => {
                    if error.lease_released {
                        self.active = false;
                    }
                    Err(error.error)
                }
            }
        }
    }

    impl Drop for InputGuard {
        fn drop(&mut self) {
            let mut failed = self.restore().is_err();
            if failed && self.active {
                failed = self.restore().is_err();
            }
            // An explicit `restore()` may already have disarmed this guard
            // while leaving a recorded final-write debt. Drop still gives
            // that debt one bounded retry before leaving scope.
            if !self.active {
                failed = recover_input_owner(owners(), read, write).is_err();
            }
            if failed {
                eprintln!(
                    "codeness: could not restore console input mode while dropping an input guard"
                );
            }
        }
    }

    pub(crate) fn enabled(handle: *mut c_void) -> bool {
        let handle = handle as isize;
        if handle == 0 || handle == -1 {
            return false;
        }
        let mut owners = owners().lock().unwrap_or_else(|error| error.into_inner());
        if owners.count != 0 && owners.handle != Some(handle) {
            return false;
        }
        if owners.recover_pending(read, write).is_err() {
            return false;
        }
        read(handle).is_ok_and(|mode| mode & VT_INPUT != 0)
    }

    pub(crate) fn reassert_owned() -> io::Result<()> {
        let mut owners = owners().lock().unwrap_or_else(|error| error.into_inner());
        owners.recover_pending(read, write)?;
        if owners.count == 0 {
            return Ok(());
        }
        let handle = standard_input_handle()?;
        let current = read(handle)?;
        owners.reassert(handle, current, write)
    }

    pub(crate) fn suspend_owned() -> io::Result<()> {
        let mut owners = owners().lock().unwrap_or_else(|error| error.into_inner());
        owners.recover_pending(read, write)?;
        if owners.count == 0 {
            return Ok(());
        }
        let handle = standard_input_handle()?;
        let current = read(handle)?;
        owners.suspend(handle, current, write)
    }
}

#[cfg(windows)]
pub(super) use windows::InputGuard;
#[cfg(windows)]
pub(super) use windows::enabled as vt_input_enabled;
#[cfg(windows)]
pub(super) use windows::reassert_owned;
#[cfg(windows)]
pub(super) use windows::suspend_owned;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::{HashMap, VecDeque},
        sync::{Arc, Barrier, Mutex, TryLockError},
        thread,
    };

    const HANDLE_A: isize = 0x101;
    const HANDLE_B: isize = 0x202;
    const ORIGINAL_A: u32 = 0x0185;
    const ORIGINAL_B: u32 = 0x0042;
    const LIVE_MODE: u32 = 0x0296;

    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Call {
        Read(isize),
        Write(isize, u32),
    }

    #[derive(Default)]
    struct SyntheticWin32 {
        modes: HashMap<isize, u32>,
        calls: Vec<Call>,
        read_errors: VecDeque<&'static str>,
        write_errors: VecDeque<&'static str>,
    }

    impl SyntheticWin32 {
        fn with_mode(handle: isize, mode: u32) -> Self {
            let mut console = Self::default();
            console.modes.insert(handle, mode);
            console
        }

        fn read(&mut self, handle: isize) -> io::Result<u32> {
            self.calls.push(Call::Read(handle));
            if let Some(message) = self.read_errors.pop_front() {
                return Err(io::Error::other(message));
            }
            self.modes.get(&handle).copied().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "unknown synthetic handle")
            })
        }

        fn write(&mut self, handle: isize, mode: u32) -> io::Result<()> {
            self.calls.push(Call::Write(handle, mode));
            if let Some(message) = self.write_errors.pop_front() {
                return Err(io::Error::other(message));
            }
            let current = self.modes.get_mut(&handle).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "unknown synthetic handle")
            })?;
            *current = mode;
            Ok(())
        }

        fn set_mode(&mut self, handle: isize, mode: u32) {
            self.modes.insert(handle, mode);
        }

        fn mode(&self, handle: isize) -> u32 {
            self.modes[&handle]
        }

        fn clear_calls(&mut self) {
            self.calls.clear();
        }
    }

    fn owned_mode(current: u32) -> u32 {
        (current & !RAW_FLAGS) | VT_INPUT
    }

    fn acquire_synthetic(
        owners: &Mutex<InputOwners>,
        console: &Arc<Mutex<SyntheticWin32>>,
        handle: isize,
    ) -> io::Result<isize> {
        acquire_input_owner(
            owners,
            || Ok(handle),
            |handle| console.lock().unwrap().read(handle),
            |handle, mode| console.lock().unwrap().write(handle, mode),
        )
    }

    fn release_synthetic(
        owners: &Mutex<InputOwners>,
        console: &Arc<Mutex<SyntheticWin32>>,
        handle: isize,
    ) -> Result<(), InputReleaseError> {
        release_input_owner(
            owners,
            handle,
            |handle| console.lock().unwrap().read(handle),
            |handle, mode| console.lock().unwrap().write(handle, mode),
        )
    }

    fn recover_synthetic(
        owners: &Mutex<InputOwners>,
        console: &Arc<Mutex<SyntheticWin32>>,
    ) -> io::Result<()> {
        recover_input_owner(
            owners,
            |handle| console.lock().unwrap().read(handle),
            |handle, mode| console.lock().unwrap().write(handle, mode),
        )
    }

    #[test]
    fn nested_paste_owners_only_enable_once_and_disable_after_final_release() {
        let mut owners = PasteOwners::default();
        let mut transitions = Vec::new();

        owners
            .acquire(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();
        owners
            .acquire(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();

        assert_eq!(owners.count, 2);
        assert_eq!(transitions, vec![true]);

        owners
            .release(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();

        assert_eq!(owners.count, 1);
        assert_eq!(transitions, vec![true]);

        owners
            .release(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();

        assert_eq!(owners.count, 0);
        assert!(!owners.restore_pending);
        assert_eq!(transitions, vec![true, false]);
    }

    #[test]
    fn failed_initial_paste_enable_retries_failed_unwind_before_acquiring() {
        let mut owners = PasteOwners::default();
        let mut transitions = Vec::new();

        let error = owners
            .acquire(|enabled| {
                transitions.push(enabled);
                if enabled {
                    Err(io::Error::other("initial bracketed paste enable failed"))
                } else {
                    Err(io::Error::other("bracketed paste unwind failed"))
                }
            })
            .unwrap_err();

        assert_eq!(error.to_string(), "initial bracketed paste enable failed");
        assert_eq!(owners.count, 0);
        assert!(owners.restore_pending);
        assert_eq!(transitions, vec![true, false]);

        owners
            .acquire(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();

        assert_eq!(owners.count, 1);
        assert!(!owners.restore_pending);
        assert_eq!(transitions, vec![true, false, false, true]);

        owners
            .release(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(owners.count, 0);
        assert_eq!(transitions, vec![true, false, false, true, false]);
    }

    #[test]
    fn failed_final_paste_restore_is_retried_before_new_owner_enables() {
        let mut owners = PasteOwners::default();
        let mut transitions = Vec::new();
        owners
            .acquire(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();

        let error = owners
            .release(|enabled| {
                transitions.push(enabled);
                Err(io::Error::other("final bracketed paste restore failed"))
            })
            .unwrap_err();

        assert_eq!(error.to_string(), "final bracketed paste restore failed");
        assert_eq!(owners.count, 0);
        assert!(owners.restore_pending);
        assert_eq!(transitions, vec![true, false]);

        let retry_error = owners
            .recover_pending(|enabled| {
                transitions.push(enabled);
                Err(io::Error::other("bracketed paste retry failed"))
            })
            .unwrap_err();

        assert_eq!(retry_error.to_string(), "bracketed paste retry failed");
        assert!(owners.restore_pending);
        assert_eq!(transitions, vec![true, false, false]);

        owners
            .acquire(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();

        assert_eq!(owners.count, 1);
        assert!(!owners.restore_pending);
        assert_eq!(transitions, vec![true, false, false, false, true]);

        owners
            .release(|enabled| {
                transitions.push(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(owners.count, 0);
        assert_eq!(transitions, vec![true, false, false, false, true, false]);
    }

    #[test]
    fn paste_guard_suspend_and_resume_leave_lease_count_for_final_drop() {
        use std::mem::ManuallyDrop;

        let mut output = Vec::new();
        let mut guard = ManuallyDrop::new(PasteGuard::new(&mut output).unwrap());
        let count_after_acquire = paste_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .count;

        let suspend = guard.suspend(&mut output);
        let count_after_suspend = paste_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .count;
        let resume = guard.resume(&mut output);
        let count_after_resume = paste_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .count;

        // `ManuallyDrop` lets the test direct the final release into its byte
        // buffer instead of writing terminal control sequences to stdout.
        let mut owners = paste_owners()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let final_release = owners.release(|enabled| write_paste(&mut output, enabled));
        let final_count = owners.count;
        drop(owners);

        assert!(suspend.is_ok());
        assert!(resume.is_ok());
        assert!(final_release.is_ok());
        assert_eq!(count_after_acquire, 1);
        assert_eq!(count_after_suspend, count_after_acquire);
        assert_eq!(count_after_resume, count_after_acquire);
        assert_eq!(final_count, 0);
        assert_eq!(output, b"\x1b[?2004h\x1b[?2004l\x1b[?2004h\x1b[?2004l");
    }

    #[test]
    fn r04_acquire_release_schedule_has_single_reader_and_exact_baseline() {
        let owners = Arc::new(Mutex::new(InputOwners::default()));
        let console = Arc::new(Mutex::new(SyntheticWin32::with_mode(HANDLE_A, ORIGINAL_A)));
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        console.lock().unwrap().clear_calls();

        let read_captured = Arc::new(Barrier::new(2));
        let resume_acquire = Arc::new(Barrier::new(2));
        let release_started = Arc::new(Barrier::new(2));

        let second = {
            let owners = Arc::clone(&owners);
            let read_console = Arc::clone(&console);
            let write_console = Arc::clone(&console);
            let read_captured = Arc::clone(&read_captured);
            let resume_acquire = Arc::clone(&resume_acquire);
            thread::spawn(move || {
                acquire_input_owner(
                    &owners,
                    || Ok(HANDLE_A),
                    move |handle| {
                        let current = read_console.lock().unwrap().read(handle)?;
                        read_captured.wait();
                        resume_acquire.wait();
                        Ok(current)
                    },
                    move |handle, mode| write_console.lock().unwrap().write(handle, mode),
                )
            })
        };

        read_captured.wait();
        let read_holds_owner_lock = matches!(owners.try_lock(), Err(TryLockError::WouldBlock));

        let first_release = {
            let owners = Arc::clone(&owners);
            let console = Arc::clone(&console);
            let release_started = Arc::clone(&release_started);
            thread::spawn(move || {
                release_started.wait();
                release_synthetic(&owners, &console, HANDLE_A)
            })
        };
        release_started.wait();
        resume_acquire.wait();

        assert_eq!(second.join().unwrap().unwrap(), HANDLE_A);
        first_release.join().unwrap().unwrap();
        release_synthetic(&owners, &console, HANDLE_A).unwrap();

        assert!(read_holds_owner_lock);
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(
            console.lock().unwrap().calls,
            vec![
                Call::Read(HANDLE_A),
                Call::Write(HANDLE_A, owned_mode(ORIGINAL_A)),
                Call::Read(HANDLE_A),
                Call::Write(HANDLE_A, owned_mode(ORIGINAL_A)),
                Call::Write(HANDLE_A, ORIGINAL_A),
            ]
        );
        let owners = owners.lock().unwrap();
        assert_eq!(owners.count, 0);
        assert_eq!(owners.original, None);
        assert_eq!(owners.handle, None);
    }

    #[test]
    fn replacement_handle_cannot_join_or_release_active_owner() {
        let owners = Mutex::new(InputOwners::default());
        let console = Arc::new(Mutex::new(SyntheticWin32::with_mode(HANDLE_A, ORIGINAL_A)));
        console.lock().unwrap().set_mode(HANDLE_B, ORIGINAL_B);
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        console.lock().unwrap().clear_calls();

        let error = acquire_synthetic(&owners, &console, HANDLE_B).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(console.lock().unwrap().calls.is_empty());

        let error = release_synthetic(&owners, &console, HANDLE_B).unwrap_err();
        assert_eq!(error.error.kind(), io::ErrorKind::InvalidInput);
        assert!(!error.lease_released);
        assert!(console.lock().unwrap().calls.is_empty());

        release_synthetic(&owners, &console, HANDLE_A).unwrap();
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(console.lock().unwrap().mode(HANDLE_B), ORIGINAL_B);
        assert_eq!(
            console.lock().unwrap().calls,
            vec![Call::Write(HANDLE_A, ORIGINAL_A)]
        );
    }

    #[test]
    fn final_restore_failure_is_observable_and_retries_exact_baseline() {
        let owners = Mutex::new(InputOwners::default());
        let console = Arc::new(Mutex::new(SyntheticWin32::with_mode(HANDLE_A, ORIGINAL_A)));
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        console.lock().unwrap().clear_calls();
        console
            .lock()
            .unwrap()
            .read_errors
            .push_back("final restore unexpectedly read the mode");
        console
            .lock()
            .unwrap()
            .write_errors
            .push_back("final restore failed");

        let error = release_synthetic(&owners, &console, HANDLE_A).unwrap_err();
        assert_eq!(error.error.to_string(), "final restore failed");
        assert!(error.lease_released);
        {
            let owners = owners.lock().unwrap();
            assert_eq!(owners.count, 0);
            assert_eq!(owners.original, Some(ORIGINAL_A));
            assert_eq!(owners.handle, Some(HANDLE_A));
            assert!(owners.reassert_pending);
        }
        assert_eq!(
            console.lock().unwrap().mode(HANDLE_A),
            owned_mode(ORIGINAL_A)
        );

        console
            .lock()
            .unwrap()
            .write_errors
            .push_back("final recovery failed");
        let error = recover_synthetic(&owners, &console).unwrap_err();
        assert_eq!(error.to_string(), "final recovery failed");
        assert_eq!(owners.lock().unwrap().original, Some(ORIGINAL_A));

        recover_synthetic(&owners, &console).unwrap();
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(
            console.lock().unwrap().calls,
            vec![
                Call::Write(HANDLE_A, ORIGINAL_A),
                Call::Write(HANDLE_A, ORIGINAL_A),
                Call::Write(HANDLE_A, ORIGINAL_A),
            ]
        );
        let owners = owners.lock().unwrap();
        assert_eq!(owners.original, None);
        assert_eq!(owners.handle, None);
        assert!(!owners.reassert_pending);
    }

    #[test]
    fn nested_read_failure_is_observable_without_guessing_a_mode() {
        let owners = Mutex::new(InputOwners::default());
        let console = Arc::new(Mutex::new(SyntheticWin32::with_mode(HANDLE_A, ORIGINAL_A)));
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        console.lock().unwrap().set_mode(HANDLE_A, LIVE_MODE);
        console.lock().unwrap().clear_calls();
        console
            .lock()
            .unwrap()
            .read_errors
            .push_back("nested mode read failed");

        let error = release_synthetic(&owners, &console, HANDLE_A).unwrap_err();
        assert_eq!(error.error.to_string(), "nested mode read failed");
        assert!(error.lease_released);
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), LIVE_MODE);
        assert_eq!(console.lock().unwrap().calls, vec![Call::Read(HANDLE_A)]);
        {
            let owners = owners.lock().unwrap();
            assert_eq!(owners.count, 1);
            assert_eq!(owners.original, Some(ORIGINAL_A));
            assert!(owners.reassert_pending);
        }

        recover_synthetic(&owners, &console).unwrap();
        release_synthetic(&owners, &console, HANDLE_A).unwrap();
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(
            console.lock().unwrap().calls,
            vec![
                Call::Read(HANDLE_A),
                Call::Read(HANDLE_A),
                Call::Write(HANDLE_A, owned_mode(LIVE_MODE)),
                Call::Write(HANDLE_A, ORIGINAL_A),
            ]
        );
    }

    #[test]
    fn nested_write_and_recovery_failures_remain_observable() {
        let owners = Mutex::new(InputOwners::default());
        let console = Arc::new(Mutex::new(SyntheticWin32::with_mode(HANDLE_A, ORIGINAL_A)));
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        console.lock().unwrap().set_mode(HANDLE_A, LIVE_MODE);
        console.lock().unwrap().clear_calls();
        console
            .lock()
            .unwrap()
            .write_errors
            .push_back("nested mode write failed");

        let error = release_synthetic(&owners, &console, HANDLE_A).unwrap_err();
        assert_eq!(error.error.to_string(), "nested mode write failed");
        assert!(error.lease_released);
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), LIVE_MODE);
        assert!(owners.lock().unwrap().reassert_pending);

        console
            .lock()
            .unwrap()
            .write_errors
            .push_back("nested recovery failed");
        let error = recover_synthetic(&owners, &console).unwrap_err();
        assert_eq!(error.to_string(), "nested recovery failed");
        assert_eq!(owners.lock().unwrap().count, 1);
        assert_eq!(owners.lock().unwrap().original, Some(ORIGINAL_A));
        assert!(owners.lock().unwrap().reassert_pending);

        recover_synthetic(&owners, &console).unwrap();
        release_synthetic(&owners, &console, HANDLE_A).unwrap();
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(
            console.lock().unwrap().calls,
            vec![
                Call::Read(HANDLE_A),
                Call::Write(HANDLE_A, owned_mode(LIVE_MODE)),
                Call::Read(HANDLE_A),
                Call::Write(HANDLE_A, owned_mode(LIVE_MODE)),
                Call::Read(HANDLE_A),
                Call::Write(HANDLE_A, owned_mode(LIVE_MODE)),
                Call::Write(HANDLE_A, ORIGINAL_A),
            ]
        );
    }

    #[test]
    fn pending_final_restore_precedes_replacement_handle_baseline() {
        let owners = Mutex::new(InputOwners::default());
        let console = Arc::new(Mutex::new(SyntheticWin32::with_mode(HANDLE_A, ORIGINAL_A)));
        console.lock().unwrap().set_mode(HANDLE_B, ORIGINAL_B);
        acquire_synthetic(&owners, &console, HANDLE_A).unwrap();
        console
            .lock()
            .unwrap()
            .write_errors
            .push_back("final restore failed");
        let error = release_synthetic(&owners, &console, HANDLE_A).unwrap_err();
        assert!(error.lease_released);

        console
            .lock()
            .unwrap()
            .write_errors
            .push_back("old handle recovery failed");
        let mut handle_lookups = 0;
        let error = acquire_input_owner(
            &owners,
            || {
                handle_lookups += 1;
                Ok(HANDLE_B)
            },
            |handle| console.lock().unwrap().read(handle),
            |handle, mode| console.lock().unwrap().write(handle, mode),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "old handle recovery failed");
        assert_eq!(handle_lookups, 0);
        assert_eq!(owners.lock().unwrap().handle, Some(HANDLE_A));
        assert_eq!(owners.lock().unwrap().original, Some(ORIGINAL_A));

        console.lock().unwrap().clear_calls();
        assert_eq!(
            acquire_synthetic(&owners, &console, HANDLE_B).unwrap(),
            HANDLE_B
        );
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(
            console.lock().unwrap().mode(HANDLE_B),
            owned_mode(ORIGINAL_B)
        );
        assert_eq!(
            console.lock().unwrap().calls,
            vec![
                Call::Write(HANDLE_A, ORIGINAL_A),
                Call::Read(HANDLE_B),
                Call::Write(HANDLE_B, owned_mode(ORIGINAL_B)),
            ]
        );

        release_synthetic(&owners, &console, HANDLE_B).unwrap();
        assert_eq!(console.lock().unwrap().mode(HANDLE_A), ORIGINAL_A);
        assert_eq!(console.lock().unwrap().mode(HANDLE_B), ORIGINAL_B);
    }
}
