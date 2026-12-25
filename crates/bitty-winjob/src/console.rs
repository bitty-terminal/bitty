//! Parent-console adoption for the GUI-subsystem `bitty` binary (bitty#2929).
//!
//! `bitty.exe` links as a Windows GUI-subsystem executable so a Start
//! Menu/Search launch never allocates a console window (Windows Terminal)
//! before the Bitty window appears. The cost of that choice is that the same
//! process also starts without a console when it *is* run from a shell, so
//! `bitty --version`, `--help`, `doctor`, `list`, `ctl`, interactive `init`,
//! and error output would have nowhere to read or write. Startup therefore
//! adopts the parent console when one exists (or keeps an already-attached
//! console when `AttachConsole` returns `ERROR_ACCESS_DENIED`).
//!
//! Only raw `AttachConsole`, `GetStdHandle`, and `SetStdHandle` calls live in
//! `crate::ffi`; the device handles come from `std::fs::OpenOptions`, so this
//! module adds no `unsafe` surface of its own.

#![forbid(unsafe_code)]

#[cfg(any(windows, test))]
use std::collections::VecDeque;
#[cfg(windows)]
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as _;

#[cfg(windows)]
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
#[cfg(windows)]
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

/// Console input device a GUI process reads from when it owns a console.
const CONSOLE_IN_DEVICE: &str = "CONIN$";

/// Console output device a GUI process writes to when it owns a console.
const CONSOLE_OUT_DEVICE: &str = "CONOUT$";

/// Null device: the destination for a stream that has neither a console nor
/// a parent-supplied handle.
const NULL_DEVICE: &str = "NUL";

/// Win32 `ERROR_ACCESS_DENIED`: `AttachConsole(ATTACH_PARENT_PROCESS)` fails
/// with this code when the calling process is already attached to a console
/// (for example via a console wrapper or inherited console).
#[cfg(windows)]
const ERROR_ACCESS_DENIED_CODE: i32 = i32::from_ne_bytes(ERROR_ACCESS_DENIED.to_ne_bytes());
#[cfg(not(windows))]
const ERROR_ACCESS_DENIED_CODE: i32 = 5;

/// Share flags required when opening `CONIN$` / `CONOUT$` (and compatible with
/// `NUL`): `FILE_SHARE_READ | FILE_SHARE_WRITE`, without `FILE_SHARE_DELETE`.
#[cfg(windows)]
const CONSOLE_SHARE_MODE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
#[cfg(not(windows))]
const CONSOLE_SHARE_MODE: u32 = 0x1 | 0x2;

#[cfg(windows)]
const _: () = {
    assert!(ERROR_ACCESS_DENIED_CODE == 5);
    assert!(CONSOLE_SHARE_MODE == 0x3);
};

/// Outcome of [`adopt_parent_console`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleStreams {
    /// A parent or inherited console is attached: missing streams now use it.
    Attached,
    /// No parent console (launched from Explorer/Search): missing streams
    /// use the null device.
    Detached,
}

impl ConsoleStreams {
    /// True when a console was adopted or already attached.
    #[must_use]
    pub fn attached(self) -> bool {
        matches!(self, Self::Attached)
    }
}

/// Logical standard stream adopted on Windows startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StandardStream {
    Input,
    Output,
    Error,
}

#[cfg(windows)]
impl StandardStream {
    const fn std_handle(self) -> STD_HANDLE {
        match self {
            Self::Input => STD_INPUT_HANDLE,
            Self::Output => STD_OUTPUT_HANDLE,
            Self::Error => STD_ERROR_HANDLE,
        }
    }
}

/// Device open parameters for one missing standard stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamAdoptSpec {
    stream: StandardStream,
    device: &'static str,
    read: bool,
    write: bool,
    share_mode: u32,
}

/// Classifies an `AttachConsole(ATTACH_PARENT_PROCESS)` result into
/// [`ConsoleStreams`].
///
/// `Ok(())` means the parent console was attached; `ERROR_ACCESS_DENIED` means
/// the process is already attached to a console (for example when launched
/// through a console wrapper). Any other error means there is no console to
/// adopt (`Detached`).
fn classify_attach_result(result: &io::Result<()>) -> ConsoleStreams {
    match result {
        Ok(()) => ConsoleStreams::Attached,
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED_CODE) => {
            ConsoleStreams::Attached
        }
        Err(_) => ConsoleStreams::Detached,
    }
}

