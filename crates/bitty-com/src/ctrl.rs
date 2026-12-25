//! Narrow Win32 console-control handler for `bitty.com` during [`Mode::WaitCli`].
//!
//! When a user presses Ctrl+C in a shell running a CLI command through
//! `bitty.com`, Windows delivers `CTRL_C_EVENT` to every process attached to
//! the console. Without a handler, `bitty.com` terminates immediately
//! (`0xC000013A`) while `bitty.exe` keeps running and writing to the console.
//!
//! This module registers a non-NULL `HandlerRoutine` rather than calling
//! `SetConsoleCtrlHandler(None, 1)` because Win32 documents that the `NULL`
//! ignore attribute is **inherited by child processes** (which would suppress
//! Ctrl+C in `bitty.exe`), whereas a non-NULL handler is local to `bitty.com`.
//! Registering it before `Command::spawn` also avoids a startup race window
//! and leaves any pre-existing `NULL` ignore state intact when unregistered.
//!
//! [`Mode::WaitCli`]: crate::Mode::WaitCli

/// Win32 `CTRL_C_EVENT` control signal (`wincon.h`).
const CTRL_C_EVENT: u32 = 0;

/// Win32 `BOOL` constants.
const TRUE: i32 = 1;
const FALSE: i32 = 0;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler_routine: Option<extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

/// Consume `CTRL_C_EVENT` in the proxy process and defer every other control
/// signal (`CTRL_BREAK_EVENT`, `CTRL_CLOSE_EVENT`, `CTRL_LOGOFF_EVENT`,
/// `CTRL_SHUTDOWN_EVENT`) to the next/default handler.
extern "system" fn ignore_ctrl_c(ctrl_type: u32) -> i32 {
    if ctrl_type == CTRL_C_EVENT {
        TRUE
    } else {
        FALSE
    }
}

/// RAII guard that ignores `CTRL_C_EVENT` in this process while alive and
/// removes only its own handler on drop.
pub(crate) struct IgnoreCtrlCGuard {
    installed: bool,
}

impl IgnoreCtrlCGuard {
    /// Register the process-local Ctrl+C handler.
    ///
    /// Failure is non-fatal (for example when no console is attached); the
    /// guard simply becomes a no-op on drop.
    pub(crate) fn install() -> Self {
        // SAFETY: `ignore_ctrl_c` is a valid `extern "system"` function pointer
        // matching `PHANDLER_ROUTINE`; it performs only a pure integer
        // comparison with no global state, allocation, or unwinding.
        let installed = unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl_c), TRUE) } != FALSE;
        Self { installed }
    }
}

impl Drop for IgnoreCtrlCGuard {
    fn drop(&mut self) {
        if self.installed {
            // SAFETY: Removes the exact handler function registered by
            // `IgnoreCtrlCGuard::install`; passing `FALSE` does not affect any
            // other handler or an inherited `NULL` ignore attribute.
            let _ = unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl_c), FALSE) };
        }
    }
}
