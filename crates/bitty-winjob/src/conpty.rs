//! Safe ConPTY spawn over [`crate::ffi`]: the child joins its job atomically
//! at creation (CTX-0978, DEC-0101).
//!
//! `portable-pty` 0.9 spawns ConPTY children with fixed creation flags, so a
//! child assigned to a job afterwards runs its first instructions outside
//! it. This module replaces that spawn (and only that spawn) with a native
//! one built from the same recipe — anonymous pipes, `CreatePseudoConsole`,
//! `STARTF_USESTDHANDLES` with invalid stdio, no handle inheritance — plus a
//! two-entry process attribute list (pseudo-console and
//! `PROC_THREAD_ATTRIBUTE_JOB_LIST`), so the child is born inside `job` and
//! runs zero instructions outside it.
//!
//! The UTF-16 builders below are pure safe functions; every `unsafe` block
//! they rely on stays in [`crate::ffi`]. No raw `HANDLE` or pointer crosses
//! this module's API: pipes and the process travel as [`OwnedHandle`], the
//! console as an RAII [`PseudoConsole`](crate::ffi::PseudoConsole) closed
//! with `ClosePseudoConsole`.

#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::ffi::OsString;
use std::io;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt as _;
#[cfg(windows)]
use std::os::windows::io::{AsHandle as _, OwnedHandle};
#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
use crate::ffi;
#[cfg(windows)]
use crate::job::{JobMember, JobObject};

/// Everything a ConPTY spawn needs, borrowed across the call.
#[cfg(windows)]
pub struct ChildSpec<'a> {
    /// Program plus argument vector (direct argv, never a shell).
    pub program: &'a OsStr,
    /// Arguments after the program.
    pub args: &'a [OsString],
    /// Final resolved environment (session env minus removals plus
    /// overrides — the caller owns that policy).
    pub env: &'a [(OsString, OsString)],
    /// Working directory (`None` inherits).
    pub cwd: Option<&'a Path>,
    /// Initial console size in columns x rows.
    pub cols: u16,
    /// Initial console size in columns x rows.
    pub rows: u16,
}

/// A running ConPTY child born inside its job: the console, the master-side
/// pipe ends, and the process handle. Dropping every value closes its kernel
/// object; the job itself stays owned by the caller's [`JobObject`].
///
/// The spawn splits into a [`ConPtyMaster`] (console plus I/O) and a
/// [`ConPtyChild`] (process), mirroring the `bitty-pty` session halves.
#[cfg(windows)]
pub struct ConPtyMaster {
    /// Master write end (bitty writes here); taken once by the writer half.
    /// Declared before `console` so it drops before `ClosePseudoConsole`.
    input: Option<OwnedHandle>,
    /// Master read end (bitty reads here); taken once by the reader half.
    /// Declared before `console` so it drops before `ClosePseudoConsole`,
    /// letting `conhost.exe` observe broken-pipe instead of blocking on an
    /// undrained output pipe.
    output: Option<OwnedHandle>,
    console: ffi::PseudoConsole,
}

/// The process half of a [`ConPtyMaster`] spawn.
#[cfg(windows)]
pub struct ConPtyChild {
    /// Full-access process handle from `CreateProcessW`.
    process: OwnedHandle,
    pid: u32,
}

