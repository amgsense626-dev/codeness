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
    let valid = match std::str::from_utf8(pending) {
        Ok(text) => {
            let units = text.encode_utf16().collect();
            pending.clear();
            return units;
        }
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        Err(_) => pending.len(),
    };
    let tail = pending.split_off(valid);
    let units = String::from_utf8_lossy(pending).encode_utf16().collect();
    *pending = tail;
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

#[cfg(test)]
mod tests {
    use super::{ConsoleWriteBuffer, take_utf16_chunk};
    use std::{collections::VecDeque, io};

    #[derive(Default)]
    struct MockConsole {
        steps: VecDeque<(usize, Option<io::ErrorKind>)>,
        accepted: Vec<u16>,
        attempts: Vec<Vec<u16>>,
    }

    impl MockConsole {
        fn send(&mut self, units: &[u16]) -> (usize, io::Result<()>) {
            self.attempts.push(units.to_vec());
            let (written, error) = self.steps.pop_front().unwrap_or((units.len(), None));
            if written <= units.len() {
                self.accepted.extend_from_slice(&units[..written]);
            }
            (
                written,
                error.map_or(Ok(()), |kind| {
                    Err(io::Error::new(kind, "fixture native error"))
                }),
            )
        }
    }

    #[test]
    fn accepted_utf8_retries_only_native_suffix_after_short_write_and_error() {
        let text = "A中🐱Z";
        let expected: Vec<u16> = text.encode_utf16().collect();
        let mut buffer = ConsoleWriteBuffer::default();
        let mut console = MockConsole {
            // The failed call explicitly accepted the high surrogate too.
            steps: [(2, None), (1, Some(io::ErrorKind::Other))].into(),
            ..Default::default()
        };
        assert_eq!(
            buffer
                .write_with(text.as_bytes(), |units| console.send(units))
                .unwrap(),
            text.len()
        );
        assert_eq!(buffer.offset, 3);
        assert_eq!(console.accepted, expected[..3]);
        assert_eq!(console.attempts[1], expected[2..]);

        console
            .steps
            .push_back((0, Some(io::ErrorKind::Interrupted)));
        assert_eq!(
            buffer
                .drain_with(|units| console.send(units))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(buffer.offset, 3);
        buffer.drain_with(|units| console.send(units)).unwrap();
        assert_eq!(console.attempts.last().unwrap(), &expected[3..]);
        assert_eq!(console.accepted, expected);
        assert!(buffer.units.is_empty());
        let calls = console.attempts.len();
        buffer.drain_with(|units| console.send(units)).unwrap();
        assert_eq!(
            console.attempts.len(),
            calls,
            "an empty flush must not replay output"
        );
    }

    #[test]
    fn failed_old_debt_drain_does_not_consume_new_utf8_or_its_split_tail() {
        let mut buffer = ConsoleWriteBuffer::default();
        let mut console = MockConsole {
            steps: [(0, Some(io::ErrorKind::Other))].into(),
            ..Default::default()
        };
        assert_eq!(
            buffer
                .write_with(&[b'A', 0xe4], |units| console.send(units))
                .unwrap(),
            2
        );
        assert_eq!(buffer.pending_utf8, [0xe4]);
        let continuation = [0xb8, 0xad, b'Z'];
        console.steps.push_back((0, Some(io::ErrorKind::Other)));
        assert!(
            buffer
                .write_with(&continuation, |units| console.send(units))
                .is_err()
        );
        assert_eq!(
            buffer.pending_utf8,
            [0xe4],
            "new bytes still belong to the caller"
        );
        assert_eq!(buffer.units, [u16::from(b'A')]);
        assert_eq!(buffer.offset, 0);

        assert_eq!(
            buffer
                .write_with(&continuation, |units| console.send(units))
                .unwrap(),
            3
        );
        assert!(buffer.pending_utf8.is_empty());
        assert_eq!(String::from_utf16(&console.accepted).unwrap(), "A中Z");
    }

    #[test]
    fn zero_native_write_retains_accepted_units_until_flush_recovers() {
        let mut buffer = ConsoleWriteBuffer::default();
        let mut console = MockConsole {
            steps: [(0, None), (0, None)].into(),
            ..Default::default()
        };
        assert_eq!(
            buffer
                .write_with(b"abc", |units| console.send(units))
                .unwrap(),
            3
        );
        assert_eq!(
            buffer
                .drain_with(|units| console.send(units))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WriteZero
        );
        assert_eq!(buffer.offset, 0);
        buffer.drain_with(|units| console.send(units)).unwrap();
        assert_eq!(String::from_utf16(&console.accepted).unwrap(), "abc");
    }

    #[test]
    fn flush_keeps_incomplete_utf8_until_later_input_completes_it() {
        let mut buffer = ConsoleWriteBuffer::default();
        let mut console = MockConsole::default();
        let cat = "🐱".as_bytes();
        assert_eq!(
            buffer
                .write_with(&cat[..3], |units| console.send(units))
                .unwrap(),
            3
        );
        buffer.drain_with(|units| console.send(units)).unwrap();
        assert!(console.attempts.is_empty());
        assert_eq!(buffer.pending_utf8, cat[..3]);
        assert_eq!(
            buffer
                .write_with(&cat[3..], |units| console.send(units))
                .unwrap(),
            1
        );
        assert_eq!(String::from_utf16(&console.accepted).unwrap(), "🐱");
    }

    #[test]
    fn untrusted_native_count_cannot_skip_the_accepted_suffix() {
        let mut buffer = ConsoleWriteBuffer::default();
        let mut console = MockConsole {
            steps: [(usize::MAX, None), (usize::MAX, None)].into(),
            ..Default::default()
        };
        assert_eq!(
            buffer
                .write_with(b"x", |units| console.send(units))
                .unwrap(),
            1
        );
        assert_eq!(
            buffer
                .drain_with(|units| console.send(units))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(buffer.offset, 0);
        buffer.drain_with(|units| console.send(units)).unwrap();
        assert_eq!(console.accepted, [u16::from(b'x')]);
    }

    #[test]
    fn console_bytes_preserve_braille_ellipsis_cjk_and_non_bmp() {
        let mut pending = Vec::new();
        let text = "\u{2801}\u{2802} Forming\u{2026} 中文 \u{1f431}";
        let units = take_utf16_chunk(&mut pending, text.as_bytes());
        assert!(pending.is_empty());
        assert_eq!(String::from_utf16(&units).unwrap(), text);
        assert_eq!(units[..2], [0x2801, 0x2802]);
        assert!(units.contains(&0x2026));
        assert!(units.ends_with(&[0xd83d, 0xdc31]));

        // These are the exact UTF-8 sequences expected on a ConPTY wire after
        // WriteConsoleW, not the CP936 decode/re-encode result.
        let bytes = String::from_utf16(&units).unwrap().into_bytes();
        assert_eq!(bytes, text.as_bytes());
        for mangled in [
            b"\xe9\x89\x85\x3f".as_slice(), // U+2801 measured through WriteFile.
            b"\xe9\x89\x81\x3f".as_slice(), // U+2802 from the parity finding.
            b"\xe9\x88\xa5\x3f".as_slice(), // U+2026 through WriteFile.
        ] {
            assert!(!bytes.windows(4).any(|w| w == mangled));
        }
    }

    #[test]
    fn split_utf8_is_not_decoded_as_two_replacement_characters() {
        for text in ["\u{2801}", "\u{2026}", "中", "\u{1f431}"] {
            for split in 1..text.len() {
                let mut pending = Vec::new();
                let mut units = take_utf16_chunk(&mut pending, &text.as_bytes()[..split]);
                units.extend(take_utf16_chunk(&mut pending, &text.as_bytes()[split..]));
                assert!(pending.is_empty(), "leftover tail for {text:?} at {split}");
                assert_eq!(String::from_utf16(&units).unwrap(), text);
            }
        }
    }
}