/// Builds the ordered adoption specs for standard input, output, and error.
fn stream_specs(streams: ConsoleStreams) -> [StreamAdoptSpec; 3] {
    [
        StreamAdoptSpec {
            stream: StandardStream::Input,
            device: match streams {
                ConsoleStreams::Attached => CONSOLE_IN_DEVICE,
                ConsoleStreams::Detached => NULL_DEVICE,
            },
            read: true,
            write: true,
            share_mode: CONSOLE_SHARE_MODE,
        },
        StreamAdoptSpec {
            stream: StandardStream::Output,
            device: match streams {
                ConsoleStreams::Attached => CONSOLE_OUT_DEVICE,
                ConsoleStreams::Detached => NULL_DEVICE,
            },
            read: true,
            write: true,
            share_mode: CONSOLE_SHARE_MODE,
        },
        StreamAdoptSpec {
            stream: StandardStream::Error,
            device: match streams {
                ConsoleStreams::Attached => CONSOLE_OUT_DEVICE,
                ConsoleStreams::Detached => NULL_DEVICE,
            },
            read: true,
            write: true,
            share_mode: CONSOLE_SHARE_MODE,
        },
    ]
}

/// Adopts the parent console, when there is one, and makes the process
/// standard streams usable either way (bitty#2929).
///
/// - `AttachConsole(ATTACH_PARENT_PROCESS)` is the documented way for a GUI
///   process to share the console of the shell that started it; when it fails
///   with `ERROR_ACCESS_DENIED`, the process already owns/shares a console.
/// - A stream the parent already wired (a pipe, `> out.txt`, `< in.txt`, a CI
///   capture) is left untouched, so redirection and piping keep working.
/// - A stream that is missing is pointed at `CONIN$` (stdin) / `CONOUT$`
///   (stdout, stderr) when attached, and at `NUL` otherwise, opened read+write
///   with `FILE_SHARE_READ | FILE_SHARE_WRITE` (never `FILE_SHARE_DELETE`).
///
/// Best-effort by design: a failed device open or handle install leaves that
/// stream as it was. Never panics, never allocates a console.
#[cfg(windows)]
#[must_use]
pub fn adopt_parent_console() -> ConsoleStreams {
    let streams = classify_attach_result(&crate::ffi::attach_parent_console());
    let mut adopted: Vec<File> = Vec::new();
    for spec in stream_specs(streams) {
        let which = spec.stream.std_handle();
        if !crate::ffi::standard_stream_missing(which) {
            continue;
        }
        // `CONIN$`/`CONOUT$`/`NUL` are opened read+write with
        // `FILE_SHARE_READ | FILE_SHARE_WRITE` (without `FILE_SHARE_DELETE`):
        // that is the documented `CreateFile` form for console device handles.
        let Ok(file) = OpenOptions::new()
            .read(spec.read)
            .write(spec.write)
            .share_mode(spec.share_mode)
            .open(spec.device)
        else {
            continue;
        };
        if crate::ffi::set_standard_stream(which, file.as_raw_handle()).is_ok() {
            adopted.push(file);
        }
    }
    // `SetStdHandle` stores the handle without taking ownership, so every
    // adopted device must stay open for as long as anything may read or write
    // the stream. Leaking one handle per missing stream for the process
    // lifetime is the cheapest correct answer here; a `static` would need a
    // lock for the same lifetime.
    std::mem::forget(adopted);
    streams
}

/// Console input bits a single-keypress picker must clear.
///
/// Line input and echo are what turn `bitty init` into a line-based wizard;
/// `ENABLE_PROCESSED_INPUT` turns `Ctrl-C` into a signal instead of the
/// `0x03` byte the key loops expect; quick-edit would let a mouse selection
/// freeze the console.
#[cfg(windows)]
const PICKER_INPUT_CLEAR: u32 =
    ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_QUICK_EDIT_MODE;

/// Console input bits a single-keypress picker must set.
///
/// `ENABLE_EXTENDED_FLAGS` is required for `SetConsoleMode` to honor the
/// quick-edit bit above; `ENABLE_VIRTUAL_TERMINAL_INPUT` makes `ReadFile`
/// deliver arrow/Home/End keys as the ANSI byte sequences the pickers already
/// parse (`ESC [ A`, ...), so no second key grammar is needed on Windows.
#[cfg(windows)]
const PICKER_INPUT_SET: u32 = ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT;

/// UTF-16 chunk size read from `ReadConsoleW` per refill.
///
/// Large enough to carry a whole ANSI escape sequence (`ESC [ ...`) or a
/// pasted word without splitting, small enough to stay on the stack.
#[cfg(windows)]
const CONSOLE_READ_UTF16_UNITS: usize = 64;