#[cfg(windows)]
impl std::fmt::Debug for ConPtyMaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConPtyMaster").finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl std::fmt::Debug for ConPtyChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConPtyChild")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl ConPtyMaster {
    /// Spawns `spec` attached to a fresh pseudo-console and placed in `job`
    /// atomically at creation. Buffers are built first so invalid input
    /// fails before any kernel object exists; on any later failure every
    /// object created so far drops (an unowned child is killed by the
    /// caller's job close, which owns the only job handle).
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for malformed buffers (NUL,
    /// `=` in an env key, oversized console) and the system error when a
    /// kernel call refuses.
    pub fn spawn_in_job(job: &JobObject, spec: &ChildSpec<'_>) -> io::Result<(Self, ConPtyChild)> {
        let mut command_line = build_command_line(spec.program, spec.args)?;
        let environment = build_environment_block(spec.env)?;
        let current_directory = build_current_directory(spec.cwd)?;
        let (input_read, input_write) = ffi::create_pipe()?;
        let (output_read, output_write) = ffi::create_pipe()?;
        let console = ffi::create_pseudo_console(
            spec.cols,
            spec.rows,
            input_read.as_handle(),
            output_write.as_handle(),
        )?;
        // The console holds its own references from here on (same ownership
        // as `portable-pty` 0.9): the passed ends close now.
        drop(input_read);
        drop(output_write);
        // Bundle the pipes ahead of `console` immediately so any subsequent
        // error path drops `input` and `output` before `ClosePseudoConsole`
        // (Rust drops struct fields in declaration order, unlike locals).
        let master = Self {
            input: Some(input_write),
            output: Some(output_read),
            console,
        };
        let mut attributes = ffi::AttributeList::new(2)?;
        attributes.set_pseudo_console(&master.console)?;
        attributes.set_job(job.as_handle())?;
        let spawned = ffi::spawn_conpty(
            &mut command_line,
            &environment,
            current_directory.as_deref(),
            &attributes,
        )?;
        let child = ConPtyChild {
            process: spawned.process,
            pid: spawned.pid,
        };
        Ok((master, child))
    }

    /// Resizes the console window; there is no SIGWINCH delivery. The caller
    /// tracks the size (the kernel offers no getter); resizes are
    /// synchronous, so the cache never drifts.
    ///
    /// # Errors
    ///
    /// Returns the system error when the console refuses.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        ffi::resize_pseudo_console(&self.console, cols, rows)
    }

    /// Takes the master read end (once).
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::AlreadyExists`] when already taken.
    pub fn take_reader(&mut self) -> io::Result<OwnedHandle> {
        self.output.take().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "conpty reader half already taken",
            )
        })
    }

    /// Takes the master write end (once).
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::AlreadyExists`] when already taken.
    pub fn take_writer(&mut self) -> io::Result<OwnedHandle> {
        self.input.take().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "conpty writer half already taken",
            )
        })
    }
}

#[cfg(windows)]
impl ConPtyChild {
    /// Process id of the child.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Opens the child as a job member for exit observation. The pid is
    /// pinned by this value's process handle, so it cannot have been
    /// recycled.
    ///
    /// # Errors
    ///
    /// Returns the system error when the process cannot be opened.
    pub fn open_member(&self) -> io::Result<JobMember> {
        Ok(JobMember::from_spawned(
            self.pid,
            ffi::open_member(self.pid)?,
        ))
    }

    /// Terminates the child with `exit_code` through its handle (no pid
    /// lookup, so no pid-reuse window). Does not reap; follow with
    /// [`wait`](Self::wait).
    ///
    /// # Errors
    ///
    /// Returns the system error when the kernel refuses.
    pub fn kill(&self, exit_code: u32) -> io::Result<()> {
        ffi::terminate_handle(self.process.as_handle(), exit_code)
    }

    /// Polls whether the child has exited without blocking: `None` while it
    /// runs. Never reaps; the open handle keeps the process object (and its
    /// pid) alive until this value drops.
    ///
    /// # Errors
    ///
    /// Returns the system error when the process cannot be waited on or
    /// queried.
    pub fn try_wait(&self) -> io::Result<Option<u32>> {
        ffi::exit_code(self.process.as_handle())
    }

    /// Blocks until the child exits and reports its exit code.
    ///
    /// # Errors
    ///
    /// Returns the system error when the wait or query fails.
    pub fn wait(&self) -> io::Result<u32> {
        ffi::wait_for_exit(self.process.as_handle())
    }
}

