//! Windows console output without a console-codepage round trip.
//!
//! The live band cannot hold `io::stdout()`'s process-global reentrant lock:
//! the host keeps that lock for a whole rich turn.  `CONOUT$` gives the band an
//! independent handle to the same screen buffer, but `WriteFile` on that handle
//! interprets UTF-8 bytes in the console output codepage (936 on the measured
//! legacy/Rust machine). For example, U+2801 and U+2026 become mojibake with
//! replacement bytes; the finding recorded `e9 89 81 3f` and `e9 88 a5 3f`.
//! Writing UTF-16 with `WriteConsoleW`, as Node's TTY
//! path does, preserves those code points.
//!
//! Redirected output is different: it must remain the original UTF-8 bytes.
//! The owner falls back to `io::stdout()` when no real console handle exists.

/// Decode as much of `pending ++ buf` as possible into UTF-16 code units.
///
/// A split code point remains in `pending`. Invalid input is consumed lossily
/// once, so a bad byte cannot permanently stall subsequent terminal output.
pub(crate) fn take_utf16_chunk(pending: &mut Vec<u8>, buf: &[u8]) -> Vec<u16> {
    pending.extend_from_slice(buf);
    let mut units = Vec::new();
    let mut consumed = 0;
    while consumed < pending.len() {
        match std::str::from_utf8(&pending[consumed..]) {
            Ok(text) => {
                units.extend(text.encode_utf16());
                consumed = pending.len();
            }
            Err(error) => {
                let valid_end = consumed + error.valid_up_to();
                let text = std::str::from_utf8(&pending[consumed..valid_end])
                    .expect("UTF-8 validator identified a valid prefix");
                units.extend(text.encode_utf16());
                consumed = valid_end;
                match error.error_len() {
                    Some(length) => {
                        units.push(0xfffd);
                        consumed += length;
                    }
                    None => break,
                }
            }
        }
    }
    // Compact once, retaining only the final undecidable UTF-8 sequence.
    pending.drain(..consumed);
    units
}

/// Bytes accepted by `Write` and their remaining native UTF-16 output.
///
/// Accepting UTF-8 and delivering console code units are separate commits.
/// Once bytes are accepted, a native error must retain their unwritten suffix
/// here instead of asking the caller to replay bytes already partly displayed.
#[cfg(any(windows, test))]
#[derive(Default)]
struct ConsoleWriteBuffer {
    pending_utf8: Vec<u8>,
    units: Vec<u16>,
    offset: usize,
}

#[cfg(any(windows, test))]
impl ConsoleWriteBuffer {
    fn drain_with(
        &mut self,
        mut write: impl FnMut(&[u16]) -> (usize, std::io::Result<()>),
    ) -> std::io::Result<()> {
        while self.offset < self.units.len() {
            let remaining = &self.units[self.offset..];
            let (written, result) = write(remaining);
            if written > remaining.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "WriteConsoleW reported too many UTF-16 code units",
                ));
            }
            // A native call can report accepted units alongside an error.
            // Account for that progress before propagating the failure.
            self.offset += written;
            result?;
            if written == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "WriteConsoleW wrote no UTF-16 code units",
                ));
            }
        }
        self.units.clear();
        self.offset = 0;
        Ok(())
    }

    fn write_with(
        &mut self,
        buf: &[u8],
        mut write: impl FnMut(&[u16]) -> (usize, std::io::Result<()>),
    ) -> std::io::Result<usize> {
        // Do not accept new bytes until the old accepted suffix has drained.
        // An error here means the caller still owns all of `buf` for retry.
        self.drain_with(&mut write)?;
        self.units = take_utf16_chunk(&mut self.pending_utf8, buf);
        // These bytes now belong to this buffer, even if native delivery is
        // temporarily blocked. `flush` retries only the stored UTF-16 debt.
        let _ = self.drain_with(write);
        Ok(buf.len())
    }
}

#[cfg(windows)]
mod windows {
    use std::io::{self, Write};

    use super::ConsoleWriteBuffer;

    #[link(name = "kernel32")]
    #[allow(clashing_extern_declarations)]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        fn GetConsoleMode(handle: *mut core::ffi::c_void, mode: *mut u32) -> i32;
        fn WriteConsoleW(
            handle: *mut core::ffi::c_void,
            buffer: *const u16,
            len: u32,
            written: *mut u32,
            reserved: *mut core::ffi::c_void,
        ) -> i32;
    }

    /// An independently opened console screen buffer, written as UTF-16.
    pub(crate) struct ConsoleHandleWriter {
        handle: *mut core::ffi::c_void,
        buffer: ConsoleWriteBuffer,
    }

    // A Windows console handle is valid across threads. The tty owner protects
    // the writer with a mutex, so neither the handle nor buffer is concurrent.
    unsafe impl Send for ConsoleHandleWriter {}

    impl Drop for ConsoleHandleWriter {
        fn drop(&mut self) {
            // Buffered bytes were accepted already; make one last best-effort
            // delivery attempt before closing the independent console handle.
            let _ = self.flush();
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    impl ConsoleHandleWriter {
        pub(crate) fn open() -> Option<Self> {
            const GENERIC_READ: u32 = 0x8000_0000;
            const GENERIC_WRITE: u32 = 0x4000_0000;
            const FILE_SHARE_READ: u32 = 1;
            const FILE_SHARE_WRITE: u32 = 2;
            const OPEN_EXISTING: u32 = 3;
            let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null_mut(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle.is_null() || handle as isize == -1 {
                return None;
            }
            let mut mode = 0;
            if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
                unsafe {
                    CloseHandle(handle);
                }
                return None;
            }
            Some(Self {
                handle,
                buffer: ConsoleWriteBuffer::default(),
            })
        }
    }

    fn write_console(handle: *mut core::ffi::c_void, units: &[u16]) -> (usize, io::Result<()>) {
        let mut written = 0;
        let requested = u32::try_from(units.len()).unwrap_or(u32::MAX);
        let ok = unsafe {
            WriteConsoleW(
                handle,
                units.as_ptr(),
                requested,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        let result = if ok == 0 {
            Err(io::Error::last_os_error())
        } else if written > requested {
            return (
                0,
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WriteConsoleW exceeded the requested UTF-16 count",
                )),
            );
        } else {
            Ok(())
        };
        (written as usize, result)
    }

    impl Write for ConsoleHandleWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let handle = self.handle;
            self.buffer
                .write_with(buf, |units| write_console(handle, units))
        }

        fn flush(&mut self) -> io::Result<()> {
            let handle = self.handle;
            self.buffer.drain_with(|units| write_console(handle, units))
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::ConsoleHandleWriter;





























































































































































































































 