/// Bounded byte queue decoding UTF-16 `ReadConsoleW` chunks into UTF-8 bytes
/// (bitty#3314).
///
/// Reading through `std::io::StdinLock` split multi-byte VT arrow sequences
/// (`ESC [ A`) across `StdinLock`'s hidden internal buffer and the OS console
/// queue, making `PeekConsoleInputW` report empty after the leading `0x1b`.
/// Keeping the decoded bytes here lets readiness checks inspect buffered bytes
/// first without ever touching `StdinLock`.
#[cfg(any(windows, test))]
#[derive(Debug, Default)]
struct Utf16ByteQueue {
    bytes: VecDeque<u8>,
    pending_high_surrogate: Option<u16>,
}

#[cfg(any(windows, test))]
impl Utf16ByteQueue {
    fn has_buffered(&self) -> bool {
        !self.bytes.is_empty()
    }

    fn pop_byte(&mut self) -> Option<u8> {
        self.bytes.pop_front()
    }

    /// Flushes a dangling high surrogate as `U+FFFD` at EOF or read failure.
    fn flush_pending(&mut self) {
        if self.pending_high_surrogate.take().is_some() {
            let mut encode_buf = [0u8; 4];
            self.bytes.extend(
                char::REPLACEMENT_CHARACTER
                    .encode_utf8(&mut encode_buf)
                    .as_bytes(),
            );
        }
    }

    fn push_utf16(&mut self, units: &[u16]) {
        let mut encode_buf = [0u8; 4];
        for &unit in units {
            let ch = if let Some(high) = self.pending_high_surrogate.take() {
                if (0xDC00..=0xDFFF).contains(&unit) {
                    let combined =
                        0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                    char::from_u32(combined).unwrap_or(char::REPLACEMENT_CHARACTER)
                } else {
                    self.bytes.extend(
                        char::REPLACEMENT_CHARACTER
                            .encode_utf8(&mut encode_buf)
                            .as_bytes(),
                    );
                    if (0xD800..=0xDBFF).contains(&unit) {
                        self.pending_high_surrogate = Some(unit);
                        continue;
                    }
                    char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
            } else if (0xD800..=0xDBFF).contains(&unit) {
                self.pending_high_surrogate = Some(unit);
                continue;
            } else {
                char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)
            };
            self.bytes
                .extend(ch.encode_utf8(&mut encode_buf).as_bytes());
        }
    }
}

/// Saved console modes restored when a picker gives stdin back (bitty#3310).
///
/// Holds both handles it changed so `Drop` restores exactly the mode that was
/// there before, including on an early return or a panic in the wizard, plus
/// the picker's own decoded input queue so multi-byte VT sequences read in one
/// `ReadConsoleW` call are never orphaned (bitty#3314).
#[cfg(windows)]
#[derive(Debug)]
pub struct PickerConsoleGuard {
    input_mode: u32,
    output_mode: Option<u32>,
    pending: Utf16ByteQueue,
}

#[cfg(windows)]
impl PickerConsoleGuard {
    /// True when bytes from a previous `ReadConsoleW` call are already waiting.
    #[must_use]
    pub fn has_buffered_input(&self) -> bool {
        self.pending.has_buffered()
    }

    /// Reads one UTF-8 byte directly from the console input stream, draining
    /// buffered bytes from earlier multi-byte reads before calling
    /// `ReadConsoleW`. Returns `None` on EOF or I/O error (after flushing any
    /// trailing unpaired high surrogate as `U+FFFD`).
    pub fn read_key_byte(&mut self) -> Option<u8> {
        if let Some(byte) = self.pending.pop_byte() {
            return Some(byte);
        }
        let mut units = [0u16; CONSOLE_READ_UTF16_UNITS];
        loop {
            match crate::ffi::read_console_utf16(&mut units) {
                Ok(0) | Err(_) => {
                    self.pending.flush_pending();
                    return self.pending.pop_byte();
                }
                Ok(read) => {
                    self.pending.push_utf16(&units[..read]);
                    if let Some(byte) = self.pending.pop_byte() {
                        return Some(byte);
                    }
                }
            }
        }
    }

    /// Whether a byte is already buffered or a key-down record arrives within
    /// `timeout_ms`.
    #[must_use]
    pub fn wait_for_key_byte(&mut self, timeout_ms: u32) -> bool {
        self.pending.has_buffered() || crate::ffi::wait_for_console_input(timeout_ms)
    }
}