/// Builds the `CreateProcessW` command line: the program plus arguments
/// quoted per the MSVCRT rules (ported from `portable-pty` 0.9, via
/// rust-subprocess `ArgvQuote`). The result is NUL-terminated; the kernel
/// may modify the buffer while parsing, so the caller passes it by unique
/// borrow.
#[cfg(windows)]
fn build_command_line(program: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    if program.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "program must not be empty",
        ));
    }
    let mut command_line = Vec::new();
    append_quoted(program, &mut command_line)?;
    for arg in args {
        command_line.push(' ' as u16);
        append_quoted(arg, &mut command_line)?;
    }
    command_line.push(0);
    Ok(command_line)
}

/// Quotes one argument with backslash/doubled-quote handling per
/// `CommandLineToArgvW`. An argument without spaces travels verbatim unless
/// it ends in a backslash: quoting it (and doubling the trailing run below)
/// keeps a consumer-appended closing quote from being escaped.
#[cfg(windows)]
fn append_quoted(arg: &OsStr, command_line: &mut Vec<u16>) -> io::Result<()> {
    let wide: Vec<u16> = arg.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command line argument must not contain NUL",
        ));
    }
    // Space, ASCII control whitespace (\t, \n, \x0B, \x0C, \r), and double
    // quote force quoting (u16 code units: patterns cannot carry `as` casts),
    // as does a trailing backslash (see above).
    let needs_quotes = wide.is_empty()
        || wide.last() == Some(&(b'\\' as u16))
        || wide.iter().any(|unit| matches!(*unit, 32 | 9..=13 | 34));
    if !needs_quotes {
        command_line.extend_from_slice(&wide);
        return Ok(());
    }
    command_line.push('"' as u16);
    let mut index = 0;
    while index < wide.len() {
        let mut backslashes = 0;
        while index < wide.len() && wide[index] == '\\' as u16 {
            index += 1;
            backslashes += 1;
        }
        if index == wide.len() {
            for _ in 0..backslashes * 2 {
                command_line.push('\\' as u16);
            }
            break;
        }
        if wide[index] == '"' as u16 {
            for _ in 0..backslashes * 2 + 1 {
                command_line.push('\\' as u16);
            }
            command_line.push(wide[index]);
        } else {
            for _ in 0..backslashes {
                command_line.push('\\' as u16);
            }
            command_line.push(wide[index]);
        }
        index += 1;
    }
    command_line.push('"' as u16);
    Ok(())
}

/// Builds the `CREATE_UNICODE_ENVIRONMENT` block (`key=value\0` entries plus
/// a final `\0`) from the resolved environment. Keys must be non-empty and
/// free of `=` and NUL; values free of NUL. Entries are sorted alphabetically
/// by case-insensitive Unicode uppercase key order and deduplicated with
/// last-wins semantics as required by `CreateProcessW`.
///
/// Stays fail-closed on purpose: entries arrive pre-split as `(key, value)`
/// tuples and the caller (`bitty-pty`'s Windows backend) pre-sanitizes
/// ambient inherited entries (issue #1801: hostile keys including per-drive
/// `=C:` entries are skipped with a logged count and the spawn proceeds with
/// the rest), so anything still malformed here is a programming error in an
/// explicit entry — which must fail loudly instead of silently dropping caller
/// intent.
#[cfg(windows)]
fn build_environment_block(env: &[(OsString, OsString)]) -> io::Result<Vec<u16>> {
    let pairs: Vec<(Vec<u16>, Vec<u16>)> = env
        .iter()
        .map(|(key, value)| (key.encode_wide().collect(), value.encode_wide().collect()))
        .collect();
    assemble_environment_block(&pairs)
}

