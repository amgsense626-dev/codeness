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




































































































































































































































































































































































































































 
