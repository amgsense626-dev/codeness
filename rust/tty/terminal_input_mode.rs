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
    use std::cell::Cell;
    use std::sync::{Arc, mpsc};
    use std::thread;

    fn read_mode(mode: &Cell<u32>) -> impl FnMut(isize) -> io::Result<u32> + '_ {
        move |_| Ok(mode.get())
    }

    fn write_mode<'a>(
        mode: &'a Cell<u32>,
        writes: &'a Mutex<Vec<(isize, u32)>>,
    ) -> impl FnMut(isize, u32) -> io::Result<()> + 'a {
        move |handle, value| {
            mode.set(value);
            writes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((handle, value));
            Ok(())
        }
    }

    #[test]
    fn nested_input_leases_restore_the_exact_original_mode_and_keep_outer_raw() {
        // Include QuickEdit, mouse, unknown future flags and an existing VT
        // input mode. Every bit outside our temporary raw mask must survive.
        for original in [0x00f7, 0x00f7 | VT_INPUT, 0x8000_00f7, 0x00f0] {
            let mut owners = InputOwners::default();
            let mode = Cell::new(original);
            let writes = Mutex::new(Vec::new());
            let active = (original & !RAW_FLAGS) | VT_INPUT;
            owners
                .acquire(17, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            owners
                .acquire(17, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            // An inner RawRestore may have re-enabled cooked flags. Releasing
            // its lease must restore outer raw before that owner reads again.
            mode.set(active | RAW_FLAGS);
            owners
                .release(17, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            owners
                .release(17, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            assert_eq!(
                *writes.lock().unwrap_or_else(|error| error.into_inner()),
                [(17, active), (17, active), (17, active), (17, original)]
            );
            assert_eq!(mode.get(), original);
            assert_eq!(owners.count, 0);
            assert_eq!(owners.original, None);
        }
    }

    #[test]
    fn failed_input_mode_transitions_do_not_forget_the_restore_baseline() {
        let mut owners = InputOwners::default();
        let mode = Cell::new(7);
        let writes = Mutex::new(Vec::new());
        assert!(
            owners
                .acquire(12, read_mode(&mode), |_, _| {
                    Err(io::Error::other("set failed"))
                })
                .is_err()
        );
        assert_eq!(owners.count, 0);
        owners
            .acquire(12, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        let error = owners
            .release(12, read_mode(&mode), |_, _| {
                Err(io::Error::other("restore failed"))
            })
            .unwrap_err();
        assert!(error.lease_released);
        assert_eq!(owners.original, Some(7));
        assert!(owners.reassert_pending);
        owners
            .recover_pending(read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        assert_eq!(mode.get(), 7);
        assert_eq!(owners.original, None);
    }

    #[test]
    fn nested_read_failure_never_writes_a_synthetic_zero_mode() {
        let mut owners = InputOwners::default();
        let mode = Cell::new(0x00f7);
        let writes = Mutex::new(Vec::new());
        owners
            .acquire(21, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        let active = mode.get();
        owners
            .acquire(21, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        let error = owners
            .release(
                21,
                |_| Err(io::Error::other("mode read failed")),
                |_, value| {
                    writes
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push((21, value));
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(error.lease_released);
        assert_eq!(owners.count, 1);
        assert!(owners.reassert_pending);
        let writes = writes.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(writes.as_slice(), [(21, active), (21, active)]);
        assert!(writes.iter().all(|(_, value)| *value != 0));
    }

    #[test]
    fn mouse_capture_mode_replacement_cannot_remove_an_active_vt_input_lease() {
        let mut owners = InputOwners::default();
        let mode = Cell::new(7);
        let writes = Mutex::new(Vec::new());
        owners
            .acquire(42, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        writes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        mode.set(0x0098);
        owners
            .reassert(42, mode.get(), write_mode(&mode, &writes))
            .unwrap();
        assert_eq!(
            *writes.lock().unwrap_or_else(|error| error.into_inner()),
            [(42, 0x0098 | VT_INPUT)]
        );
        owners
            .release(42, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        owners
            .reassert(42, 7, |_, _| {
                panic!("unowned console mode must remain untouched")
            })
            .unwrap();
    }

    #[test]
    fn composer_vt_input_survives_mouse_resets_nested_modals_and_editor_handoffs() {
        for original in [0x8000_00f7, 0x8000_00f7 | VT_INPUT] {
            let mut owners = InputOwners::default();
            // The main loop acquires its input lease just after enabling raw.
            let raw_baseline = original & !RAW_FLAGS;
            let mode = Cell::new(raw_baseline);
            let writes = Mutex::new(Vec::new());
            owners
                .acquire(42, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            assert_eq!(mode.get(), raw_baseline | VT_INPUT);

            // Crossterm's mouse enable replaces the mode with 0x98. The
            // composer must recover VT before it reads a bracketed paste.
            mode.set(0x0098);
            owners
                .reassert(42, mode.get(), write_mode(&mode, &writes))
                .unwrap();
            assert_eq!(mode.get(), 0x0098 | VT_INPUT);

            // Entering an external editor disables capture, then enables
            // cooked flags. Its input mode must have the caller's original
            // VT preference rather than our temporary VT bit.
            mode.set(mode.get() | RAW_FLAGS);
            let cooked_flags = mode.get() & !VT_INPUT;
            owners
                .suspend(42, mode.get(), write_mode(&mode, &writes))
                .unwrap();
            assert_eq!(mode.get(), cooked_flags | (original & VT_INPUT));
            assert_eq!(owners.count, 1, "the handoff must retain the owner");

            // Return to the composer and open/close a nested text modal.
            mode.set(mode.get() & !RAW_FLAGS);
            owners
                .reassert(42, mode.get(), write_mode(&mode, &writes))
                .unwrap();
            assert_eq!(mode.get(), (cooked_flags & !RAW_FLAGS) | VT_INPUT);
            owners
                .acquire(42, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            owners
                .release(42, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            assert_eq!(owners.count, 1);
            assert_ne!(mode.get() & VT_INPUT, 0);
            assert_eq!(mode.get() & RAW_FLAGS, 0);

            // InputGuard restores its raw baseline before RawModeGuard sets
            // cooked flags; together they restore the original console mode.
            owners
                .release(42, read_mode(&mode), write_mode(&mode, &writes))
                .unwrap();
            mode.set(mode.get() | RAW_FLAGS);
            assert_eq!(mode.get(), original);
        }
    }

    #[test]
    fn failed_vt_handoff_preserves_the_owner_and_can_be_retried() {
        let mut owners = InputOwners::default();
        let mode = Cell::new(0x00f0);
        let writes = Mutex::new(Vec::new());
        owners
            .acquire(42, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        mode.set(mode.get() | RAW_FLAGS);
        assert!(
            owners
                .suspend(42, mode.get(), |_, _| Err(io::Error::other("set failed")))
                .is_err()
        );
        assert_eq!(owners.count, 1);
        assert_eq!(owners.original, Some(0x00f0));
        owners
            .suspend(42, mode.get(), write_mode(&mode, &writes))
            .unwrap();
        assert_eq!(mode.get(), 0x00f7);
        assert!(
            owners
                .suspend(43, mode.get(), |_, _| panic!(
                    "different handle was changed"
                ))
                .is_err()
        );
        owners
            .reassert(42, mode.get(), write_mode(&mode, &writes))
            .unwrap();
        assert_eq!(mode.get(), 0x00f0 | VT_INPUT);
        owners
            .release(42, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        owners
            .suspend(42, 7, |_, _| panic!("unowned console mode was changed"))
            .unwrap();
    }

    #[test]
    fn active_input_lease_rejects_a_different_handle_before_reading_it() {
        let mut owners = InputOwners::default();
        let mode = Cell::new(0x00f7);
        let writes = Mutex::new(Vec::new());
        owners
            .acquire(3, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
        let touched_other_handle = Cell::new(false);
        let error = owners
            .acquire(
                4,
                |_| {
                    touched_other_handle.set(true);
                    Ok(0x1234)
                },
                |_, _| {
                    touched_other_handle.set(true);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!touched_other_handle.get());
        assert_eq!(owners.handle, Some(3));
        owners
            .release(3, read_mode(&mode), write_mode(&mode, &writes))
            .unwrap();
    }

    #[test]
    fn acquire_holds_owner_lock_across_handle_lookup_and_mode_read() {
        let owners = Arc::new(Mutex::new(InputOwners::default()));
        let (started_tx, started_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();
        let worker_owners = Arc::clone(&owners);
        let worker = thread::spawn(move || {
            acquire_input_owner(
                &worker_owners,
                || Ok(55),
                |_| {
                    started_tx.send(()).unwrap();
                    continue_rx.recv().unwrap();
                    Ok(0x00f7)
                },
                |_, _| Ok(()),
            )
            .unwrap()
        });
        started_rx.recv().unwrap();
        let lock_was_held = owners.try_lock().is_err();
        continue_tx.send(()).unwrap();
        let handle = worker.join().unwrap();
        assert!(lock_was_held);
        assert_eq!(handle, 55);
        release_input_owner(&owners, handle, |_| Ok(VT_INPUT), |_, _| Ok(())).unwrap();
    }

    #[test]
    fn nested_paste_leases_do_not_disable_an_already_owned_terminal_mode() {
        let mut owners = PasteOwners::default();
        let mut out = Vec::new();
        owners
            .acquire(|enabled| {
                out.push(enabled);
                Ok(())
            })
            .unwrap();
        owners
            .acquire(|enabled| {
                out.push(enabled);
                Ok(())
            })
            .unwrap();
        owners
            .release(|enabled| {
                out.push(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(out, [true]);
        owners
            .release(|enabled| {
                out.push(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(out, [true, false]);
    }

    #[test]
    fn failed_paste_enable_attempt_owes_a_disable_without_leaking_an_owner() {
        let mut owners = PasteOwners::default();
        let mut writes = Vec::new();
        assert!(
            owners
                .acquire(|enabled| {
                    writes.push(enabled);
                    if enabled {
                        Err(io::Error::other("flush failed"))
                    } else {
                        Ok(())
                    }
                })
                .is_err()
        );
        assert_eq!(writes, [true, false]);
        assert_eq!(owners.count, 0);
        assert!(!owners.restore_pending);
    }

    #[test]
    fn failed_paste_enable_rollback_is_retried_before_the_next_owner() {
        let mut owners = PasteOwners::default();
        let mut writes = Vec::new();
        let error = owners
            .acquire(|enabled| {
                writes.push(enabled);
                match writes.as_slice() {
                    [true] => Err(io::Error::other("enable flush failed")),
                    [true, false] => Err(io::Error::other("rollback flush failed")),
                    _ => Ok(()),
                }
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "enable flush failed");
        assert_eq!(owners.count, 0);
        assert!(owners.restore_pending);

        owners
            .acquire(|enabled| {
                writes.push(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(writes, [true, false, false, true]);
        assert_eq!(owners.count, 1);
        assert!(!owners.restore_pending);
    }

    #[test]
    fn failed_final_paste_disable_keeps_a_retryable_restore_debt() {
        let mut owners = PasteOwners::default();
        let mut out = Vec::new();
        owners
            .acquire(|enabled| {
                out.push(enabled);
                Ok(())
            })
            .unwrap();
        let error = owners
            .release(|enabled| {
                out.push(enabled);
                Err(io::Error::other("disable flush failed"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "disable flush failed");
        assert_eq!(owners.count, 0);
        assert!(owners.restore_pending);

        owners
            .recover_pending(|enabled| {
                out.push(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(out, [true, false, false]);
        assert!(!owners.restore_pending);
    }
}