/// Computes the locale-independent case-insensitive sort key for a UTF-16
/// environment variable name using length-preserving 1:1 ordinal uppercase
/// folding (matching Windows `CompareStringOrdinal(..., TRUE)`, where `'_'`
/// `0x5F` sorts after `'Z'` `0x5A` and multi-char-expanding code points such
/// as `'ß'` stay unchanged). Unpaired surrogates are preserved verbatim.
#[cfg(any(windows, test))]
fn env_sort_key(key: &[u16]) -> Vec<u16> {
    let mut folded = Vec::with_capacity(key.len());
    let mut buf = [0u16; 2];
    for decoded in char::decode_utf16(key.iter().copied()) {
        match decoded {
            Ok(ch) => {
                let mut upper = ch.to_uppercase();
                let mapped = match (upper.next(), upper.next()) {
                    (Some(single), None) if single.len_utf16() == ch.len_utf16() => single,
                    _ => ch,
                };
                folded.extend_from_slice(mapped.encode_utf16(&mut buf));
            }
            Err(unpaired) => folded.push(unpaired.unpaired_surrogate()),
        }
    }
    debug_assert_eq!(folded.len(), key.len());
    folded
}

/// Compares two UTF-16 environment variable names using the same
/// length-preserving 1:1 ordinal uppercase folding as
/// `build_environment_block` (without lossy replacement of unpaired
/// surrogates).
#[cfg(any(windows, test))]
pub fn env_keys_equal_ordinal(left: &[u16], right: &[u16]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    env_sort_key(left) == env_sort_key(right)
}

/// Validates, sorts case-insensitively (length-preserving ordinal uppercase
/// order), deduplicates (last-wins), and encodes pre-split UTF-16
/// `(key, value)` pairs into a double-NUL-terminated
/// `CREATE_UNICODE_ENVIRONMENT` block.
///
/// Every entry is validated before deduplication so a malformed earlier entry
/// is never silently shadowed by a later valid duplicate with the same key.
///
/// Complexity: `O(n log n * L)` time and `O(n * L)` space, where `L` is the
/// maximum key length.
#[cfg(any(windows, test))]
fn assemble_environment_block(entries: &[(Vec<u16>, Vec<u16>)]) -> io::Result<Vec<u16>> {
    let mut keyed = Vec::with_capacity(entries.len());
    for (index, (key, value)) in entries.iter().enumerate() {
        if key.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "environment key must not contain NUL",
            ));
        }
        if value.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "environment value must not contain NUL",
            ));
        }
        if key.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "environment key must not be empty",
            ));
        }
        if key.contains(&('=' as u16)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "environment key must not contain '='",
            ));
        }
        keyed.push((env_sort_key(key), index, key.as_slice(), value.as_slice()));
    }

    // Sort by (folded_key, original_index): equal keys become adjacent with
    // the last entry at the end of each run.
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut block = Vec::new();
    let mut prev_sort_key: Option<&[u16]> = None;
    let mut deduped: Vec<(&[u16], &[u16])> = Vec::with_capacity(keyed.len());
    for (sort_key, _, key, value) in &keyed {
        if prev_sort_key == Some(sort_key.as_slice()) {
            if let Some(slot) = deduped.last_mut() {
                *slot = (*key, *value);
            }
        } else {
            deduped.push((*key, *value));
            prev_sort_key = Some(sort_key.as_slice());
        }
    }

    for (key, value) in deduped {
        block.extend_from_slice(key);
        block.push('=' as u16);
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        // No entries: the block is still one empty string, double-NUL
        // terminated (`[0, 0]`), not a single NUL.
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Encodes the working directory (`None` inherits the caller's). A set but
/// empty or NUL-carrying path is refused instead of surprising
/// `CreateProcessW` (which would fail or inherit).
#[cfg(windows)]
fn build_current_directory(cwd: Option<&Path>) -> io::Result<Option<Vec<u16>>> {
    let Some(dir) = cwd else {
        return Ok(None);
    };
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "working directory must not be empty",
        ));
    }
    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "working directory must not contain NUL",
        ));
    }
    wide.push(0);
    Ok(Some(wide))
}