#[cfg(windows)]
impl Drop for PickerConsoleGuard {
    fn drop(&mut self) {
        let _ = crate::ffi::set_console_mode(STD_INPUT_HANDLE, self.input_mode);
        if let Some(mode) = self.output_mode {
            let _ = crate::ffi::set_console_mode(STD_OUTPUT_HANDLE, mode);
        }
    }
}

/// Enters the console equivalent of cbreak mode for an interactive picker.
///
/// Input loses line buffering, echo, processed input, and quick-edit, and
/// gains virtual-terminal input; output gains virtual-terminal processing so
/// the pickers' cursor-up/clear-line repaints work in a stock console host.
///
/// Returns `Err` when stdin or stdout is not a console (piped or redirected)
/// or when the host rejects a mode (an older conhost without VT input), so the
/// caller can keep its line loop. A half-applied setup restores what it
/// changed before returning.
#[cfg(windows)]
pub fn enter_picker_input() -> io::Result<PickerConsoleGuard> {
    let input_mode = crate::ffi::console_mode(STD_INPUT_HANDLE)?;
    let output_mode = crate::ffi::console_mode(STD_OUTPUT_HANDLE)?;
    let picker_input = (input_mode & !PICKER_INPUT_CLEAR) | PICKER_INPUT_SET;
    crate::ffi::set_console_mode(STD_INPUT_HANDLE, picker_input)?;
    let picker_output = output_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    if let Err(error) = crate::ffi::set_console_mode(STD_OUTPUT_HANDLE, picker_output) {
        let _ = crate::ffi::set_console_mode(STD_INPUT_HANDLE, input_mode);
        return Err(error);
    }
    Ok(PickerConsoleGuard {
        input_mode,
        output_mode: Some(output_mode),
        pending: Utf16ByteQueue::default(),
    })
}

/// Saved stdout mode restored when a wizard hands the console back
/// (bitty#3310 review).
#[cfg(windows)]
#[derive(Debug)]
pub struct VtOutputGuard {
    output_mode: u32,
}

#[cfg(windows)]
impl Drop for VtOutputGuard {
    fn drop(&mut self) {
        let _ = crate::ffi::set_console_mode(STD_OUTPUT_HANDLE, self.output_mode);
    }
}

/// Enables virtual-terminal processing on stdout for the caller's whole scope.
///
/// [`enter_picker_input`] enables it only while a picker holds stdin, but the
/// `bitty init` in-place step echo repaints with cursor-up/clear-line escapes
/// after a picker has already handed the console back. This guard keeps the
/// mode for the wizard instead: `Drop` restores exactly the mode that was
/// there before, including on an early return or a panic.
///
/// Returns `Err` when stdout is not a console or the host rejects the mode, so
/// the caller can keep writing plain lines.
#[cfg(windows)]
pub fn enter_vt_output() -> io::Result<VtOutputGuard> {
    let output_mode = crate::ffi::console_mode(STD_OUTPUT_HANDLE)?;
    let enabled = output_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    crate::ffi::set_console_mode(STD_OUTPUT_HANDLE, enabled)?;
    Ok(VtOutputGuard { output_mode })
}

/// True when stdin is a console this process can put in picker mode.
#[cfg(windows)]
#[must_use]
pub fn is_console_input() -> bool {
    crate::ffi::console_mode(STD_INPUT_HANDLE).is_ok()
}

/// Whether a key press is already queued (never blocks).
///
/// Only a key-down record produces bytes for the pickers' non-line-mode read;
/// key-up, focus, and mouse records are skipped so a readiness report always
/// means the next read returns without waiting.
#[cfg(windows)]
#[must_use]
pub fn input_pending() -> bool {
    crate::ffi::console_has_key_press()
}

/// Whether a key is waiting, blocking at most `timeout_ms`.
#[cfg(windows)]
#[must_use]
pub fn wait_for_key(timeout_ms: u32) -> bool {
    crate::ffi::wait_for_console_input(timeout_ms)
}