#[cfg(test)]
mod env_block_tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn pair(key: &str, value: &str) -> (Vec<u16>, Vec<u16>) {
        (utf16(key), utf16(value))
    }

    #[test]
    fn sorts_case_insensitively_in_uppercase_ordinal_order() {
        let block = assemble_environment_block(&[
            pair("zeta", "3"),
            pair("FOO_BAR", "2"),
            pair("Alpha", "1"),
            pair("FOOBAR", "4"),
        ])
        .expect("block");
        let text = String::from_utf16(&block).expect("utf16");
        // In Windows ordinal uppercase comparison, 'B' (0x42) < '_' (0x5F).
        assert_eq!(text, "Alpha=1\0FOOBAR=4\0FOO_BAR=2\0zeta=3\0\0");
    }

    #[test]
    fn deduplicates_case_insensitively_with_last_wins() {
        let block = assemble_environment_block(&[
            pair("Path", "first"),
            pair("TERM", "xterm"),
            pair("PATH", "second"),
            pair("path", "third"),
        ])
        .expect("block");
        let text = String::from_utf16(&block).expect("utf16");
        assert_eq!(text, "path=third\0TERM=xterm\0\0");
    }

    #[test]
    fn deduplicates_unicode_case_variants_last_wins() {
        let block =
            assemble_environment_block(&[pair("äkey", "old"), pair("ÄKEY", "new")]).expect("block");
        let text = String::from_utf16(&block).expect("utf16");
        assert_eq!(text, "ÄKEY=new\0\0");
    }

    #[test]
    fn empty_input_is_double_nul_terminated() {
        let block = assemble_environment_block(&[]).expect("block");
        assert_eq!(block, vec![0, 0]);
    }

    #[test]
    fn rejects_empty_equals_drive_style_and_nul_entries() {
        for entry in [
            pair("", "v"),
            pair("A=B", "v"),
            pair("=C:", "C:\\dir"),
            (vec!['K' as u16, 0], utf16("v")),
            (utf16("K"), vec!['v' as u16, 0]),
        ] {
            let error = assemble_environment_block(&[entry]).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn invalid_earlier_entry_is_not_shadowed_by_later_duplicate() {
        let error =
            assemble_environment_block(&[(utf16("KEY"), vec!['b' as u16, 0]), pair("key", "good")])
                .expect_err("earlier NUL must still fail closed");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn unpaired_surrogate_sorts_without_panicking() {
        let block = assemble_environment_block(&[(vec![0xD800], utf16("s")), pair("A", "1")])
            .expect("block");
        assert!(block.ends_with(&[0, 0]));
        assert!(block.starts_with(&utf16("A=1\0")));
    }

    #[test]
    fn sharp_s_does_not_collide_with_ss_and_sorts_after_z() {
        assert!(!env_keys_equal_ordinal(&utf16("ß"), &utf16("SS")));
        let block = assemble_environment_block(&[pair("ß", "1"), pair("SS", "2"), pair("Z", "3")])
            .expect("block");
        let text = String::from_utf16(&block).expect("utf16");
        // Length-preserving 1:1 ordinal uppercase leaves U+00DF intact (0xDF > 0x5A).
        assert_eq!(text, "SS=2\0Z=3\0ß=1\0\0");
    }

    #[test]
    fn distinct_unpaired_surrogates_do_not_collide() {
        assert!(env_keys_equal_ordinal(&[0xD800], &[0xD800]));
        assert!(!env_keys_equal_ordinal(&[0xD800], &[0xD801]));
        let block = assemble_environment_block(&[
            (vec![0xD801], utf16("second")),
            (vec![0xD800], utf16("first")),
        ])
        .expect("block");
        let mut expected = vec![0xD800, '=' as u16];
        expected.extend(utf16("first"));
        expected.push(0);
        expected.extend([0xD801, '=' as u16]);
        expected.extend(utf16("second"));
        expected.extend([0, 0]);
        assert_eq!(block, expected);
    }

    #[test]
    fn env_keys_equal_ordinal_agrees_with_sort_key_on_bmp_cycles() {
        for (left, right) in [("ſ", "s"), ("ı", "i"), ("µ", "Μ"), ("ς", "Σ")] {
            let left_u16 = utf16(left);
            let right_u16 = utf16(right);
            assert!(
                env_keys_equal_ordinal(&left_u16, &right_u16),
                "expected ordinal equality for {left:?} and {right:?}"
            );
            assert_eq!(
                env_sort_key(&left_u16),
                env_sort_key(&right_u16),
                "expected matching sort keys for {left:?} and {right:?}"
            );
            let block = assemble_environment_block(&[pair(left, "old"), pair(right, "new")])
                .expect("block");
            let text = String::from_utf16(&block).expect("utf16");
            assert_eq!(text, format!("{right}=new\0\0"));
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::os::windows::ffi::OsStringExt as _;

    use super::*;

    fn os(text: &str) -> OsString {
        OsString::from(text)
    }

    #[test]
    fn bare_words_travel_verbatim_with_single_nul() {
        let line =
            build_command_line(OsStr::new("cmd.exe"), &[os("/d"), os("/c")]).expect("command line");
        assert_eq!(line, "cmd.exe /d /c\0".encode_utf16().collect::<Vec<u16>>());
    }

    #[test]
    fn spaced_program_is_quoted() {
        let line = build_command_line(
            OsStr::new("C:\\Program Files\\tool.exe"),
            &[os("a b"), os("plain")],
        )
        .expect("command line");
        let text = String::from_utf16(&line[..line.len() - 1]).expect("utf16");
        assert_eq!(text, "\"C:\\Program Files\\tool.exe\" \"a b\" plain");
        assert_eq!(line.last(), Some(&0));
    }

    #[test]
    fn trailing_backslashes_are_doubled_before_the_closing_quote() {
        let line = build_command_line(OsStr::new("prog"), &[os("dir\\")]).expect("command line");
        let text = String::from_utf16(&line[..line.len() - 1]).expect("utf16");
        assert_eq!(text, "prog \"dir\\\\\"");
    }

    #[test]
    fn embedded_quotes_are_escaped() {
        let line =
            build_command_line(OsStr::new("prog"), &[os("say \"hi\"")]).expect("command line");
        let text = String::from_utf16(&line[..line.len() - 1]).expect("utf16");
        assert_eq!(text, "prog \"say \\\"hi\\\"\"");
    }

    #[test]
    fn nul_in_arg_is_refused() {
        let bad = OsString::from_wide(&['a' as u16, 0, 'b' as u16]);
        let error = build_command_line(OsStr::new("prog"), &[bad]).expect_err("NUL refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn empty_program_is_refused() {
        let error = build_command_line(OsStr::new(""), &[os("/c")]).expect_err("empty program");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn carriage_return_and_form_feed_args_are_quoted() {
        let line = build_command_line(OsStr::new("prog"), &[os("a\rb"), os("c\x0cd")])
            .expect("command line");
        let text = String::from_utf16(&line[..line.len() - 1]).expect("utf16");
        assert_eq!(text, "prog \"a\rb\" \"c\x0cd\"");
    }

    #[test]
    fn environment_block_is_double_nul_terminated() {
        let block =
            build_environment_block(&[(os("A"), os("1")), (os("B"), os("2"))]).expect("block");
        let text = String::from_utf16(&block).expect("utf16");
        assert_eq!(text, "A=1\0B=2\0\0");
    }

    #[test]
    fn empty_environment_is_a_single_double_nul() {
        let block = build_environment_block(&[]).expect("block");
        assert_eq!(block, vec![0, 0]);
    }

    #[test]
    fn bad_environment_entries_are_refused() {
        for (key, value) in [
            (os(""), os("v")),
            (os("A=B"), os("v")),
            (os("K"), OsString::from_wide(&['v' as u16, 0])),
        ] {
            let error = build_environment_block(&[(key, value)]).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn unset_cwd_inherits() {
        assert_eq!(build_current_directory(None).expect("inherit"), None);
    }

    #[test]
    fn set_cwd_is_nul_terminated() {
        let dir = build_current_directory(Some(Path::new("C:\\work"))).expect("cwd");
        let dir = dir.expect("set");
        assert_eq!(dir.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&dir[..dir.len() - 1]).expect("utf16"),
            "C:\\work"
        );
    }
}