/// Visible size `(rows, columns)` of the console window, when stdout has one.
#[cfg(windows)]
#[must_use]
pub fn viewport_size() -> Option<(u16, u16)> {
    crate::ffi::console_viewport_size().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_result_treats_ok_and_access_denied_as_attached() {
        let ok = classify_attach_result(&Ok(()));
        assert_eq!(ok, ConsoleStreams::Attached);
        assert!(ok.attached());

        let already_attached =
            classify_attach_result(&Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED_CODE)));
        assert_eq!(already_attached, ConsoleStreams::Attached);
        assert!(already_attached.attached());
    }

    #[test]
    fn attach_result_treats_other_errors_as_detached() {
        for raw in [6, 31] {
            let detached = classify_attach_result(&Err(io::Error::from_raw_os_error(raw)));
            assert_eq!(detached, ConsoleStreams::Detached);
            assert!(!detached.attached());
        }

        let synthetic = classify_attach_result(&Err(io::Error::other("no parent console")));
        assert_eq!(synthetic, ConsoleStreams::Detached);
        assert!(!synthetic.attached());
    }

    #[test]
    fn stream_specs_map_handles_and_share_mode() {
        let attached = stream_specs(ConsoleStreams::Attached);
        assert_eq!(
            attached,
            [
                StreamAdoptSpec {
                    stream: StandardStream::Input,
                    device: "CONIN$",
                    read: true,
                    write: true,
                    share_mode: 0x3,
                },
                StreamAdoptSpec {
                    stream: StandardStream::Output,
                    device: "CONOUT$",
                    read: true,
                    write: true,
                    share_mode: 0x3,
                },
                StreamAdoptSpec {
                    stream: StandardStream::Error,
                    device: "CONOUT$",
                    read: true,
                    write: true,
                    share_mode: 0x3,
                },
            ]
        );

        let detached = stream_specs(ConsoleStreams::Detached);
        assert_eq!(detached, expected_detached());
    }

    fn expected_detached() -> [StreamAdoptSpec; 3] {
        [
            StreamAdoptSpec {
                stream: StandardStream::Input,
                device: "NUL",
                read: true,
                write: true,
                share_mode: 0x3,
            },
            StreamAdoptSpec {
                stream: StandardStream::Output,
                device: "NUL",
                read: true,
                write: true,
                share_mode: 0x3,
            },
            StreamAdoptSpec {
                stream: StandardStream::Error,
                device: "NUL",
                read: true,
                write: true,
                share_mode: 0x3,
            },
        ]
    }

    #[test]
    fn utf16_queue_preserves_arrow_escape_burst() {
        let mut queue = Utf16ByteQueue::default();
        let arrow_up: Vec<u16> = "\x1b[A".encode_utf16().collect();
        queue.push_utf16(&arrow_up);
        assert!(queue.has_buffered());
        assert_eq!(queue.pop_byte(), Some(0x1b));
        assert!(queue.has_buffered());
        assert_eq!(queue.pop_byte(), Some(b'['));
        assert!(queue.has_buffered());
        assert_eq!(queue.pop_byte(), Some(b'A'));
        assert!(!queue.has_buffered());
        assert_eq!(queue.pop_byte(), None);
    }

    #[test]
    fn utf16_queue_handles_split_surrogate_and_cjk() {
        let mut queue = Utf16ByteQueue::default();
        // U+10437 (DESERET SMALL LETTER YEE) split across two ReadConsoleW chunks.
        queue.push_utf16(&[0xD801]);
        assert!(!queue.has_buffered());
        queue.push_utf16(&[0xDC37]);
        let mut got = Vec::new();
        while let Some(byte) = queue.pop_byte() {
            got.push(byte);
        }
        assert_eq!(String::from_utf8(got).expect("utf8"), "\u{10437}");

        // BMP CJK text.
        let cjk: Vec<u16> = "中文".encode_utf16().collect();
        queue.push_utf16(&cjk);
        let mut got = Vec::new();
        while let Some(byte) = queue.pop_byte() {
            got.push(byte);
        }
        assert_eq!(String::from_utf8(got).expect("utf8"), "中文");
    }

    #[test]
    fn utf16_queue_replaces_unpaired_surrogate() {
        let mut queue = Utf16ByteQueue::default();
        queue.push_utf16(&[0xD83D, u16::from(b'x')]);
        let mut got = Vec::new();
        while let Some(byte) = queue.pop_byte() {
            got.push(byte);
        }
        assert_eq!(String::from_utf8(got).expect("utf8"), "\u{FFFD}x");
    }

    #[test]
    fn utf16_queue_flushes_trailing_high_surrogate() {
        let mut queue = Utf16ByteQueue::default();
        queue.push_utf16(&[0xD83D]);
        assert!(!queue.has_buffered());
        queue.flush_pending();
        let mut got = Vec::new();
        while let Some(byte) = queue.pop_byte() {
            got.push(byte);
        }
        assert_eq!(String::from_utf8(got).expect("utf8"), "\u{FFFD}");
        // Flushing again is a no-op.
        queue.flush_pending();
        assert!(!queue.has_buffered());
    }
}
