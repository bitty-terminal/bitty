//! Window/platform event handler for the composition root (`TerminalApp`).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::thread::JoinHandle;

use bitty_platform::{
    AppHandler, EventContext, EventWaker, LogicalKey, LogicalSize, MouseButton, NamedKey,
    PhysicalSize, PlatformEvent, PressState, SurfaceTarget, WindowConfig, WindowEventKind,
    WindowHandle, WindowId,
};
use bitty_render::gpu::{GpuContext, select_instance_backends};
use bitty_runtime::plugin_runtime::{LuaValue, OverlayKeyChord, PluginRuntime, WorkspaceRequest};
use bitty_runtime::{Runtime, ViewId, WorkspaceId, WorkspaceSummary};
use bitty_ui::a11y_host::{A11ySettings, A11ySnapshotBridge};

use crate::crash_report;
use crate::ctl;
use crate::layout_cmd::spawn_demo_pty_pump_with_theme;
use crate::logging::LogLevel;
use crate::spawn::SpawnSpec;
use crate::stall_watchdog::{Phase, StallWatchdog, WatchdogContext};
use crate::window_registry::{CloseDecision, EventTarget, MAX_WINDOWS, SurfaceState};

/// PTY-quiescence settle window before a real-GUI present (bitty#2486).
///
/// A full-screen TUI writes one screen repaint per logical frame, but the tty
/// hands it to the renderer as several reads. Holding the present until the
/// stream has been quiet for this long lets the whole repaint apply first, so
/// a frame never shows an old selection row beside its replacement. The cost
/// is bounded latency (2 ms, well inside the 8 ms p50 key-to-screen budget and
/// dwarfed by one 60 Hz refresh); the runtime additionally caps the total
/// hold at [`bitty_runtime::PRESENT_SETTLE_MAX`] under a continuous producer.
pub(crate) const PRESENT_SETTLE: std::time::Duration = std::time::Duration::from_millis(2);

/// How long the windowed startup path waits for a window resize before it
/// creates the shell PTYs anyway (CTX-1719).
///
/// The deferred spawn normally runs on the first `AboutToWait` after the
/// compositor's `Resized`, within one frame. This bound only covers a window
/// that never reports a size: the session must still get its shell instead of
/// waiting forever.
pub(crate) const STARTUP_SPAWN_WINDOW_MAX: std::time::Duration =
    std::time::Duration::from_millis(500);

/// First retry delay for a parked plugin command's resume wake (bitty#2830).
///
/// A parked command resumes one RC-1 wall window per cold tick. Re-arming the
/// wake at `Instant::now()` made an otherwise idle window spin through the
/// cold phase continuously while the command stayed parked. A prompt first
/// retry keeps resume latency low; consecutive parked samples then back off.
pub(crate) const PARKED_COMMAND_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_millis(2);

/// Ceiling for the parked-command resume backoff (about 60 Hz).
///
/// A fixed 2 ms wake is a 500 Hz loop while a command stays parked. Doubling
/// from [`PARKED_COMMAND_RETRY_DELAY`] to this cap keeps the resume prompt on
/// the short parks the RC-1 budget produces and stops a long park from
/// burning a core on `AboutToWait` turns.
pub(crate) const PARKED_COMMAND_RETRY_MAX: std::time::Duration =
    std::time::Duration::from_millis(16);

/// Bounded exponential backoff for a parked plugin command's resume wake.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ParkedCommandBackoff {
    delay: std::time::Duration,
}

impl Default for ParkedCommandBackoff {
    fn default() -> Self {
        Self {
            delay: PARKED_COMMAND_RETRY_DELAY,
        }
    }
}

impl ParkedCommandBackoff {
    /// Wake time for a parked plugin command.
    ///
    /// `None` when nothing is parked, which also resets the backoff for the
    /// next park. Otherwise returns `Some(now + delay)` and doubles the delay
    /// up to [`PARKED_COMMAND_RETRY_MAX`]. Never returns `now`: a past-due
    /// wake re-enters `AboutToWait` immediately and spins the cold phase
    /// while the command stays parked.
    pub(crate) fn wake(
        &mut self,
        now: std::time::Instant,
        parked: bool,
    ) -> Option<std::time::Instant> {
        if !parked {
            self.delay = PARKED_COMMAND_RETRY_DELAY;
            return None;
        }
        let deadline = now + self.delay;
        self.delay = self.delay.saturating_mul(2).min(PARKED_COMMAND_RETRY_MAX);
        Some(deadline)
    }
}

/// First delay for the bounded present nudge (bitty#2830).
///
/// `AboutToWait` returns to plain `ControlFlow::Wait` when none of its
/// deadlines is armed, so a frame that is still owed at that point waits for
/// external input: the "unresponsive until I click" shape, and the
/// deterministic CI hang where a lost redraw left the arm with an empty
/// deadline array. 50 ms is far above the 0 ms re-arm that would spin the loop
/// and far below the watchdog's stall threshold, so the nudge cannot
/// masquerade as a stall.
pub(crate) const PRESENT_NUDGE_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// Ceiling for the present-nudge backoff (2 Hz).
///
/// Every hold the runtime knows about arms its own deadline, so a frame still
/// owed after a few nudges is an anomaly. Doubling from
/// [`PRESENT_NUDGE_DELAY`] to this cap keeps that anomaly self-healing while it
/// lasts without a permanent 20 Hz loop; the nudge clears the moment the
/// present drains.
pub(crate) const PRESENT_NUDGE_MAX: std::time::Duration = std::time::Duration::from_millis(500);

/// Bounded, self-clearing wake for a frame that is owed with no other
/// deadline armed (bitty#2830).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PresentNudge {
    delay: std::time::Duration,
}

impl Default for PresentNudge {
    fn default() -> Self {
        Self {
            delay: PRESENT_NUDGE_DELAY,
        }
    }
}

impl PresentNudge {
    /// Wake to hand the loop for this `AboutToWait` turn.
    ///
    /// `wake` is the join of every other deadline and always wins: the nudge
    /// never suppresses it, never shortens it, and never moves it into the
    /// past. `owed == false` returns `None`, so the caller falls back to
    /// `set_wait()` and an idle surface keeps its zero-wakeup budget. Only
    /// `owed == true` with no deadline arms `now + delay`, doubling the delay
    /// up to [`PRESENT_NUDGE_MAX`]. It never returns `now`: a past-due deadline
    /// re-enters `AboutToWait` immediately and spins a loop that has nothing
    /// new to present.
    pub(crate) fn arm(
        &mut self,
        now: std::time::Instant,
        owed: bool,
        wake: Option<std::time::Instant>,
    ) -> Option<std::time::Instant> {
        if let Some(deadline) = wake {
            self.delay = PRESENT_NUDGE_DELAY;
            // Never hand a past instant to `set_wait_until`: a deadline that
            // lost the race with the tick would re-enter AboutToWait
            // immediately and spin at 100% CPU.
            let deadline = if deadline <= now {
                now + PRESENT_NUDGE_DELAY
            } else {
                deadline
            };
            return Some(deadline);
        }
        if !owed {
            self.delay = PRESENT_NUDGE_DELAY;
            return None;
        }
        // An unrepresentable deadline fails closed to plain `Wait` instead of
        // handing back `now` and spinning the loop.
        let deadline = now.checked_add(self.delay)?;
        self.delay = self.delay.saturating_mul(2).min(PRESENT_NUDGE_MAX);
        Some(deadline)
    }
}

/// How long a hidden-surface repair probe trusts a served redraw
/// (bitty#2830 hypothesis 2).
///
/// The probe asks the compositor for one frame; a frame callback that arrives
/// inside this window proves the surface is mapped again. The window covers a
/// slow compositor plus scheduling jitter while staying far below the minutes
/// a genuinely suspended surface stays unmapped, so an unrelated redraw hours
/// later can never re-open the gate.
pub(crate) const HIDDEN_REPAIR_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Window title carrying the resolved theme preset and its source layer.
///
/// Visible via `hyprctl clients` and (where decorations show) the title bar,
/// so screenshots plus class-check prove which config path the window took:
/// `... — bitty-dark (default)` vs `... — bitty-dark (file)`. The source is
/// sanitized and normalized exactly like a live `OSC 0/2` title, so a Windows
/// shell that starts with its own executable path never seeds the titlebar
/// with that path (bitty#3310).
pub(crate) fn window_title_for_theme(theme_name: &str, source: &str) -> String {
    let source = normalize_window_title(&sanitize_window_title(source));
    format!("bitty \u{2014} Correct Terminal \u{2014} {theme_name} ({source})")
}

/// Fixed per-process budget for the issue #2570 lifecycle diagnostics.
///
/// A workspace switch produces a handful of lines; a compositor that flaps
/// focus cannot grow the log without bound. The last admitted line names the
/// suppression, so a truncated trace is never silent about being truncated.
/// 512 admits cover roughly 256 workspace switches, well past a long dogfood
/// session while keeping the worst case bounded.
const LIFECYCLE_LOG_BUDGET: u32 = 512;

/// Admission result for one bounded lifecycle line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleLogAdmission {
    /// The budget has room after this line.
    Admitted,
    /// This is the last line the budget admits; it names the suppression.
    Last,
    /// The budget is exhausted; emit nothing.
    Suppressed,
}

/// Atomic admission gate shared by one lifecycle log class.
#[derive(Debug)]
struct LifecycleLogBudget {
    remaining: AtomicU32,
}

impl LifecycleLogBudget {
    /// Builds a gate that admits `limit` lines, the last one as
    /// [`LifecycleLogAdmission::Last`].
    const fn new(limit: u32) -> Self {
        Self {
            remaining: AtomicU32::new(limit),
        }
    }

    /// Consumes one admission, if any.
    fn admit(&self) -> LifecycleLogAdmission {
        match self
            .remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
        {
            Ok(1) => LifecycleLogAdmission::Last,
            Ok(_) => LifecycleLogAdmission::Admitted,
            Err(_) => LifecycleLogAdmission::Suppressed,
        }
    }
}

static SURFACE_LOG_BUDGET: LifecycleLogBudget = LifecycleLogBudget::new(LIFECYCLE_LOG_BUDGET);
static FOCUS_LOG_BUDGET: LifecycleLogBudget = LifecycleLogBudget::new(LIFECYCLE_LOG_BUDGET);

/// Reports one surface-visibility gate transition with present telemetry.
///
/// Issue #2570: the reported Hyprland freeze left no evidence of what the
/// gate believed. These lines are rare (one hide and one show per workspace
/// switch), bounded, and carry the acquire/present counters so the next dogfood
/// log can distinguish "the gate engaged" from "the compositor kept serving
/// frames and the gate never saw a signal".
fn log_surface_gate(visible: bool, reason: &'static str) {
    let admission = SURFACE_LOG_BUDGET.admit();
    if admission == LifecycleLogAdmission::Suppressed {
        return;
    }
    let counters = bitty_render::telemetry::snapshot();
    let suppress = admission == LifecycleLogAdmission::Last;
    crate::logging::info(|| {
        format!(
            "bitty: surface gate {} ({}); acquire_timeout={} acquire_lost={} present_err={} retry_failures={}{}",
            if visible { "shown" } else { "hidden" },
            reason,
            counters.acquire_timeout,
            counters.acquire_lost,
            counters.present_err,
            counters.retry_failures,
            if suppress {
                "; further lifecycle lines suppressed"
            } else {
                ""
            },
        )
    });
}

/// Reports one window focus transition (issue #2570), bounded like the gate.
///
/// Focus loss precedes every workspace switch-away; pairing it with the gate
/// line in the same log shows whether a hide edge followed or the compositor
/// only moved focus.
fn log_window_focus(focused: bool) {
    let admission = FOCUS_LOG_BUDGET.admit();
    if admission == LifecycleLogAdmission::Suppressed {
        return;
    }
    let suppress = admission == LifecycleLogAdmission::Last;
    crate::logging::info(|| {
        format!(
            "bitty: window focus {}{}",
            if focused { "gained" } else { "lost" },
            if suppress {
                "; further focus lines suppressed"
            } else {
                ""
            },
        )
    });
}

/// Whether a delivered window event proves the surface is mapped and focused
/// (bitty#3023).
///
/// A compositor delivers key, pointer-button, pointer-motion, and scroll
/// events only to a surface it has mapped and given the relevant focus; a
/// suspended xdg surface receives none of them. Focus gain is the same proof
/// by definition. Deliberately excluded: `ModifiersChanged` (a compositor can
/// update the modifier snapshot while the window is unfocused), IME
/// enable/disable bookkeeping, and every non-input event - timer wakes,
/// PTY/IPC wakes, and lifecycle edges must never open the gate.
fn is_input_visibility_proof(kind: &WindowEventKind) -> bool {
    matches!(
        kind,
        WindowEventKind::KeyboardInput(_)
            | WindowEventKind::MouseInput(_)
            | WindowEventKind::MouseWheel(_)
            | WindowEventKind::CursorMoved(_)
            | WindowEventKind::Focused(true)
    )
}

/// Whether a window event ends one window's lifecycle (bitty#1765, slice 3).
///
/// `CloseRequested` is the request an owner may decline; `Closed` is the
/// platform reporting the window is already gone. Both must run the same
/// per-window close bookkeeping — releasing that window's surface and dropping
/// its registry row — or the registry keeps a row for a window that no longer
/// exists.
fn is_window_close(kind: &WindowEventKind) -> bool {
    matches!(
        kind,
        WindowEventKind::CloseRequested | WindowEventKind::Closed
    )
}

/// Stderr class for one exit-save outcome (issue #2415).
///
/// The close-to-empty skip is an expected close path, so it reports at
/// [`LogLevel::Info`] and never claims a failure; only a real save failure
/// reaches [`LogLevel::Warn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionSaveLogClass {
    /// Key user-facing info (visible with `--verbose`/`--log-level info`).
    Info,
    /// Warning (visible at the quiet default).
    Warn,
}

/// Renders the one-line exit-save report for `outcome`; `None` means silent.
///
/// Pure and content-free (counts and typed error kinds only), so the exit
/// hook and its regression share one classification: nothing here can echo
/// session contents.
pub(crate) fn session_save_report(
    outcome: &bitty_runtime::SessionExitSaveOutcome,
    reason: &str,
) -> Option<(SessionSaveLogClass, String)> {
    use bitty_runtime::SessionExitSaveOutcome;
    match outcome {
        SessionExitSaveOutcome::Saved(summary) => Some((
            SessionSaveLogClass::Info,
            format!(
                "bitty: session saved ({reason}: workspaces={} panes={} lines={} bytes={})",
                summary.workspaces, summary.panes, summary.scrollback_lines, summary.bytes
            ),
        )),
        SessionExitSaveOutcome::SkippedNoStateDir => None,
        // Issue #2415: the window is closing down to a state the v3 codec
        // cannot encode (no tiled pane in any workspace, no pinned panel);
        // the last good session file stays authoritative.
        SessionExitSaveOutcome::SkippedEmptyTiledBase => Some((
            SessionSaveLogClass::Info,
            format!(
                "bitty: session save skipped ({reason}: no tiled pane or pinned panel left) \
                 — keeping last good session"
            ),
        )),
        SessionExitSaveOutcome::Warned(err) => Some((
            SessionSaveLogClass::Warn,
            format!("bitty: session save failed ({err}) — exiting anyway"),
        )),
    }
}

/// Maximum number of characters kept from a terminal-reported window title
/// (CTX-0382).
///
/// The parser already bounds the OSC payload at 4 KiB; a titlebar needs far
/// less, so the app clips here before the OS ever sees the string.
pub(crate) const WINDOW_TITLE_MAX_CHARS: usize = 256;

/// One-shot latch bounding the "UI block in an unhosted slot" diagnostic
/// (CTX-0923) to a single line per process.
static UNPLACED_UI_BLOCK_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Strips control characters from a terminal-reported title (CTX-0382) and
/// bounds it to [`WINDOW_TITLE_MAX_CHARS`].
///
/// Untrusted PTY output must never inject escape sequences or control
/// characters into the OS titlebar: every control scalar (C0, DEL, C1 —
/// including ESC and the C1 CSI/ST bytes) is dropped. The remaining text is
/// truncated on a character boundary, so the result is always a safe,
/// printable prefix.
pub(crate) fn sanitize_window_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(WINDOW_TITLE_MAX_CHARS)
        .collect()
}

/// Folds the noisy executable path Windows shells put in the console title
/// into the shell's product name (bitty#3310).
///
/// Windows PowerShell and `cmd.exe` set the console title to their own
/// executable path, so the titlebar read
/// `C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe`. A title that is
/// exactly one path-shaped token naming a known shell collapses to the product
/// name; anything else (a program name, a `user@host:` title, a path with
/// spaces, an app-set title) passes through unchanged, so the shell keeps
/// owning the title as documented.
pub(crate) fn normalize_window_title(sanitized: &str) -> String {
    let trimmed = sanitized.trim();
    // A whitespace-only title is still a title the application set; only an
    // empty one resets to the theme default (bitty#3310 review).
    if trimmed.is_empty() {
        return sanitized.to_string();
    }
    let Some(friendly) = shell_product_name(trimmed) else {
        return sanitized.to_string();
    };
    friendly.to_string()
}

/// Product name for a title that is *entirely* one known shell token.
///
/// The whole title must be either a bare executable name (`powershell.exe`) or
/// one complete Windows path (`C:\Program Files\PowerShell\7\pwsh.exe`).
/// A host-prefixed name (`user@host:/tools/pwsh.exe`) and a prompt that merely
/// contains a shell path (`C:\Users\me> C:\Windows\...\cmd.exe`) are not
/// shell-set titles and stay exactly as written (bitty#3310 review).
fn shell_product_name(title: &str) -> Option<&'static str> {
    let lower = title.to_ascii_lowercase();
    let bare_name = !lower.contains(['\\', '/']);
    if !bare_name && !is_single_windows_path(title) {
        return None;
    }
    let name = lower.rsplit(['\\', '/']).next().unwrap_or(lower.as_str());
    match name {
        "powershell.exe" => Some("Windows PowerShell"),
        "pwsh.exe" => Some("PowerShell"),
        "cmd.exe" => Some("Command Prompt"),
        "wsl.exe" => Some("WSL"),
        _ => None,
    }
}

/// Whether a title is exactly one Windows path (`C:\...` or `\\server\...`).
///
/// A shell prompt (`PS C:\Users\me>`) is not a path: it carries prompt
/// punctuation or a second colon after the drive, so it never matches and
/// stays exactly as the shell set it.
fn is_single_windows_path(title: &str) -> bool {
    let rest = if let Some(rest) = title.strip_prefix("\\\\") {
        rest
    } else {
        let mut chars = title.chars();
        match (chars.next(), chars.next()) {
            (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
                title.get(2..).unwrap_or_default()
            }
            _ => return false,
        }
    };
    // One path, not a prompt line: no second drive colon and none of the
    // characters Windows forbids in a file name (which is what a prompt's
    // `>` or a quoted command line would add).
    !rest.contains([':', '>', '<', '|', '"', '*', '?'])
}

/// Bounded label for a captured key without produced text (CTX-0943).
///
/// Mirrors the runtime inspect label shape (`key:<name>`, text preferred):
/// the capture queue already bounds kind/text, so this only keeps the label
/// short and printable. Field-level key encodings stay parked with the
/// input-pointer contract owner.
pub(crate) fn overlay_key_text(key: &bitty_platform::KeyEvent) -> String {
    match &key.logical_key {
        LogicalKey::Character(s) => {
            let short: String = s.chars().take(8).collect();
            format!("key:{short}")
        }
        LogicalKey::Named(named) => format!("key:{named:?}"),
        _ => String::from("key:Unidentified"),
    }
}

// ---------------------------------------------------------------------------
// App handler
// ---------------------------------------------------------------------------

/// OS-window title handoff boundary (CTX-0570).
///
/// `WindowHandle::set_title` needs a live winit window, so the OS titlebar
/// itself cannot be asserted headlessly. Routing every title through this one
/// seam means the call sequence a test double records is exactly the
/// production call sequence: production installs the [`WindowHandle`] wrapper
/// (done when the window is created), and tests install a recording double
/// instead. There is no separate test-only branch in `apply_window_title`.
pub(crate) trait OsTitleSink {
    /// Hands a sanitized, bounded title to the OS window.
    fn set_os_title(&self, title: &str);
}

impl OsTitleSink for WindowHandle {
    fn set_os_title(&self, title: &str) {
        WindowHandle::set_title(self, title);
    }
}

/// OS cursor-icon handoff boundary (issue #1762, `OSC 22`).
///
/// `WindowHandle::set_cursor_icon` needs a live winit window, so the OS
/// pointer itself cannot be asserted headlessly. Routing every icon through
/// this one seam means the call sequence a test double records is exactly
/// the production call sequence: production installs the [`WindowHandle`]
/// wrapper (done when the window is created), and tests install a recording
/// double instead. There is no separate test-only branch in
/// `apply_cursor_icon`.
pub(crate) trait OsCursorSink {
    /// Hands a cursor icon to the OS window.
    fn set_os_cursor(&self, icon: bitty_platform::CursorIcon);
}

impl OsCursorSink for WindowHandle {
    fn set_os_cursor(&self, icon: bitty_platform::CursorIcon) {
        WindowHandle::set_cursor_icon(self, icon);
    }
}

/// Test-only recording boundary for native titlebar color synchronization
/// (`CTX-1942`, `bitty#3331`).
///
/// Production pushes directly to `WindowState::handle` and every registered
/// secondary window in `TerminalApp::windows`; headless tests install a
/// recording double here to observe the exact `TitlebarColors` sequence
/// without opening an OS window.
#[cfg(test)]
pub(crate) trait OsTitlebarSink {
    /// Records one change-gated titlebar color synchronization.
    fn set_os_titlebar_colors(&self, colors: bitty_platform::TitlebarColors);
}

/// OS-window bookkeeping coalesced out of `TerminalApp` (CTX-0481 state
/// slimming): the handle, its identity, the resolved static title, opacity,
/// and the IME/title synchronization counters all move together and share
/// one lifetime.
pub(crate) struct WindowState {
    /// Window title carrying the resolved theme preset + source layer.
    pub(crate) title: String,
    /// Source-layer label baked into [`Self::title`] at launch
    /// (`cli`/`file`/`profile`/`default`), kept so a live theme reload can
    /// rebuild the title with the new preset name (CTX-0898).
    pub(crate) theme_source: String,
    /// Window opacity from the effective config (CTX-0223
    /// `window.opacity`; default `1.0` = opaque). Applied to the platform
    /// [`WindowConfig`] at creation and to the
    /// renderer at GPU attach (CTX-0290): the platform requests compositor
    /// blending where supported, and the renderer scales its premultiplied
    /// output so the value has a visible effect. Platforms without
    /// premultiplied compositing stay opaque with a loud warning.
    pub(crate) opacity: f32,
    /// Background blur radius from the effective config (CTX-0832/OQ-038
    /// `window.blur_radius`). The config layer accepts only `0` (no blur)
    /// until a blur contract lands, so startup always observes `0`; the
    /// platform seam stays in place for that future contract.
    pub(crate) blur_radius: u32,
    pub(crate) handle: Option<WindowHandle>,
    pub(crate) id: Option<WindowId>,
    /// Physical-pixel caret rect last pushed to the platform IME via
    /// `WindowHandle::set_ime_cursor_area` (CTX-0367). Change detection
    /// keeps the sync to one call per actual caret move instead of one per
    /// frame.
    pub(crate) ime_cursor_area: Option<bitty_runtime::ImeCursorArea>,
    /// Last OS window title applied from `ColdEvent::TitleChanged`
    /// (CTX-0382). `None` until the first OSC 0/2 arrives; the change gate
    /// keeps identical titles from churning the titlebar.
    pub(crate) last_applied_title: Option<String>,
    /// Count of sanitized title applications (CTX-0382 diagnostics): stays
    /// at one per distinct title, proving no per-frame churn.
    pub(crate) title_applies: u64,
    /// Title-handoff boundary (CTX-0570). `None` headlessly (no window), in
    /// which case application still records state but performs no OS call;
    /// production sets this when the window handle is created, and tests
    /// install a recording double through `TerminalApp::set_os_title_sink`.
    pub(crate) os_title_sink: Option<Box<dyn OsTitleSink>>,
    /// Last OS cursor icon applied from the focused pane's `OSC 22` stack
    /// (issue #1762) unless a hyperlink hover wins (OSC 8 in #1759 or
    /// plaintext in #1760, R-005/OQ-004).
    /// `None` until the first icon arrives; the change gate keeps identical
    /// icons from churning the OS pointer.
    pub(crate) last_applied_cursor: Option<bitty_platform::CursorIcon>,
    /// Count of cursor-icon applications (issue #1762 diagnostics): stays
    /// at one per distinct icon, proving no per-frame churn.
    pub(crate) cursor_applies: u64,
    /// Cursor-handoff boundary (issue #1762). `None` headlessly (no window),
    /// in which case application still records state but performs no OS call;
    /// production sets this when the window handle is created, and tests
    /// install a recording double through `TerminalApp::set_os_cursor_sink`.
    pub(crate) os_cursor_sink: Option<Box<dyn OsCursorSink>>,
    /// Last native titlebar color pair synchronized from the active runtime
    /// background/foreground (`CTX-1942`, `bitty#3331`). Seeded from the
    /// startup runtime palette so window creation via `window_config()` does
    /// not duplicate DWM calls on the first idle tick, while any subsequent
    /// live theme or `OSC 10`/`OSC 11` change updates all open windows once.
    pub(crate) last_applied_titlebar_colors: Option<bitty_platform::TitlebarColors>,
    /// Count of runtime titlebar color updates after startup (`CTX-1942`).
    pub(crate) titlebar_color_applies: u64,
    /// Headless test observer for [`TerminalApp::sync_window_titlebar_colors`].
    #[cfg(test)]
    pub(crate) os_titlebar_sink: Option<Box<dyn OsTitlebarSink>>,
}

impl WindowState {
    fn new(
        theme_name: &str,
        source: &str,
        initial_titlebar_colors: bitty_platform::TitlebarColors,
    ) -> Self {
        Self {
            title: window_title_for_theme(theme_name, source),
            theme_source: source.to_string(),
            opacity: 1.0,
            blur_radius: 0,
            handle: None,
            id: None,
            ime_cursor_area: None,
            last_applied_title: None,
            title_applies: 0,
            os_title_sink: None,
            last_applied_cursor: None,
            cursor_applies: 0,
            os_cursor_sink: None,
            last_applied_titlebar_colors: Some(initial_titlebar_colors),
            titlebar_color_applies: 0,
            #[cfg(test)]
            os_titlebar_sink: None,
        }
    }
}

/// Last runtime state observed by plugin event delivery (CTX-0892).
///
/// Delivery is coalesced: at most one event per kind fires per tick, carrying
/// the latest value, so the per-tick bound is structural (one per tracked
/// kind) and a burst of state changes cannot queue work for the VMs.
///
/// CTX-0889: workspace events are coalesced per tick as a diff of the
/// previous and current Core workspace summaries, so each kind fires at most
/// once per workspace per tick (bounded by `MAX_WORKSPACES`), and an
/// intermediate state that a tick never committed is never reported.
///
/// Issue #1828: the same coalescing covers the remaining devtools-declared
/// observation kinds. `terminal.opened` / `terminal.closed` diff the live
/// PTY-backed terminal set (bounded by the leaf count, capped by
/// [`MAX_TERMINAL_EVENTS_PER_TICK`]); `terminal.cwd-changed` diffs the
/// per-terminal `OSC 7` reports (capped by [`MAX_CWD_EVENTS_PER_TICK`]);
/// `terminal.bell` fires at most once per tick when the observed-`BEL`
/// counter advances; `selection.changed` fires at most once per tick on an
/// owner/presence change and never carries selection text (v1). Edge kinds
/// (`process.exited`, `config.reloaded`) are queued by their producers
/// (bounded, drop-oldest) and drained here on the same cold tick path.
/// Every emission runs on the cold tick path (after present), never on the
/// PTY parser hot path, and every payload is bounded (truncated at a char
/// boundary). The declared-kinds precondition is honored by
/// `PluginRuntime::deliver_event` itself (the trace hub records only kinds
/// the owner declares), so this tracker emits unconditionally and the hub
/// filters.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EventTracker {
    title: String,
    window_focused: bool,
    workspaces: Vec<WorkspaceSummary>,
    terminals: Vec<u64>,
    cwds: Vec<(u64, String)>,
    bell_observed: u64,
    selection_owner: Option<u64>,
    has_selection: bool,
}

/// Maximum `terminal.opened` / `terminal.closed` events emitted per tick
/// (issue #1828).
///
/// Live terminals are bounded by the leaf count; this cap is defense-in-depth
/// so one tick never fans out an unbounded burst to the VMs. Excess ids are
/// still adopted into the snapshot (the next tick sees a clean diff), so the
/// cap drops an event, never state.
pub(crate) const MAX_TERMINAL_EVENTS_PER_TICK: usize = 32;
/// Maximum `terminal.cwd-changed` events emitted per tick (issue #1828; same
/// bound rationale as [`MAX_TERMINAL_EVENTS_PER_TICK`]).
pub(crate) const MAX_CWD_EVENTS_PER_TICK: usize = 32;
/// Maximum queued `process.exited` edge events (issue #1828).
///
/// Exits are rare (one per reaped child); the bound is structural. On
/// overflow the oldest queued exit is dropped (`DropOldest`, the accepted v1
/// default) and the snapshot still advances, so the `terminal.closed` diff on
/// the same tick reports the teardown even when its exit code is lost.
pub(crate) const MAX_PENDING_EXITS: usize = 16;
/// Maximum bytes kept from a `cwd` report in a `terminal.cwd-changed`
/// payload (issue #1828; `OSC 7` reports are parser-bounded far below this).
pub(crate) const TERMINAL_CWD_MAX_BYTES: usize = 4096;
/// Maximum bytes kept from a config path in a `config.reloaded` payload
/// (issue #1828).
pub(crate) const CONFIG_PATH_MAX_BYTES: usize = 1024;
/// First bounded wake after a PTY session reports EOF while its child is
/// still unreaped (issue #2443).
///
/// The child has already closed every tty slave fd at EOF; on Linux it
/// normally becomes reapable within microseconds (`exit_files` precedes
/// `exit_notify`), so the first re-poll almost always settles the session.
/// Bounded so a shell that closes its tty before exiting still terminates
/// promptly without depending on an unrelated event-loop wake.
pub(crate) const SHELL_EXIT_POLL_INITIAL: std::time::Duration =
    std::time::Duration::from_millis(10);
/// Upper bound for the post-EOF child-reap poll (issue #2443).
///
/// A child that closed its tty but lingers (for example a daemonizing
/// process) is still observed within this bound; the cap keeps the fallback
/// poll cheap instead of spinning at the initial interval forever.
pub(crate) const SHELL_EXIT_POLL_MAX: std::time::Duration = std::time::Duration::from_millis(500);
/// Maximum queued input-originated plugin command invocations (CTX-1324).
///
/// The static keybinding intercept enqueues `InvokeCommand`, `TogglePalette`,
/// and `OpenComposer` here instead of entering the owning VM on the input hot
/// path (P0-AC-015). The bound matches the runtime band-queue caps (8): one
/// user gesture may fan out to a small burst, while a hostile autorepeat
/// cannot queue unbounded work between two cold ticks. Overflow drops the
/// newest request and emits one attributed diagnostic per drop.
pub(crate) const INPUT_COMMAND_QUEUE_CAPACITY: usize = 8;

/// Stable-id payload for a workspace event (identity only, no content).
fn workspace_id_value(seq: u64) -> LuaValue {
    LuaValue::Integer(i64::try_from(seq).unwrap_or(i64::MAX))
}

/// Stable-id payload for a terminal event (issue #1828; identity only).
fn terminal_id_value(id: u64) -> LuaValue {
    LuaValue::Integer(i64::try_from(id).unwrap_or(i64::MAX))
}

/// Truncates `s` to at most `max` bytes at a char boundary (issue #1828).
///
/// Payloads from untrusted PTY output (`OSC 7` cwd) and the filesystem
/// (config path) are already bounded upstream; this is defense-in-depth so
/// one envelope never exceeds its documented bound.
fn truncate_to_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Coalesced workspace events between two committed summaries (CTX-0889).
///
/// Order: `closed`, `created`, `renamed`, `changed`, `focused`, each in
/// workspace order. Payloads are identity-only: `{ id }`, plus `name` for
/// `created`/`renamed`. `changed` means the panel list of a surviving
/// workspace changed (count or order) or the window scratchpad occupancy
/// flipped (CTX-0954: occupancy rides every row, so a put/take fires
/// `changed`; the bar re-lists for the count). Time O(w^2) over `w <= 16`
/// workspaces; allocates only when something changed.
fn workspace_changes(
    previous: &[WorkspaceSummary],
    current: &[WorkspaceSummary],
) -> Vec<(&'static str, LuaValue)> {
    let mut events = Vec::new();
    // Empty previous is the first snapshot: establish baseline, emit nothing.
    if previous.is_empty() || previous == current {
        return events;
    }
    let find = |rows: &[WorkspaceSummary], seq: u64| rows.iter().position(|row| row.seq == seq);
    for old in previous {
        if find(current, old.seq).is_none() {
            events.push((
                "workspace.closed",
                LuaValue::table([("id", workspace_id_value(old.seq))]),
            ));
        }
    }
    for new in current {
        if find(previous, new.seq).is_none() {
            events.push((
                "workspace.created",
                LuaValue::table([
                    ("id", workspace_id_value(new.seq)),
                    ("name", LuaValue::String(new.name.clone())),
                ]),
            ));
        }
    }
    for new in current {
        if let Some(old) = find(previous, new.seq).map(|index| &previous[index]) {
            if old.name != new.name {
                events.push((
                    "workspace.renamed",
                    LuaValue::table([
                        ("id", workspace_id_value(new.seq)),
                        ("name", LuaValue::String(new.name.clone())),
                    ]),
                ));
            }
        }
    }
    for new in current {
        if let Some(old) = find(previous, new.seq).map(|index| &previous[index]) {
            if old.panel_ids != new.panel_ids
                || old.scratchpad_count != new.scratchpad_count
                || old.scratchpad_occupied != new.scratchpad_occupied
            {
                events.push((
                    "workspace.changed",
                    LuaValue::table([("id", workspace_id_value(new.seq))]),
                ));
            }
        }
    }
    let active = |rows: &[WorkspaceSummary]| rows.iter().find(|row| row.active).map(|row| row.seq);
    if let Some(seq) = active(current) {
        if active(previous) != Some(seq) {
            events.push((
                "workspace.focused",
                LuaValue::table([("id", workspace_id_value(seq))]),
            ));
        }
    }
    events
}

/// One tick's snapshots for [`EventTracker::take_changes`] (issue #1828).
///
/// Bundles the eight diff inputs so the diff keeps two arguments under the
/// lint bound; every field is a cold-tick read, never the PTY hot path.
struct TrackerSnapshot<'a> {
    title: &'a str,
    window_focused: bool,
    workspaces: &'a [WorkspaceSummary],
    terminals: &'a [u64],
    cwds: &'a [(u64, String)],
    bell_observed: u64,
    selection_owner: Option<u64>,
    has_selection: bool,
}

impl EventTracker {
    fn from_runtime(runtime: &Runtime) -> Self {
        Self {
            title: runtime.state().title().to_string(),
            window_focused: runtime.is_window_focused(),
            workspaces: runtime.workspace_summaries(),
            terminals: runtime.live_terminal_ids(),
            cwds: runtime.terminal_cwds(),
            bell_observed: runtime.bell_observed(),
            selection_owner: runtime.selection_owner().map(|view| view.0),
            has_selection: runtime.has_selection(),
        }
    }

    /// Diffs the tracker against the current state, updates it, and returns
    /// the coalesced events to deliver in order. Allocates only on change.
    ///
    /// Order: `workspace.*` (existing CTX-0889 order), `terminal.opened`
    /// (ascending id), `terminal.closed` (ascending id),
    /// `terminal.cwd-changed` (ascending id), `terminal.title-changed`,
    /// `terminal.bell`, `focus.changed`, `selection.changed`. Terminal and
    /// cwd diffs are capped ([`MAX_TERMINAL_EVENTS_PER_TICK`] /
    /// [`MAX_CWD_EVENTS_PER_TICK`]); bell and selection coalesce to at most
    /// one each per tick.
    fn take_changes(&mut self, snap: TrackerSnapshot<'_>) -> Vec<(&'static str, LuaValue)> {
        let TrackerSnapshot {
            title,
            window_focused,
            workspaces,
            terminals,
            cwds,
            bell_observed,
            selection_owner,
            has_selection,
        } = snap;
        let mut events = workspace_changes(&self.workspaces, workspaces);
        if !events.is_empty() || self.workspaces.as_slice() != workspaces {
            self.workspaces = workspaces.to_vec();
        }
        // Terminal lifecycle: opened for new ids, closed for removed ids.
        // Both lists arrive sorted; the snapshot always advances even when
        // the cap drops events, so the next tick diffs clean state.
        let mut opened: Vec<u64> = terminals
            .iter()
            .copied()
            .filter(|id| !self.terminals.contains(id))
            .collect();
        opened.sort_unstable();
        let mut closed: Vec<u64> = self
            .terminals
            .iter()
            .copied()
            .filter(|id| !terminals.contains(id))
            .collect();
        closed.sort_unstable();
        self.terminals = terminals.to_vec();
        for id in opened.into_iter().take(MAX_TERMINAL_EVENTS_PER_TICK) {
            events.push((
                "terminal.opened",
                LuaValue::table([("terminal_id", terminal_id_value(id))]),
            ));
        }
        for id in closed.into_iter().take(MAX_TERMINAL_EVENTS_PER_TICK) {
            events.push((
                "terminal.closed",
                LuaValue::table([("terminal_id", terminal_id_value(id))]),
            ));
        }
        // Cwd reports: one event per terminal whose report changed. Covers
        // surviving terminals with a new report, new terminals that already
        // report, and reports that cleared (emitted with an empty `cwd` so
        // the clear is observable). Capped like the lifecycle diff.
        fn cwd_of(rows: &[(u64, String)], id: u64) -> Option<&String> {
            rows.iter()
                .find(|(row_id, _)| *row_id == id)
                .map(|(_, cwd)| cwd)
        }
        let mut cwd_events: Vec<(u64, String)> = Vec::new();
        for (id, cwd) in cwds {
            let changed = match cwd_of(&self.cwds, *id) {
                Some(old) => old != cwd,
                None => true,
            };
            if changed {
                cwd_events.push((*id, cwd.clone()));
            }
        }
        for (id, _) in &self.cwds {
            if cwd_of(cwds, *id).is_none() {
                cwd_events.push((*id, String::new()));
            }
        }
        cwd_events.sort_by_key(|(id, _)| *id);
        self.cwds = cwds.to_vec();
        for (id, cwd) in cwd_events.into_iter().take(MAX_CWD_EVENTS_PER_TICK) {
            events.push((
                "terminal.cwd-changed",
                LuaValue::table([
                    ("terminal_id", terminal_id_value(id)),
                    (
                        "cwd",
                        LuaValue::String(truncate_to_bytes(&cwd, TERMINAL_CWD_MAX_BYTES)),
                    ),
                ]),
            ));
        }
        if self.title != title {
            self.title = title.to_string();
            events.push((
                "terminal.title-changed",
                LuaValue::table([("title", LuaValue::String(self.title.clone()))]),
            ));
        }
        // Bell: any advance of the observed counter since the last tick
        // means at least one `BEL` arrived; coalesce the burst to one event.
        // The payload is intentionally empty (v1 carries no bell metadata).
        if self.bell_observed != bell_observed {
            self.bell_observed = bell_observed;
            events.push(("terminal.bell", LuaValue::Table(Vec::new())));
        }
        if self.window_focused != window_focused {
            self.window_focused = window_focused;
            events.push((
                "focus.changed",
                LuaValue::table([("focused", LuaValue::Bool(window_focused))]),
            ));
        }
        // Selection: owner or presence changed. The payload carries
        // `selected` plus the owning `view_id` when one exists and never
        // carries selection text (v1).
        if self.selection_owner != selection_owner || self.has_selection != has_selection {
            self.selection_owner = selection_owner;
            self.has_selection = has_selection;
            let mut table = vec![(
                LuaValue::String(String::from("selected")),
                LuaValue::Bool(has_selection),
            )];
            if let Some(owner) = selection_owner {
                table.push((
                    LuaValue::String(String::from("view_id")),
                    terminal_id_value(owner),
                ));
            }
            events.push(("selection.changed", LuaValue::Table(table)));
        }
        events
    }
}

/// One armed plugin-backed scratchpad launch (issue #3205): the slot that will
/// adopt the next materialized plugin panel, plus the qualified command whose
/// dispatch armed it. The command is what lets a refusal clear exactly this
/// latch instead of leaving it armed for an unrelated panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPluginScratchpad {
    /// Scratchpad slot that adopts the panel this launch creates.
    pub(crate) slot: String,
    /// Qualified `<owner:command>` the launch dispatched.
    pub(crate) command: String,
}

/// `AppModifiers` lives in [`crate::chrome_keys`] (CTX-0233 pure move).
/// The Correct Terminal handler: owns `Runtime`, an optional window, and the
/// real PTY pump via `Runtime::poll_pty` (plus an opt-in synthetic demo pump
/// only when explicitly attached for debug/tests).
/// All business stays in `bitty-runtime`; this type only wires
/// `PlatformEvent` → `Runtime` and `tick` → present, with real `GpuContext`
/// attachment for the single-window vertical slice.
///
/// CTX-0481 state slimming: cohesive state lives in [`WindowState`] and
/// [`crate::chrome_keys::ChromeState`] so this type keeps only the core
/// runtime, pump, and gate fields.
pub(crate) struct TerminalApp {
    /// Shared handle to the Core runtime (bitty#2388, CTX-1929).
    ///
    /// The handle is `Rc<RefCell<Runtime>>` so the composition root can hand a
    /// `'static`-capable backend — [`bitty_runtime::plugin_runtime::RuntimePanelContentBackend`]
    /// — the same runtime the app owns, without either half holding a raw
    /// `&mut`. Every access goes through `borrow()`/`borrow_mut()` guards;
    /// re-entrancy from a runtime callback fails closed in the backend
    /// (`E_UI_UNAVAILABLE`) instead of panicking, the same fence
    /// `runtime/ui_panel.rs` documents.
    pub(crate) runtime: std::rc::Rc<std::cell::RefCell<Runtime>>,
    /// Window handle, title, opacity, and IME/title counters.
    pub(crate) window: WindowState,
    /// Identity-keyed registry of the OS windows this process owns
    /// (bitty#1765, slice 1).
    ///
    /// The startup window is registered from the `Resumed` creation path; a
    /// `new_window` command admits another row through
    /// [`Self::service_new_window_requests`]. Rows hold the live handle and
    /// renderer attachment point, never a raw pointer.
    pub(crate) windows: crate::window_registry::WindowRegistry<WindowHandle>,
    /// Latched `new_window` requests (`bitty_config::ChromeAction::NewWindow`).
    ///
    /// The input hot path owns no [`EventContext`], so a bound `new_window`
    /// chord only latches the request here;
    /// [`Self::service_new_window_requests`] performs it on the next turn that
    /// has a platform context. Bounded by the registry ceiling so input can
    /// never queue unbounded window creation.
    pub(crate) pending_new_windows: usize,
    /// Scratchpad slot waiting for a GUI plugin panel (issue #3205).
    ///
    /// Armed when a plugin-backed scratchpad launch is accepted on the bounded
    /// input queue; the next `bitty.panel.create` materialization adopts its
    /// leaf into [`PendingPluginScratchpad::slot`] instead of splitting the
    /// focused pane. The armed command travels with it so the dispatch that
    /// the queue promised can clear it on a refusal: a launch that was refused
    /// (no plugin VM, undeclared command, callee error, bad args payload) never
    /// carries over to the next unrelated plugin panel.
    pub(crate) pending_plugin_scratchpad: Option<PendingPluginScratchpad>,
    /// Secondary windows whose first surface attach was deferred because the
    /// OS window reported no size yet (bitty#1765, slice 2).
    ///
    /// Bounded by the registry ceiling: only a registered window can be
    /// deferred, and the first non-zero `Resized` retries the attach exactly
    /// once, so a deferred window cannot turn every later resize into another
    /// attach attempt.
    pub(crate) deferred_window_surfaces: Vec<WindowId>,
    /// Last `bitty_runtime::Runtime::window_surface_drops` value this app
    /// reported, so a released secondary surface is logged once instead of on
    /// every subsequent tick (bitty#1765, slice 2).
    pub(crate) window_surface_drops_logged: u64,
    /// Demo pump channel when explicitly attached for debug/tests
    /// (`None` in real sessions — CTX-0167).
    pub(crate) pty_rx: Option<Receiver<Vec<u8>>>,
    pub(crate) _pty_thread: Option<JoinHandle<()>>,
    /// Count of `tick` calls that presented a frame.
    pub(crate) presented_frames: u64,
    /// Built-in main-loop stall watchdog (issue #2483, bitty#2830).
    ///
    /// Release builds start it by default; debug builds start it only with an
    /// explicit enable value, and `BITTY_HANG_WATCHDOG=0` disables it
    /// everywhere. Both constructors ([`Self::with_theme`] for real sessions,
    /// and the test-only `Self::with_demo_pump`) obtain it from
    /// [`StallWatchdog::from_env`], so a headless or test-mode invocation that
    /// never constructs this app starts no monitor and installs no `SIGUSR1`
    /// handler. Phase marks are observability only: they never alter routing,
    /// timing, or runtime state.
    pub(crate) stall_watchdog: Option<StallWatchdog>,
    /// Opt-in periodic memory attribution dump (bitty#2859).
    ///
    /// `None` unless `BITTY_MEMORY_REPORT_SECS` names a positive interval.
    /// The per-tick cost while armed is one `Instant` compare; the report
    /// itself (a bounded `/proc` sample plus a rendered string) runs at most
    /// once per interval, never on the input or paint path.
    pub(crate) memory_report: Option<crate::memory_report::MemoryReportDump>,
    /// One-shot latch so a broken report directory logs its warning once.
    pub(crate) memory_report_failed: bool,
    /// Bounded backoff for a parked plugin command's cold-tick resume wake
    /// (bitty#2830).
    pub(crate) parked_command_backoff: ParkedCommandBackoff,
    /// Bounded, self-clearing wake for a frame that is owed with no other
    /// deadline armed (bitty#2830).
    ///
    /// `AboutToWait` is the last place that can notice "a frame is still owed
    /// and nothing is going to wake me"; without this it answers `set_wait()`
    /// and the loop parks until unrelated input.
    pub(crate) present_nudge: PresentNudge,
    /// Test-only override for the surface-retry wake (issue #2570 B1).
    #[cfg(test)]
    pub(crate) test_surface_retry_deadline: Option<std::time::Instant>,
    /// Test-only override for the present-owed query (bitty#2830).
    ///
    /// The pathological "retained damage with no deadline" state lives inside
    /// the runtime (a rejected stale-atlas frame, a scene-store borrow
    /// conflict), so the `AboutToWait` wiring test pins the handoff directly -
    /// the same shape as [`Self::test_surface_retry_deadline`]. The production
    /// query is exercised against a real rejection in `bitty-runtime`.
    #[cfg(test)]
    pub(crate) test_present_owed: Option<bool>,
    /// Test-only override for the compositor-confirmation wake (bitty#2989).
    #[cfg(test)]
    pub(crate) test_present_confirm_deadline: Option<std::time::Instant>,
    /// Test-only clock for the plugin timer pump (bitty#2899).
    ///
    /// Production pumps at `Instant::now()`; the idle-wake regression drives
    /// an activation-time timer to its deadline without sleeping.
    #[cfg(test)]
    pub(crate) test_now: Option<std::time::Instant>,
    /// When the current hidden-surface repair probe asked the compositor for
    /// a redraw (bitty#2830 hypothesis 2).
    ///
    /// A served redraw is the only proof a suspended surface is mapped again:
    /// if the compositor answers the probe, the reveal edge that was lost is
    /// reconstructed from the frame callback. `None` when no probe is
    /// outstanding; bounded by [`HIDDEN_REPAIR_PROBE_TTL`] so a stale probe
    /// can never re-open the gate on an unrelated redraw.
    hidden_repair_probe_at: Option<std::time::Instant>,
    /// Chrome-owned key state (keymaps, modifier mirror, held keys, zoom).
    pub(crate) chrome: crate::chrome_keys::ChromeState,
    /// Frozen startup spawn recipe so `new_split` leaves replay the exact
    /// program/shell resolution (CTX-0176).
    pub(crate) spawn_spec: SpawnSpec,
    /// Deferred startup shell spawn (CTX-1719).
    ///
    /// A windowed run must not create the primary PTY before the window has a
    /// grid: the runtime's configured 80x24 default would be the child's
    /// first `TIOCGWINSZ`, and a program that samples it once at startup
    /// (Hermes Agent) then lays out a 80x24 UI inside a larger pane forever.
    /// `Some(fail_loud)` while the spawn is owed; the first committed window
    /// grid consumes it (see [`Self::spawn_deferred_startup_shells`]).
    /// `None` when startup spawned eagerly (headless, test mode, tests).
    pub(crate) pending_startup_spawn: Option<PendingStartupSpawn>,
    /// A live window resize has been applied since the window existed.
    ///
    /// The deferred spawn waits for this edge: winit delivers the
    /// compositor's real size as a `Resized` event. A window that never
    /// materializes (headless fallback inside the event loop) sets it too:
    /// there is no better grid to wait for.
    pub(crate) startup_grid_ready: bool,
    /// Deadline for the deferred startup spawn to wait for a window resize
    /// (CTX-1719).
    ///
    /// A compositor that never delivers a `Resized` (or a window that is
    /// created without one) must not leave the session shell-less: once this
    /// bound passes, the spawn proceeds at whatever grid the runtime holds.
    pub(crate) startup_spawn_deadline: Option<std::time::Instant>,
    /// Stderr verbosity gate (CTX-0190). Default [`LogLevel::Warn`] (quiet):
    /// per-frame `bitty tick` lines require `Debug`/`Trace`. User-facing key
    /// info (paste confirm/cancel, startup summary) and warnings/errors
    /// bypass this gate and always emit.
    pub(crate) log_level: LogLevel,
    /// Session persistence gate (CTX-0393): exit paths save the session
    /// best-effort when true. Startup clears it for `--safe` (recovery must
    /// neither read nor clobber the saved session) and `--headless`
    /// (deterministic CI must not clobber it either). Default true so tests
    /// using [`Self::with_theme`] keep the production behavior.
    pub(crate) session_persistence: bool,
    /// Shared live plugin snapshot (CTX-0481): `drive_tick` commits the
    /// runtime's committed generation here so `bitty.terminal.snapshot`
    /// never serves the frozen generation-1 view. `None` when no plugin VM
    /// exists or a test does not exercise the bridge.
    pub(crate) live_snapshot: Option<std::rc::Rc<crate::plugin_runtime::LiveSnapshot>>,
    /// Shared live workspace source (CTX-0889): `drive_tick` publishes
    /// Core's workspace summaries here so `bitty.workspace.list()` serves
    /// committed state. `None` without a plugin runtime.
    pub(crate) live_workspaces: Option<std::rc::Rc<crate::plugin_runtime::LiveWorkspaces>>,
    /// Live resolved-keymap source shared with the plugin runtime (issue
    /// #2405): startup seeds it and [`Self::adopt_live_config`] republishes
    /// after an accepted reload, so `bitty.keymaps.list()` reflects the table
    /// the input path uses. `None` without a plugin runtime.
    pub(crate) live_keymaps: Option<std::rc::Rc<crate::plugin_runtime::LiveKeymaps>>,
    /// Live Core target/anchor source shared with the plugin runtime
    /// (issue #2253): `drive_tick` publishes the runtime's plain-data rows so
    /// target sessions read last-tick state without reaching live layout.
    pub(crate) live_targets: Option<std::rc::Rc<crate::plugin_runtime::LiveTargets>>,
    /// Shared live pin-target snapshot (CTX-1115): `drive_tick` publishes
    /// the active-workspace leaf ids plus the window-global pinned ids here
    /// so the deferred `bitty.panel.set_pinned` backend validates against
    /// committed state. `None` without a plugin runtime.
    pub(crate) live_pin_state: Option<std::rc::Rc<crate::plugin_runtime::LivePinState>>,
    /// Bounded transcript provider (CTX-1352): `drive_tick` samples newly
    /// completed scrollback lines into its redacted ring. `None` without a
    /// plugin runtime or capture opt-in.
    pub(crate) live_history: Option<std::rc::Rc<bitty_runtime::plugin_runtime::TranscriptHistory>>,
    /// Core-published placement target for the `terminal` scene slot
    /// (bitty#2785): the focused leaf id, refreshed every tick before plugin
    /// work. `None` without a plugin runtime; the plugin never writes it.
    pub(crate) scene_target: Option<std::rc::Rc<std::cell::Cell<Option<ViewId>>>>,
    /// Core-published `WorkspaceId` of the presented workspace's focused leaf
    /// (OQ-084 B-2): refreshed next to the scene target so the
    /// `bitty.panel.create` backend attributes a created panel to the
    /// workspace the user is looking at. `None` without a plugin runtime; the
    /// plugin never writes it.
    pub(crate) focused_workspace: Option<std::rc::Rc<std::cell::Cell<Option<WorkspaceId>>>>,
    /// Pending Dwindle layout operations for plugin-created panels (CTX-1859).
    pub(crate) panel_layout_ops: Option<crate::plugin_runtime::PluginPanelLayoutQueue>,
    /// Plugin runtime (CTX-0892): owns all plugin VMs, delivers events,
    /// dispatches commands. Kept alive by the app loop.
    pub(crate) plugin_runtime: Option<PluginRuntime>,
    /// Safe recovery latch (W-103 S-5, CTX-0929): mirrors the process
    /// `--safe` flag so the composer cutover (and any later plugin-owned
    /// UX) selects the retained Core path without consulting a VM.
    /// Production startup sets it from the CLI flag; tests set it
    /// explicitly. Default false (normal startup).
    pub(crate) safe_mode: bool,
    /// Dispatch-failure fallback latch (W-103 S-5, CTX-0929): set when an
    /// ACTIVE-plugin open dispatch fails and the retained Core composer
    /// opens instead. While latched AND the Core session is open, key
    /// routing serves the Core session even though the plugin still owns
    /// the UX (prevents a stranded visible-but-dead session). The latch
    /// clears whenever no Core session is open, so the next open retries
    /// the plugin. Default false.
    pub(crate) composer_core_fallback_latched: bool,
    /// Issue #1783: a last-pane `close_view` that confirms the window-close
    /// gate requests application exit. `apply_chrome_action` sets this; the
    /// event loop consumes it via `take_chrome_exit_request` (save +
    /// shutdown + `ctx.exit()`), so the chord path shares the single exit
    /// owner instead of exiting inline. Default false.
    pub(crate) chrome_close_exit_requested: bool,
    /// Previous runtime state for event change detection (CTX-0892).
    /// Updated in place by [`EventTracker::take_changes`] each tick; changes
    /// trigger plugin events.
    event_tracker: EventTracker,
    /// Plugin notification queue drops already reported (CTX-1033 #1827):
    /// [`Self::drain_plugin_notifications`] warns once per tick while the
    /// cumulative [`PluginRuntime::notifications_dropped`] counter grows
    /// past this baseline, so a saturated `platform.notify` producer stays
    /// observable without spamming one line per dropped notice.
    last_plugin_queue_dropped: u64,
    /// Queued `process.exited` edges from [`Self::reap_exited_shells`]
    /// (issue #1828).
    ///
    /// Pushed on the event-loop reap path (never the PTY hot path),
    /// drained by [`Self::deliver_runtime_events`] on the next cold tick.
    /// Bounded ([`MAX_PENDING_EXITS`], drop-oldest); the `terminal.closed`
    /// diff on the same tick still reports the teardown when an exit code
    /// is dropped.
    pending_exits: std::collections::VecDeque<PendingExit>,
    /// Coalesced `config.reloaded` edge from `drive_tick` (issue #1828).
    ///
    /// Set when a file-poll or `ctl` reload applies on this tick, drained
    /// by [`Self::deliver_runtime_events`] on the same tick. At most one
    /// per tick; a second reload on the same tick overwrites the first.
    pending_config: Option<PendingConfigReload>,
    /// Bounded child-reap poll armed after a PTY session reports EOF while
    /// its child is still unreaped (issue #2443). `None` when every live
    /// session's exit has been observed or no session has reached EOF.
    shell_exit_poll: Option<ShellExitPoll>,
    /// Input-originated plugin command invocations awaiting the cold phase
    /// (CTX-1324, P0-AC-015).
    ///
    /// The static keybinding intercept queues `InvokeCommand`,
    /// `TogglePalette`, and `OpenComposer` here; [`Self::pump_cold_commands`]
    /// drains them on `AboutToWait` and re-runs the original chrome action, so
    /// lifecycle, registration, schema, origin, and host-capability gates are
    /// revalidated at execution time. Bounded
    /// ([`INPUT_COMMAND_QUEUE_CAPACITY`], drop-newest with an attributed
    /// diagnostic); never drained from input, redraw, or PTY-readable arms.
    pub(crate) pending_input_commands: std::collections::VecDeque<bitty_config::ChromeAction>,
    /// Cumulative dropped input-path command invocations (CTX-1324).
    pending_input_commands_dropped: u64,
    /// Live accessibility projection owner (bitty#1768).
    ///
    /// Default off: [`A11ySnapshotBridge::disabled`] holds no host and no
    /// adapter, so the per-tick candidate refresh costs one boolean check and
    /// builds no snapshot. The composition root enables it through
    /// [`Self::with_a11y_settings`] from core policy only (never plugin input),
    /// and [`Self::shutdown_runtime`] releases it on every exit path.
    a11y: A11ySnapshotBridge,
    /// One-shot latch so a refused accessibility ingest reports once instead
    /// of on every frame (bitty#1768).
    a11y_refresh_warned: bool,
}

/// Queued process-exit edge (issue #1828; bounded, see
/// [`MAX_PENDING_EXITS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingExit {
    /// `ViewId.0` of the exited terminal.
    pub(crate) terminal_id: u64,
    /// Raw exit code from `bitty_pty::ExitStatus::code`.
    pub(crate) exit_code: u32,
}

/// Deferred startup shell spawn (CTX-1719).
///
/// A windowed run creates the primary and pane PTYs only after the window's
/// first grid is committed, so the child's first `TIOCGWINSZ` reports the
/// cells the painter shows rather than the runtime's configured default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingStartupSpawn {
    /// `--fail-loud`: a failed spawn exits with [`crate::EXIT_STARTUP`]
    /// instead of continuing without a child.
    pub(crate) fail_loud: bool,
}

/// Coalesced config-reload edge (issue #1828; at most one per tick).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingConfigReload {
    /// Resolved config path (or `(ctl)` for a `ctl`-triggered reload),
    /// truncated to [`CONFIG_PATH_MAX_BYTES`].
    pub(crate) path: String,
    /// Machine-readable reload kind (`applied`; only applied reloads emit).
    pub(crate) kind: String,
}

/// Outcome of polling exited child processes across pane and primary sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellExitOutcome {
    /// No shell child exited during this reap pass.
    NoExit,
    /// At least one split pane shell exited and its panel was closed.
    PaneClosed,
    /// The last remaining shell exited; the session must close.
    AppExiting,
}

/// Bounded wake schedule for a child whose PTY closed but whose exit status
/// is not reapable yet (issue #2443).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShellExitPoll {
    /// Next permitted reap attempt.
    next_at: std::time::Instant,
    /// Current backoff interval (starts at [`SHELL_EXIT_POLL_INITIAL`]).
    interval: std::time::Duration,
}

impl TerminalApp {
    /// Theme-aware constructor for real sessions (CTX-0167).
    ///
    /// Never attaches the synthetic demo pump: `pty_rx` stays `None` so
    /// startup shows only the shell (and shell init output). The window
    /// title still carries the resolved preset + source layer, so the
    /// config path remains visible without polluting the grid.
    ///
    /// Test-only convenience today: production wraps the runtime before
    /// plugin discovery so the same shared handle reaches the panel content
    /// backend (CTX-1929), which only [`Self::with_theme_shared`] accepts;
    /// every non-test caller therefore uses the shared form.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_theme(
        runtime: Runtime,
        theme_name: &str,
        source: &str,
        keymaps: Vec<bitty_config::ResolvedKeymap>,
        spawn_spec: SpawnSpec,
    ) -> Self {
        Self::with_theme_shared(
            std::rc::Rc::new(std::cell::RefCell::new(runtime)),
            theme_name,
            source,
            keymaps,
            spawn_spec,
        )
    }

    /// Same construction over a runtime the caller already wrapped in the
    /// shared handle (bitty#2388, CTX-1929).
    ///
    /// Production wraps before plugin discovery so the SAME handle can be
    /// handed to the composition root for
    /// `RuntimePanelContentBackend::new`; this constructor is the seam that
    /// accepts it. Behavior is otherwise identical to [`Self::with_theme`].
    pub(crate) fn with_theme_shared(
        runtime: std::rc::Rc<std::cell::RefCell<Runtime>>,
        theme_name: &str,
        source: &str,
        keymaps: Vec<bitty_config::ResolvedKeymap>,
        spawn_spec: SpawnSpec,
    ) -> Self {
        // CTX-1929: the runtime lives behind the shared handle from here on;
        // the two startup reads below take it through a `borrow()` guard and
        // the field stores the same handle the app drives for its lifetime.
        let event_tracker = EventTracker::from_runtime(&runtime.borrow());
        let initial_titlebar_colors = Self::titlebar_colors_for_runtime(&runtime.borrow());
        let stall_watchdog =
            StallWatchdog::from_env(std::sync::Arc::clone(runtime.borrow().hang_gauges()));
        let memory_report = crate::memory_report::MemoryReportDump::from_env();
        Self {
            runtime,
            window: WindowState::new(theme_name, source, initial_titlebar_colors),
            windows: crate::window_registry::WindowRegistry::new(),
            pending_new_windows: 0,
            pending_plugin_scratchpad: None,
            deferred_window_surfaces: Vec::new(),
            window_surface_drops_logged: 0,
            pty_rx: None,
            _pty_thread: None,
            presented_frames: 0,
            stall_watchdog,
            memory_report,
            memory_report_failed: false,
            parked_command_backoff: ParkedCommandBackoff::default(),
            present_nudge: PresentNudge::default(),
            #[cfg(test)]
            test_surface_retry_deadline: None,
            #[cfg(test)]
            test_present_owed: None,
            #[cfg(test)]
            test_present_confirm_deadline: None,
            #[cfg(test)]
            test_now: None,
            hidden_repair_probe_at: None,
            chrome: crate::chrome_keys::ChromeState::new(keymaps),
            spawn_spec,
            pending_startup_spawn: None,
            startup_grid_ready: false,
            startup_spawn_deadline: None,
            log_level: LogLevel::default_level(),
            session_persistence: true,
            live_snapshot: None,
            live_workspaces: None,
            live_keymaps: None,
            live_targets: None,
            live_pin_state: None,
            live_history: None,
            scene_target: None,
            focused_workspace: None,
            panel_layout_ops: None,
            plugin_runtime: None,
            safe_mode: false,
            composer_core_fallback_latched: false,
            chrome_close_exit_requested: false,
            event_tracker,
            last_plugin_queue_dropped: 0,
            pending_exits: std::collections::VecDeque::new(),
            pending_config: None,
            shell_exit_poll: None,
            pending_input_commands: std::collections::VecDeque::new(),
            pending_input_commands_dropped: 0,
            a11y: A11ySnapshotBridge::disabled(),
            a11y_refresh_warned: false,
        }
    }

    /// Test constructor with the synthetic demo pump attached.
    ///
    /// Same as [`Self::with_theme`] plus a bounded `spawn_demo_pty_pump`
    /// burst naming `theme_name`/`source`. Tests that legitimately need
    /// synthetic bytes use this instead of `with_theme`; production uses
    /// [`Self::attach_demo_pump`] behind [`crate::layout_cmd::demo_pump_enabled_from_env`].
    #[cfg(test)]
    pub(crate) fn with_demo_pump(
        runtime: Runtime,
        theme_name: &str,
        source: &str,
        keymaps: Vec<bitty_config::ResolvedKeymap>,
        spawn_spec: SpawnSpec,
    ) -> Self {
        let (pty_rx, handle) = spawn_demo_pty_pump_with_theme(theme_name, source);
        // CTX-1929: same shared-handle shape as [`Self::with_theme`].
        let runtime = std::rc::Rc::new(std::cell::RefCell::new(runtime));
        let event_tracker = EventTracker::from_runtime(&runtime.borrow());
        let initial_titlebar_colors = Self::titlebar_colors_for_runtime(&runtime.borrow());
        let stall_watchdog =
            StallWatchdog::from_env(std::sync::Arc::clone(runtime.borrow().hang_gauges()));
        Self {
            runtime,
            window: WindowState::new(theme_name, source, initial_titlebar_colors),
            windows: crate::window_registry::WindowRegistry::new(),
            pending_new_windows: 0,
            pending_plugin_scratchpad: None,
            deferred_window_surfaces: Vec::new(),
            window_surface_drops_logged: 0,
            pty_rx: Some(pty_rx),
            _pty_thread: Some(handle),
            presented_frames: 0,
            stall_watchdog,
            memory_report: None,
            memory_report_failed: false,
            parked_command_backoff: ParkedCommandBackoff::default(),
            present_nudge: PresentNudge::default(),
            #[cfg(test)]
            test_surface_retry_deadline: None,
            #[cfg(test)]
            test_present_owed: None,
            #[cfg(test)]
            test_present_confirm_deadline: None,
            #[cfg(test)]
            test_now: None,
            hidden_repair_probe_at: None,
            chrome: crate::chrome_keys::ChromeState::new(keymaps),
            spawn_spec,
            pending_startup_spawn: None,
            startup_grid_ready: false,
            startup_spawn_deadline: None,
            log_level: LogLevel::default_level(),
            session_persistence: true,
            live_snapshot: None,
            live_workspaces: None,
            live_keymaps: None,
            live_targets: None,
            live_pin_state: None,
            live_history: None,
            scene_target: None,
            focused_workspace: None,
            panel_layout_ops: None,
            plugin_runtime: None,
            safe_mode: false,
            composer_core_fallback_latched: false,
            chrome_close_exit_requested: false,
            event_tracker,
            last_plugin_queue_dropped: 0,
            pending_exits: std::collections::VecDeque::new(),
            pending_config: None,
            shell_exit_poll: None,
            pending_input_commands: std::collections::VecDeque::new(),
            pending_input_commands_dropped: 0,
            a11y: A11ySnapshotBridge::disabled(),
            a11y_refresh_warned: false,
        }
    }

    /// Defers the startup shell spawn until the window's first grid (CTX-1719).
    ///
    /// The windowed startup path calls this instead of spawning immediately:
    /// the PTY must be created at the grid the painter will show, never at
    /// the runtime's configured default. [`Self::spawn_deferred_startup_shells`]
    /// consumes the request once the event loop has applied the window's
    /// first resize.
    pub(crate) fn defer_startup_shells(&mut self, fail_loud: bool) {
        self.pending_startup_spawn = Some(PendingStartupSpawn { fail_loud });
        self.startup_grid_ready = false;
        self.startup_spawn_deadline = Some(std::time::Instant::now() + STARTUP_SPAWN_WINDOW_MAX);
    }

    /// Spawns the deferred primary and pane shells at the committed grid.
    ///
    /// Returns `true` when this call performed the spawn. A no-op while no
    /// spawn is owed or the window's grid is not known yet, so the event loop
    /// can call it unconditionally. On `--fail-loud` a failed spawn exits
    /// with [`crate::EXIT_STARTUP`], matching the eager startup path.
    pub(crate) fn spawn_deferred_startup_shells(&mut self) -> bool {
        if self.pending_startup_spawn.is_none() {
            return false;
        }
        if !self.startup_grid_ready {
            // Bounded safety net: a compositor that never delivers a resize
            // must not leave the session shell-less. After the window the
            // grid we have is the best available one.
            let expired = self
                .startup_spawn_deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline);
            if !expired {
                return false;
            }
            crate::logging::warn(|| {
                String::from(
                    "bitty: no window resize before the startup spawn deadline; spawning at the current grid",
                )
            });
        }
        let Some(pending) = self.pending_startup_spawn.take() else {
            return false;
        };
        let spawn = crate::spawn_startup_shells(&mut self.runtime.borrow_mut(), &self.spawn_spec);
        // bitty#2928: an unresolvable default is fatal here too, even when the
        // windowed start was not `--fail-loud`.
        if let Some(err) = spawn.error.as_ref().filter(|err| err.is_fatal()) {
            eprintln!("bitty: startup failed: {err}");
            std::process::exit(crate::EXIT_STARTUP);
        }
        if pending.fail_loud && spawn.failed() {
            eprintln!("bitty: startup failed (--fail-loud): PTY shell startup did not complete");
            std::process::exit(crate::EXIT_STARTUP);
        }
        let snapshot = self.runtime.borrow().snapshot();
        crate::logging::info(|| {
            format!(
                "bitty: deferred startup shell spawned at grid {}x{} (has_pty={})",
                snapshot.width,
                snapshot.height,
                self.runtime.borrow().has_pty()
            )
        });
        true
    }

    /// Attaches the synthetic demo pump to an existing app (CTX-0167).
    ///
    /// Debug escape hatch for the real startup path: called only when
    /// [`crate::layout_cmd::demo_pump_enabled_from_env`] is true (`BITTY_DEMO_PUMP=1`).
    /// No-op when a pump is already attached.
    pub(crate) fn attach_demo_pump(&mut self, theme_name: &str, source: &str) {
        if self.pty_rx.is_some() {
            return;
        }
        let (pty_rx, handle) = spawn_demo_pty_pump_with_theme(theme_name, source);
        self.pty_rx = Some(pty_rx);
        self._pty_thread = Some(handle);
    }

    /// Sets the stderr verbosity gate (CTX-0190). Call once at startup from
    /// [`crate::logging::effective_log_level`]; tests set it explicitly to prove gating.
    pub(crate) fn set_log_level(&mut self, level: LogLevel) {
        self.log_level = level;
    }

    /// Enables or disables session save-on-exit (CTX-0393). Production
    /// startup passes `!safe && !headless`: safe recovery and headless
    /// smoke runs must never overwrite the saved session.
    pub(crate) fn set_session_persistence(&mut self, enabled: bool) {
        self.session_persistence = enabled;
    }

    /// Consumes a pending chrome-requested window exit (issue #1783).
    /// Returns `true` once when a last-pane `close_view` confirmed the
    /// window-close gate; the event loop owns the save + shutdown + exit.
    pub(crate) fn take_chrome_exit_request(&mut self) -> bool {
        std::mem::take(&mut self.chrome_close_exit_requested)
    }

    /// Runs the chrome action queued by a non-captured right/middle press
    /// (issue #2474) through the same dispatcher and modal rules as a bound
    /// keymap.
    ///
    /// A capturing close/workspace/panel modal consumes a non-confirm action
    /// exactly like a bound chord (no action, no PTY bytes), while its own
    /// confirmation gesture still dispatches; a pending paste never captures.
    /// Returns `true` only when the action confirms a whole-window close; the
    /// event loop owns the save + shutdown + exit, matching the key path.
    /// No queued action is a no-op (default `mouse.right = "none"`).
    pub(crate) fn dispatch_pending_mouse_action(&mut self) -> bool {
        // CTX-1929: hoist the take out of the match scrutinee so the borrow
        // guard is released before the arms dispatch `&mut self` work.
        let pending = self.runtime.borrow_mut().take_pending_mouse_action();
        match pending {
            Some(action) => {
                if !self.modal_allows_mouse_action(&action) {
                    crate::logging::info(|| {
                        "bitty: mouse action captured by an active modal".to_string()
                    });
                    return false;
                }
                self.apply_input_chrome_action(action)
            }
            None => false,
        }
    }

    /// Best-effort session save for exit paths (CTX-0393): one bounded
    /// capture plus one atomic write, no retries. Loud one-line outcome on
    /// stderr (counts only, never session contents); failures never block
    /// shutdown. Raw `SIGTERM`/`SIGHUP` that bypasses the event loop skips
    /// this hook (documented gap); the atomic format still rules out a
    /// partial file.
    fn save_session_best_effort(&self, reason: &'static str) {
        if !self.session_persistence {
            return;
        }
        let outcome = self.runtime.borrow().save_session_on_exit();
        let Some((class, line)) = session_save_report(&outcome, reason) else {
            return;
        };
        match class {
            SessionSaveLogClass::Info => crate::logging::info(|| line),
            SessionSaveLogClass::Warn => crate::logging::warn(|| line),
        }
    }

    /// Applies one embedder surface-visibility edge (issues #2589/#2570).
    ///
    /// A redundant hide is a no-op, so the bounded lifecycle log stays free
    /// of repeated deliveries. A redundant reveal is not: it is still a
    /// reveal proof, and the frame on screen can predate output written while
    /// the surface was suspended without a gate-closing edge (bitty#3030).
    /// The runtime queues one from-truth frame for it without changing the
    /// gate, so a native reveal the #2989 repair pre-empted is never lost.
    fn set_surface_gate(&mut self, visible: bool, reason: &'static str) {
        if self.runtime.borrow().is_surface_visible() == visible {
            if visible {
                // A repair probe belongs to the hidden incarnation; a real
                // reveal edge ends it even when the gate is already open.
                self.hidden_repair_probe_at = None;
                self.runtime.borrow_mut().set_surface_visibility(true);
            }
            return;
        }
        // A repair probe belongs to the hidden surface incarnation that armed
        // it: any real edge ends it (bitty#2830 hypothesis 2).
        self.hidden_repair_probe_at = None;
        self.runtime.borrow_mut().set_surface_visibility(visible);
        log_surface_gate(visible, reason);
    }

    /// Reopens the occlusion gate on input-delivery proof (bitty#3023).
    ///
    /// A compositor delivers key, pointer, and scroll events only to a mapped,
    /// focused surface, so routed input is a reveal edge that does not depend
    /// on the redraw-starvation probe or on a native `Occluded(false)` -
    /// exactly the edge a Hyprland workspace return omits. The runtime's
    /// reveal transition queues one from-truth frame, so the next loop turn
    /// repaints the stale screen instead of only applying this event's delta.
    ///
    /// An already-open gate is not proof the screen is current: the #2989
    /// confirmation repair reopens it speculatively while the surface is still
    /// occluded, and a committed frame the compositor never confirmed leaves
    /// the gate open with stale pixels. Input delivery is the stronger proof,
    /// so it queues the same from-truth frame a transition does instead of
    /// waiting for the confirmation bound (bitty#3032). A settled surface owes
    /// nothing and stays frame-on-demand.
    pub(crate) fn reveal_surface_from_input(&mut self) {
        if let Some(win) = self.window.handle.as_ref() {
            win.note_input_reveal();
        }
        // A settled, visible surface owes nothing: keep frame-on-demand.
        if self.runtime.borrow().is_surface_visible()
            && !self.runtime.borrow().surface_reveal_unproven()
        {
            return;
        }
        self.set_surface_gate(true, "input");
    }

    /// Whether a hidden-surface repair probe is still outstanding.
    ///
    /// bitty#3023 regression seam: an input-driven reveal must end the probe
    /// armed for the hidden incarnation, like every other real edge.
    #[cfg(all(test, feature = "input-vm-test-support"))]
    pub(crate) fn hidden_repair_probe_pending(&self) -> bool {
        self.hidden_repair_probe_at.is_some()
    }

    /// Runs one bounded hidden-surface repair probe (bitty#2830 hypothesis 2).
    ///
    /// Consumes a [`Runtime::hidden_repair_deadline`] wake. The probe asks the
    /// compositor for one redraw; on Wayland the gate stays closed until the
    /// frame callback proves the surface is mapped again
    /// ([`Self::apply_hidden_repair_probe`]). A genuinely hidden surface keeps
    /// its retained damage and gets one attempt per
    /// `HIDDEN_REPAIR_INTERVAL_MS`, never a busy loop.
    pub(crate) fn repair_hidden_surface(&mut self, now: std::time::Instant) {
        if self.runtime.borrow().is_surface_visible() {
            self.hidden_repair_probe_at = None;
            return;
        }
        self.hidden_repair_probe_at = Some(now);
        if let Some(win) = self.window.handle.as_ref() {
            win.request_redraw();
        }
        self.runtime.borrow_mut().note_hidden_repair_at(now);
    }

    /// Applies the proof a hidden-surface repair probe received.
    ///
    /// On Wayland the platform has no "is the surface mapped" accessor; the
    /// compositor serving a frame callback is that answer, and the
    /// redraw-starvation probe already derives its synthetic occlusion edge
    /// from the same signal. A served redraw inside [`HIDDEN_REPAIR_PROBE_TTL`]
    /// therefore reconstructs the reveal edge that was lost (a dropped
    /// `Resumed`/`Occluded(false)`), and the runtime's own reveal path queues
    /// the from-truth frame. Returns whether the gate was opened.
    ///
    /// This proof is Wayland-specific: winit's X11 backend synthesizes
    /// `RedrawRequested` for a `request_redraw()` on the event loop instead
    /// of gating it on a compositor frame callback, so a served redraw there
    /// only proves the loop ran, not that a still-occluded window became
    /// mapped. The X11 path loses nothing by trying (presenting to an
    /// unmapped window is a no-op rather than a swap-chain wait), but the
    /// "still occluded never presents" statement belongs to the Wayland
    /// probe.
    pub(crate) fn apply_hidden_repair_probe(
        &mut self,
        served: bool,
        now: std::time::Instant,
    ) -> bool {
        let Some(asked_at) = self.hidden_repair_probe_at else {
            return false;
        };
        self.hidden_repair_probe_at = None;
        if !served || now.saturating_duration_since(asked_at) > HIDDEN_REPAIR_PROBE_TTL {
            return false;
        }
        if self.runtime.borrow().is_surface_visible() {
            return false;
        }
        self.set_surface_gate(true, "hidden-repair");
        true
    }

    /// Mark the active main-loop phase for the opt-in stall watchdog.
    ///
    /// One relaxed store plus a timestamp when enabled; a leaked null check
    /// when disabled. Never changes control flow.
    fn watchdog_phase(&self, phase: Phase) {
        // Issue #2570: the crash report needs the phase even when the opt-in
        // stall watchdog is disabled. One relaxed atomic store either way.
        crate::crash_report::set_phase(phase);
        if let Some(watchdog) = self.stall_watchdog.as_ref() {
            watchdog.enter(phase);
        }
    }

    /// Tell the watchdog the loop is parked in `ControlFlow::Wait`, so a quiet
    /// window is not a stall.
    /// Surface-retry wake, with a test override for the AboutToWait wiring.
    fn surface_retry_wake(&self) -> Option<std::time::Instant> {
        #[cfg(test)]
        if let Some(deadline) = self.test_surface_retry_deadline {
            return Some(deadline);
        }
        self.runtime.borrow().surface_retry_deadline()
    }

    /// Whether the runtime still owes a presented frame (bitty#2830).
    ///
    /// Wraps [`bitty_runtime::Runtime::present_owed`] with the test override
    /// the `AboutToWait` wiring test uses, the same shape as
    /// [`Self::surface_retry_wake`].
    fn present_owed(&self) -> bool {
        #[cfg(test)]
        if let Some(owed) = self.test_present_owed {
            return owed;
        }
        self.runtime.borrow().present_owed()
    }

    /// Compositor-confirmation wake, with a test override (bitty#2989).
    fn present_confirm_wake(&self) -> Option<std::time::Instant> {
        #[cfg(test)]
        if let Some(deadline) = self.test_present_confirm_deadline {
            return Some(deadline);
        }
        self.runtime.borrow().present_confirm_deadline()
    }

    fn watchdog_idle(&self) {
        if let Some(watchdog) = self.stall_watchdog.as_ref() {
            watchdog.presented(self.presented_frames);
            watchdog.idle();
        }
    }

    /// Publishes the presented-frame counter to the hang watchdog.
    ///
    /// bitty#2830: the no-present detector compares this counter against the
    /// bounded bound, so a hidden surface that keeps parsing output but never
    /// paints is reported as `trigger=no-present` while the phase heartbeat
    /// alone would call it healthy. One relaxed store per present.
    fn watchdog_presented(&self) {
        if let Some(watchdog) = self.stall_watchdog.as_ref() {
            watchdog.presented(self.presented_frames);
        }
    }

    /// Writes one memory attribution report when the opt-in cadence is due
    /// (bitty#2859).
    ///
    /// Disabled sessions return on the first `Option` check. An armed session
    /// pays one `Instant` compare per tick; the report itself samples `/proc`
    /// and renders a bounded string, so it never runs on the input or paint
    /// path. A write failure is reported once and retried next interval.
    pub(crate) fn maybe_write_memory_report(&mut self) {
        let now = std::time::Instant::now();
        let Some(dump) = self.memory_report.as_ref() else {
            return;
        };
        if !dump.due(now) {
            return;
        }
        let report = crate::memory_report::current_report(
            &self.runtime.borrow(),
            self.plugin_runtime.as_ref(),
        );
        let dir = dump.dir().to_path_buf();
        let result = crate::memory_report::write_report(&report, &dir);
        if let Some(dump) = self.memory_report.as_mut() {
            dump.written(now);
        }
        if let Err(error) = result {
            crate::memory_report::note_failure(&mut self.memory_report_failed, &dir, &error);
        }
    }

    /// Publish the identifiers a stall report should name.
    ///
    /// Throttled cold-path sample (at most once per 500 ms): reads committed
    /// runtime state and the bounded discovery/band lists, so the monitor
    /// thread never touches a live `Runtime` or plugin VM.
    fn refresh_watchdog_context(&self) {
        let Some(watchdog) = self.stall_watchdog.as_ref() else {
            return;
        };
        // Sampling allocates the bounded id lists, so the watchdog throttles
        // it: at most one sample per 500 ms, and never when disabled.
        if !watchdog.context_due() {
            return;
        }
        // bitty#2830: app-owned queue depths and the plugin-side gauges ride
        // the same bounded cadence as the identifier sample. The gauges arc
        // is cloned out so the borrow guard ends with this statement.
        let gauges = std::sync::Arc::clone(self.runtime.borrow().hang_gauges());
        gauges.set_input_commands(
            self.pending_input_commands.len(),
            self.pending_input_commands_dropped,
        );
        gauges.set_pending_exits(self.pending_exits.len());
        if let Some(plugin) = self.plugin_runtime.as_ref() {
            plugin.publish_hang_gauges();
        }
        let discovered = self
            .plugin_runtime
            .as_ref()
            .map(|runtime| runtime.discovered_ids())
            .unwrap_or_default();
        let plugin_count = discovered.len();
        let plugin_ids = discovered
            .into_iter()
            .take(8)
            .map(|id| id.as_str().to_string())
            .collect();
        // CTX-1929: `chrome_bands` hands back a reference into the runtime,
        // so the guard binding below stays alive for the two derived rows
        // (both owned before the sample is built).
        let runtime = self.runtime.borrow();
        let bands = runtime.chrome_bands();
        let band_count =
            bands.top.len() + bands.bottom.len() + bands.left.len() + bands.right.len();
        let band_plugin_ids = bands
            .top
            .iter()
            .chain(bands.bottom.iter())
            .chain(bands.left.iter())
            .chain(bands.right.iter())
            .take(8)
            .map(|band| band.plugin_id.clone())
            .collect();
        let occlusion = self
            .window
            .handle
            .as_ref()
            .map(WindowHandle::occlusion_snapshot)
            .unwrap_or_default();
        watchdog.update_context(WatchdogContext {
            focused_view: self.runtime.borrow().focused_view().map(|view| view.0),
            leaf_count: self.runtime.borrow().leaf_count(),
            pane_count: self.runtime.borrow().pane_view_ids().len(),
            scrollback_lines: self.runtime.borrow().scrollback_len(),
            plugin_count,
            plugin_ids,
            band_count,
            band_plugin_ids,
            presented_frames: self.presented_frames,
            surface: bitty_render::telemetry::snapshot(),
            lifecycle: crate::crash_report::last_lifecycle_name(),
            surface_visible: self.runtime.borrow().is_surface_visible(),
            redraw_pending_ms: occlusion
                .pending
                .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX)),
            probe_redraw_seen: occlusion.redraw_seen,
            probe_occluded: occlusion.occluded,
        });
    }

    /// Sets the window opacity applied at creation and GPU attach
    /// (CTX-0223/CTX-0290). Call once at startup from the effective config;
    /// the value is sanitized by the platform
    /// [`WindowConfig`] and the renderer
    /// surface, so out-of-range inputs degrade instead of failing creation.
    pub(crate) fn with_window_opacity(mut self, opacity: f32) -> Self {
        self.window.opacity = opacity;
        self
    }

    /// Sets the background blur radius applied at window creation (CTX-0832).
    /// Call once at startup from the effective config. OQ-038 accepts only
    /// `0` today, so the shipped config never requests blur; this seam is
    /// retained for a future platform-blur contract.
    pub(crate) fn with_blur_radius(mut self, blur_radius: u32) -> Self {
        self.window.blur_radius = blur_radius;
        self
    }

    /// Attaches the shared live plugin snapshot (CTX-0481). Production
    /// startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`] so
    /// `bitty.terminal.snapshot` tracks committed state; tests and
    /// plugin-less runs leave it `None`.
    pub(crate) fn with_live_snapshot(
        mut self,
        snapshot: Option<std::rc::Rc<crate::plugin_runtime::LiveSnapshot>>,
    ) -> Self {
        self.live_snapshot = snapshot;
        self
    }

    /// Attaches the shared live workspace source (CTX-0889). Production
    /// startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; plugin-less runs
    /// leave it `None`.
    pub(crate) fn with_live_workspaces(
        mut self,
        workspaces: Option<std::rc::Rc<crate::plugin_runtime::LiveWorkspaces>>,
    ) -> Self {
        self.live_workspaces = workspaces;
        self
    }

    /// Attaches the live resolved-keymap source (issue #2405). Production
    /// startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; plugin-less runs
    /// leave it `None`.
    pub(crate) fn with_live_keymaps(
        mut self,
        keymaps: Option<std::rc::Rc<crate::plugin_runtime::LiveKeymaps>>,
    ) -> Self {
        self.live_keymaps = keymaps;
        self
    }

    /// Attaches the shared live target/anchor source (issue #2253).
    /// Production startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; plugin-less runs
    /// leave it `None`.
    pub(crate) fn with_live_targets(
        mut self,
        targets: Option<std::rc::Rc<crate::plugin_runtime::LiveTargets>>,
    ) -> Self {
        self.live_targets = targets;
        self
    }

    /// Attaches the shared live pin-target snapshot (CTX-1115). Production
    /// startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; plugin-less runs
    /// leave it `None`.
    pub(crate) fn with_live_pin_state(
        mut self,
        pin_state: Option<std::rc::Rc<crate::plugin_runtime::LivePinState>>,
    ) -> Self {
        self.live_pin_state = pin_state;
        self
    }

    /// Attaches the live bounded transcript provider (CTX-1352). Production
    /// startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; plugin-less runs
    /// leave it `None`.
    pub(crate) fn with_live_history(
        mut self,
        history: Option<std::rc::Rc<bitty_runtime::plugin_runtime::TranscriptHistory>>,
    ) -> Self {
        self.live_history = history;
        self
    }

    /// Attaches the plugin runtime (CTX-0892). Production startup passes
    /// the runtime returned by [`crate::plugin_runtime::discover_and_activate`];
    /// tests and plugin-less runs leave it `None`.
    pub(crate) fn with_plugin_runtime(mut self, mut runtime: Option<PluginRuntime>) -> Self {
        // bitty#2830: share the Core gauge handle so a hung plugin callback is
        // visible in the watchdog dump without borrowing plugin state.
        if let Some(plugin) = runtime.as_mut() {
            plugin.set_hang_gauges(std::sync::Arc::clone(self.runtime.borrow().hang_gauges()));
            plugin.set_window_focused(self.runtime.borrow().is_window_focused());
        }
        self.plugin_runtime = runtime;
        self
    }

    /// Installs the production panel scene host (bitty#2785).
    ///
    /// Production startup passes the shared `PanelRuntime` returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; the present loop
    /// reads the attached scenes from the one store, and the plugin services
    /// attach through the same handle. Plugin-less runs and failed host
    /// construction leave it `None`, which keeps every leaf on the grid path.
    pub(crate) fn with_panel_scene_host(
        self,
        host: Option<std::rc::Rc<std::cell::RefCell<bitty_runtime::registry::PanelRuntime>>>,
    ) -> Self {
        if let Some(host) = host {
            // CTX-1935: stamp the app's `--safe` latch onto the host before
            // the install, so the latch holds whichever order the
            // composition root wires the two builders in (the shipped
            // `main.rs` order sets `with_safe_mode` after this call, which
            // the runtime forward covers; this stamp covers the reverse).
            host.borrow_mut().set_safe_scene_paint(self.safe_mode);
            self.runtime.borrow_mut().install_shared_scene_host(host);
            // bitty#2388 (CTX-1936): the hosted panel surface is also where
            // the app-level zoom owner lands — the same posture that can
            // present a content layer is the posture whose `Fullscreen`
            // mode is answerable, and the owner is the one zoom table the
            // `toggle_zoom` gesture drives. A `--safe` or plugin-less run
            // never installs the host, so the mode keeps failing closed with
            // the typed refusal there, like every other unhosted surface.
            self.runtime
                .borrow_mut()
                .set_panel_fullscreen_owner(Some(std::rc::Rc::new(
                    crate::chrome_keys::AppFullscreenOwner::new(std::rc::Rc::clone(
                        &self.chrome.zoom,
                    )),
                )));
        }
        self
    }

    /// Attaches the Core-published placement target for the `terminal` scene
    /// slot (bitty#2785).
    ///
    /// Production startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; [`Self::drive_tick`]
    /// publishes the live focused leaf before plugin work, so a mount always
    /// targets the leaf the user is looking at.
    pub(crate) fn with_scene_target(
        mut self,
        target: Option<std::rc::Rc<std::cell::Cell<Option<ViewId>>>>,
    ) -> Self {
        self.scene_target = target;
        self
    }

    /// Attaches the Core-published `WorkspaceId` of the presented workspace
    /// (OQ-084 B-2).
    ///
    /// Production startup passes the handle returned by
    /// [`crate::plugin_runtime::discover_and_activate`]; [`Self::drive_tick`]
    /// refreshes it with [`Runtime::focused_workspace_id`] before plugin work,
    /// so `bitty.panel.create` attributes the panel to the workspace the user
    /// is looking at. `None` without a plugin runtime leaves the create path
    /// failing closed with `E_UI_UNAVAILABLE`.
    pub(crate) fn with_focused_workspace(
        mut self,
        workspace: Option<std::rc::Rc<std::cell::Cell<Option<WorkspaceId>>>>,
    ) -> Self {
        self.focused_workspace = workspace;
        self
    }

    /// Attaches the pending Dwindle layout queue for plugin-created panels
    /// (CTX-1859).
    pub(crate) fn with_panel_layout_ops(
        mut self,
        ops: Option<crate::plugin_runtime::PluginPanelLayoutQueue>,
    ) -> Self {
        self.panel_layout_ops = ops;
        self
    }

    /// Sets the safe recovery latch (W-103 S-5, CTX-0929). Production
    /// startup passes the `--safe` flag; the composer cutover reads it to
    /// select the retained Core path without consulting a VM, and the scene
    /// paint path reads it through the installed panel host (CTX-1935):
    /// latched, every extension-declared scene style paints flat.
    pub(crate) fn with_safe_mode(mut self, safe_mode: bool) -> Self {
        self.safe_mode = safe_mode;
        // CTX-1935: forward the latch to the shared scene host the present
        // loop paints through. The shipped composition installs the host
        // before this builder runs, so the forward lands on the live host;
        // a host installed after this call picks the latch up through the
        // install-time stamp in `with_panel_scene_host`.
        self.runtime.borrow_mut().set_safe_scene_paint(safe_mode);
        self
    }

    /// Installs the accessibility projection settings (bitty#1768).
    ///
    /// The composition root decides `settings` from core policy only (the
    /// opt-in plus the safe-mode veto, see
    /// [`crate::observability::a11y_exposure_allowed`]); no plugin input
    /// reaches this method. Disabled settings keep the app's default-off
    /// bridge: no host, no adapter, no ingest, and no extra snapshot per
    /// tick.
    pub(crate) fn with_a11y_settings(mut self, settings: A11ySettings) -> Self {
        self.a11y = A11ySnapshotBridge::new(settings);
        self.a11y_refresh_warned = false;
        self
    }

    /// Shuts the runtime down after releasing the accessibility projection.
    ///
    /// Every session-exit path calls this instead of `Runtime::shutdown` so
    /// the accessibility adapter is dropped first (bitty#1768): no tree stays
    /// exposed after the session ends, and a backend added later cannot be
    /// left holding a generation the runtime has already torn down.
    fn shutdown_runtime(&mut self) {
        self.a11y.shutdown();
        self.runtime.borrow_mut().shutdown();
    }

    /// Whether the accessibility projection is active (bitty#1768).
    #[cfg(test)]
    pub(crate) fn a11y_is_active(&self) -> bool {
        self.a11y.is_active()
    }

    /// Successful accessibility ingests so far (bitty#1768).
    #[cfg(test)]
    pub(crate) fn a11y_ingest_count(&self) -> u64 {
        self.a11y.ingest_count()
    }

    /// Nodes in the live accessibility projection (bitty#1768).
    #[cfg(test)]
    pub(crate) fn a11y_node_count(&self) -> usize {
        self.a11y.node_count()
    }

    /// Terminal text rows in the live accessibility projection (bitty#1768).
    #[cfg(test)]
    pub(crate) fn a11y_terminal_row_count(&self) -> usize {
        self.a11y.terminal_row_count()
    }

    /// Reports a refused accessibility ingest once per session (bitty#1768).
    ///
    /// The adapter fails closed, so nothing swaps and no partial tree is
    /// exposed; the only Core action is one warning. A per-frame repeat would
    /// flood stderr for a condition the projection bounds have to fix.
    fn report_a11y_refresh_failure(&mut self, err: &impl std::fmt::Display) {
        if self.a11y_refresh_warned {
            return;
        }
        self.a11y_refresh_warned = true;
        crate::logging::warn(|| format!("bitty: accessibility projection refresh refused: {err}"));
    }

    /// Composer ownership for this input path (W-103 S-5 cutover rule,
    /// retained through E-CUT retirement CTX-0968).
    ///
    /// The ACTIVE composer plugin owns the editing UX via
    /// overlay/capture/submit/editor; every other state (safe mode,
    /// zero-plugin startup, uninstalled, not activated, version or
    /// capability mismatch) is retained-deleted: fail-closed with a
    /// diagnostic, no Core composer session (E-CUT-1/2/4 retired it).
    pub(crate) fn composer_owner(&self) -> crate::composer_owner::ComposerOwner {
        crate::composer_owner::decide_composer_owner(self.safe_mode, self.plugin_runtime.as_ref())
    }

    /// True when the ACTIVE composer plugin owns the editing UX.
    pub(crate) fn composer_plugin_owns(&self) -> bool {
        self.composer_owner().plugin_owns()
    }

    /// Retired-core open (E-CUT, CTX-0968): fail-closed, no session.
    ///
    /// The Core composer engine is deleted; the plugin owns editing UX.
    /// Retained callers (dispatch-error fallback, editor-exit paths) land
    /// here and receive a diagnostic only. The fallback latch is retained
    /// for dispatch observability but no session is ever opened.
    pub(crate) fn open_retained_composer(&mut self) {
        if self.composer_plugin_owns() {
            self.composer_core_fallback_latched = true;
        }
        eprintln!(
            "bitty: composer retired (E-CUT): no retained Core session; plugin owns editing UX"
        );
    }

    /// Dispatches one composer session verb to the ACTIVE plugin
    /// (`<id>:<verb>` via the plugin runtime).
    ///
    /// Fails closed with a diagnostic when the plugin does not own the
    /// editing UX or the dispatch itself fails; there is no retained Core
    /// fallback after E-CUT (retained-deleted, fail-closed).
    pub(crate) fn dispatch_composer_command(&mut self, verb: &str) -> Result<(), String> {
        use crate::composer_owner::{COMPOSER_KNOWN_VERBS, COMPOSER_PLUGIN_ID, ComposerOwner};
        if !COMPOSER_KNOWN_VERBS.contains(&verb) {
            return Err(format!(
                "composer verb '{verb}' is not a known composer command"
            ));
        }
        if !self.composer_plugin_owns() {
            let ComposerOwner::RetainedCore(reason) = self.composer_owner() else {
                unreachable!("plugin_owns false implies retained");
            };
            return Err(reason.diagnostic());
        }
        let id = bitty_plugin_host::manifest::PluginId::new(COMPOSER_PLUGIN_ID)
            .map_err(|error| format!("composer plugin id invalid: {error}"))?;
        let Some(runtime) = self.plugin_runtime.as_mut() else {
            return Err(String::from("composer plugin runtime is gone"));
        };
        let outcome = runtime.dispatch_command(&id, verb, &[]);
        match outcome {
            // CTX-1033 (issue #1827): surface the dispatch result on the
            // banner like every other command dispatch; the unit return
            // contract is unchanged.
            Ok(result) => {
                self.surface_dispatch_result(COMPOSER_PLUGIN_ID, verb, &result);
                Ok(())
            }
            // bitty #2314: a command that reached the RC-1 wall budget is
            // parked, not refused; the cold pump resumes it and surfaces its
            // result on a later tick.
            Err(error) if error.is_parked() => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Injects the effective-config Leader binding (CTX-0723 #981).
    ///
    /// Resolved once at startup from `leader_key` / `leader_timeout_ms`
    /// via [`bitty_config::resolve_leader_for`]; the input path arms the
    /// hint session on these chords.
    pub(crate) fn with_leader(mut self, leader: bitty_config::ResolvedLeader) -> Self {
        self.chrome = self.chrome.with_leader(leader);
        self
    }

    /// Injects the effective-config hint kill switch (CTX-0735 #981).
    ///
    /// Resolved once at startup from `hints_enabled` via
    /// [`bitty_config::resolve_hint_config`]; while disabled the Leader
    /// never arms a hint session.
    pub(crate) fn with_hints_enabled(mut self, enabled: bool) -> Self {
        self.chrome = self.chrome.with_hints_enabled(enabled);
        self
    }

    /// Injects the resolved prefix-sequence bindings (CTX-1002 #1650).
    ///
    /// Derived once at startup from the effective `keymaps` table via
    /// [`bitty_config::resolve_prefix_bindings`]; empty when no
    /// `"leader <second>"` entry is configured.
    pub(crate) fn with_prefix_bindings(
        mut self,
        bindings: Vec<bitty_config::PrefixBinding>,
    ) -> Self {
        self.chrome = self.chrome.with_prefix_bindings(bindings);
        self
    }

    /// Injects the effective-config tiled resize step (CTX-0963 #1697).
    ///
    /// Resolved once at startup from `layout.resize_step`; adopted live on
    /// reload via [`Self::adopt_live_config`].
    pub(crate) fn with_resize_step(mut self, step: f32) -> Self {
        self.chrome = self.chrome.with_resize_step(step);
        self
    }

    /// Injects the effective `mod_key` slot (issue #2407).
    ///
    /// Resolved once at startup from `mod_key`; applied to plugin-suggested
    /// `alt`-bearing chords at match time, exactly like the shipped defaults,
    /// and adopted live on reload via [`Self::adopt_live_config`].
    pub(crate) fn with_mod_key(mut self, mod_key: bitty_config::ModKey) -> Self {
        self.chrome = self.chrome.with_mod_key(mod_key);
        self
    }

    /// Adopts the app-owned half of an accepted live reload (CTX-0898, #1522).
    ///
    /// Swaps the resolved keymap table (`keymaps` + `mod_key`), the Leader
    /// binding (`leader_key` + `leader_timeout_ms`, or the canonical
    /// `input.leader` + `input.timeout_len`, CTX-1002), the prefix-sequence
    /// bindings (`"leader <second>"` entries, CTX-1002), the hint kill switch
    /// (`hints_enabled`), the tiled resize step (`layout.resize_step`,
    /// CTX-0963), the `mod_key` slot applied to plugin-suggested chords
    /// (issue #2407), and re-applies the platform transparency hint for
    /// `window.opacity`. A Leader window or hint session armed under the old
    /// binding is cancelled when the binding changes or hints are disabled,
    /// so no stale chord or armed window outlives the reload. Held-key
    /// ownership is kept: a press consumed under the old table still owns its
    /// release (CTX-0229).
    pub(crate) fn adopt_live_config(&mut self, adoption: crate::config_reload::AppAdoption) {
        let leader_changed = self.chrome.leader != adoption.leader;
        let keymaps_changed = self.chrome.keymaps != adoption.keymaps;
        let prefixes_changed = self.chrome.prefix_bindings != adoption.prefix_bindings;
        let hints_disabled = self.chrome.hints_enabled && !adoption.hints_enabled;
        self.chrome.keymaps = adoption.keymaps;
        self.chrome.leader = adoption.leader;
        self.chrome.prefix_bindings = adoption.prefix_bindings;
        self.chrome.hints_enabled = adoption.hints_enabled;
        self.chrome.resize_step = crate::chrome_keys::sanitize_resize_step(adoption.resize_step);
        // Issue #2407: plugin-suggested `alt`-bearing chords follow the same
        // Mod slot as the shipped defaults, so a `mod_key` flip re-spells
        // them on the next keypress without republishing the suggestions.
        self.chrome.mod_key = adoption.mod_key;
        // Issue #2405: keep the plugin keymap source on the exact table the
        // input path now uses, so the next `bitty.keymaps.list()` observes the
        // reloaded registry. No rows are cached: the source stores the typed
        // table and every call converts a fresh bounded page.
        if let Some(live) = self.live_keymaps.as_ref() {
            live.publish(&self.chrome.keymaps);
        }
        // An armed Leader window or hint session was opened under the old
        // binding/table; its follow-up chord could now mean something else,
        // so cancel it (fail-open: keys route normally again).
        if leader_changed || keymaps_changed || prefixes_changed || hints_disabled {
            self.chrome.leader_state = bitty_config::LeaderState::Idle;
            self.runtime.borrow_mut().cw_hint_disarm();
        }
        if (bitty_platform::sanitize_opacity(adoption.window_opacity)
            - bitty_platform::sanitize_opacity(self.window.opacity))
        .abs()
            >= f32::EPSILON
        {
            self.window.opacity = adoption.window_opacity;
            if let Some(handle) = self.window.handle.as_ref() {
                let _ = handle.set_opacity(adoption.window_opacity);
                handle.request_redraw();
            }
        }
        self.refresh_theme_title(&adoption.theme_name);
        self.sync_window_titlebar_colors();
    }

    /// Rebuilds the base window title for a live theme change (CTX-0898).
    ///
    /// The base title is the fallback shown while no terminal-reported
    /// (OSC 0/2) title is active; once an application has set its own title
    /// that title stays on the OS window and only the fallback updates.
    fn refresh_theme_title(&mut self, theme_name: &str) {
        let title = window_title_for_theme(theme_name, &self.window.theme_source);
        if title == self.window.title {
            return;
        }
        let previous = std::mem::replace(&mut self.window.title, title);
        let showing_base = match self.window.last_applied_title.as_deref() {
            None => true,
            Some(applied) => applied == previous,
        };
        if showing_base {
            if self.window.last_applied_title.is_some() {
                self.window.last_applied_title = Some(self.window.title.clone());
            }
            if let Some(sink) = self.window.os_title_sink.as_ref() {
                sink.set_os_title(&self.window.title);
            }
        }
    }

    /// True when per-frame `bitty tick` stderr lines are emitted.
    ///
    /// Hot-path guard: a single comparison, checked before any formatting so
    /// the disabled path pays no allocation. Delegates to
    /// [`LogLevel::tick_enabled`]; the devtools trace path (`Runtime::tick`
    /// return + inspect snapshots) is unaffected and keeps full fidelity.
    pub(crate) fn tick_logging_enabled(&self) -> bool {
        self.log_level.tick_enabled()
    }

    /// Pure tick-line renderer for tests (CTX-0190).
    ///
    /// Returns the exact `bitty tick: ...` line `drive_tick` emits when
    /// [`Self::tick_logging_enabled`] is true. Pure over its inputs so
    /// level-gating tests assert content without capturing stderr.
    /// `uptime_ms` is milliseconds since process start (CTX-1216): headed
    /// idle runs attribute every present to wall time, so a zero-submit
    /// claim is checkable per window instead of per run.
    pub(crate) fn format_tick_line(
        present: &bitty_runtime::PresentStats,
        presented_frames: u64,
        focused: Option<bitty_runtime::ViewId>,
        leafs: usize,
        gpu: bool,
        text_stack: bitty_runtime::TextStack,
        uptime_ms: u64,
    ) -> String {
        format!(
            "bitty tick: t_ms={} frame={} fills={} glyphs={} headless={} gen={} presented_frames={} focused={:?} leafs={} gpu={} text_stack={} images={} images_skipped={}",
            uptime_ms,
            present.frame,
            present.fills,
            present.glyphs,
            present.headless,
            present.generation,
            presented_frames,
            focused,
            leafs,
            gpu,
            text_stack,
            present.images,
            present.images_skipped
        )
    }

    /// Milliseconds since process start for debug tick lines (CTX-1216).
    ///
    /// A function-local static keeps [`Self::format_tick_line`] pure and
    /// every constructor untouched: the clock starts on the first present
    /// of the process, which is all a headed idle attribution needs.
    fn tick_uptime_ms() -> u64 {
        use std::sync::OnceLock;
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// Returns the tick line when logging is enabled, else `None` (CTX-0190).
    ///
    /// `None` means the caller must not touch stderr: this is the bounded,
    /// no-format hot path for the default quiet run.
    pub(crate) fn maybe_format_tick(
        &self,
        present: &bitty_runtime::PresentStats,
    ) -> Option<String> {
        if !self.tick_logging_enabled() {
            return None;
        }
        Some(Self::format_tick_line(
            present,
            self.presented_frames,
            self.runtime.borrow().focused_view(),
            self.runtime.borrow().leaf_count(),
            self.runtime.borrow().has_gpu(),
            self.runtime.borrow().text_stack(),
            Self::tick_uptime_ms(),
        ))
    }

    /// Polls real PTY (`Runtime::poll_pty` bounded 128 KiB) plus the opt-in
    /// demo pump when attached (tests / `BITTY_DEMO_PUMP=1` only).
    /// Returns true when bytes were consumed.
    pub(crate) fn poll_pty_pump(&mut self) -> bool {
        let mut consumed = false;
        // Real PTY first: drain bounded channel via runtime; replies are flushed
        // via `Runtime::write_replies` inside `poll_pty` (bounded 4 KiB, fail-closed).
        //
        // Issue #3122: when a TUI emits a multi-megabyte synchronized frame
        // (`DECSET 2026`, e.g. `agy` `Ctrl+O` expand/collapse or a panel
        // switch `writePrepend`), one runtime poll under the ordinary budget
        // would chop the atomic batch across dozens of event-loop turns and
        // risk breaking out of the deferral mid-scroll. `Runtime::poll_pty`
        // already switches to the burst allowance (`POLL_PTY_SYNC_*`); this
        // loop keeps pumping back-to-back while bytes keep arriving, bounded
        // by that same wall-clock budget so pump latency never regresses.
        let pump_start = std::time::Instant::now();
        let mut rounds = 0usize;
        loop {
            let real = self.runtime.borrow_mut().poll_pty();
            if real > 0 {
                consumed = true;
            }
            rounds += 1;
            // Re-read per round: a single drain may close the `?2026l` batch.
            let (max_rounds, budget) = if self.runtime.borrow().synchronized_update_active() {
                (8usize, bitty_runtime::POLL_PTY_SYNC_TIME_BUDGET)
            } else {
                (2usize, bitty_runtime::POLL_PTY_TIME_BUDGET)
            };
            if real == 0 || rounds >= max_rounds || pump_start.elapsed() >= budget {
                break;
            }
        }
        // Opt-in demo pump (bounded, debug/tests only — `None` in real
        // sessions so startup shows only the shell).
        if let Some(rx) = self.pty_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(chunk) => {
                        self.runtime.borrow_mut().handle_pty_bytes(&chunk);
                        consumed = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        if consumed {
            // bitty#2486: mark this output burst so the present gate waits
            // for the rest of the logical repaint instead of snapshotting a
            // half-applied frame. A no-op for headless/test runtimes, whose
            // settle window stays zero.
            self.runtime.borrow_mut().note_present_input();
        }
        // Flush any replies generated by PTY bytes (bounded, best-effort).
        // `write_replies` is no-op when no live writer (headless keeps replies for `take_replies`).
        let _ = self.runtime.borrow_mut().write_replies();
        // CTX-0731 (#982): advance a hosted `$EDITOR` round trip, if any
        // (non-blocking exit poll; no-op when nothing is hosted).
        self.poll_external_editor();
        consumed
    }

    /// Drives one frame when damage exists, printing stats when a frame was
    /// presented. Returns the stats when a present occurred. Handles GPU vs headless.
    ///
    /// CTX-0190 quiet default: the per-frame `bitty tick` line (plus the
    /// per-tick reply/cold-queue diagnostics) emits only when
    /// [`Self::tick_logging_enabled`] (i.e. `--verbose` / `--log-level
    /// debug|trace`); the format is guarded so the quiet path pays no
    /// formatting cost. The reply-overflow warning stays unconditional
    /// (warn level), and paste/startup/user-facing lines elsewhere bypass
    /// the gate entirely. `Runtime::tick` itself is untouched so devtools
    /// keeps full fidelity.
    /// Pushes the runtime's focused caret rect to the platform IME
    /// (CTX-0367).
    ///
    /// No-op without a window (headless CI) or when the rect is unchanged
    /// since the last push. `None` (cursor hidden/unfocused) leaves the last
    /// platform rect in place: winit exposes no clear call, and the OS
    /// hides the candidate window on focus loss by itself.
    pub(crate) fn sync_ime_cursor_area(&mut self) {
        let Some(window) = self.window.handle.as_ref() else {
            return;
        };
        let area = self.runtime.borrow().ime_cursor_area();
        if area == self.window.ime_cursor_area {
            return;
        }
        self.window.ime_cursor_area = area;
        if let Some(area) = area {
            window.set_ime_cursor_area(area.x, area.y, area.width, area.height);
        }
    }

    pub(crate) fn drive_tick(&mut self) -> Option<bitty_runtime::PresentStats> {
        // Issue #2483: phase marks are watchdog-only observability. They cost
        // one relaxed store when opted in and nothing when disabled.
        self.watchdog_phase(Phase::CtlDrain);
        self.refresh_watchdog_context();
        // CTX-0171: drain IPC runtime-control queue before present so
        // `bitty ctl` mutations (send/split/focus/close/spawn/reload) apply
        // on the main thread — the sole `Runtime` owner — with server-side
        // scope enforcement (never ambient authority).
        // CTX-0481 (#762): a layout-mutating ctl verb must never land on the
        // single-leaf zoom proxy — the pre-mutation hook restores the real
        // tree first (with the staleness/generation check inside
        // `ZoomState`), so the eventual zoom restore cannot drop the pane
        // the verb created.
        // CTX-0792 (#1403): the empty fallback means only entries carrying a
        // connection authorization snapshot can apply; the drain re-validates
        // each snapshot against the live connection authority.
        let _ = ctl::drain_global_control_queue_with(
            &mut self.runtime.borrow_mut(),
            &bitty_ipc::ScopeSet::new(),
            |runtime, method| {
                if ctl::method_mutates_layout(method) {
                    self.chrome.zoom.borrow_mut().restore_for_mutation(runtime);
                }
            },
        );
        // CTX-0814 (#1397): adopt a live config change that landed on disk
        // before the tick commits, so the presented frame reflects the new
        // presentation values. The watcher is a per-tick poll; without an
        // installed context this is a no-op.
        //
        // Issue #1828: an applied reload also stages a coalesced
        // `config.reloaded` edge for the plugin trace path below (at most
        // one per tick; only `applied` reloads emit).
        self.watchdog_phase(Phase::ConfigPoll);
        let scrutinee = crate::config_reload::poll_file(&mut self.runtime.borrow_mut());
        if let Some(info) = scrutinee {
            if info.applied && info.kind == "applied" {
                self.pending_config = Some(PendingConfigReload {
                    path: truncate_to_bytes(&info.path, CONFIG_PATH_MAX_BYTES),
                    kind: info.kind.to_string(),
                });
            }
        }
        // CTX-0898 (#1522): either reload path (ctl verb drained above or the
        // file poll) may have accepted chrome-owned fields; adopt them here
        // on the same tick so keys typed after this frame use the new table.
        // A `ctl`-triggered reload stages only the app half here (the drain
        // above consumed its reply), so an adoption without a file-poll edge
        // above still emits one coalesced `config.reloaded`.
        if let Some(adoption) = crate::config_reload::take_app_adoption() {
            let had_edge = self.pending_config.is_some();
            self.adopt_live_config(adoption);
            if !had_edge {
                self.pending_config = Some(PendingConfigReload {
                    path: String::from("(ctl)"),
                    kind: String::from("applied"),
                });
            }
        }
        self.watchdog_phase(Phase::PluginWorkspace);
        // CTX-0889: apply plugin workspace mutations queued since the last
        // tick before it commits, so the presented frame reflects them.
        self.apply_plugin_workspace_requests();
        // bitty#2785: publish the live placement target after every queued
        // focus change and before any plugin work (timers included), so a
        // `ui.mount("terminal", …)` on this tick lands on the leaf the user
        // is looking at. Core owns this value; plugins never do.
        if let Some(target) = self.scene_target.as_ref() {
            target.set(self.runtime.borrow().focused_view());
        }
        // OQ-084 B-2: publish the presented workspace's minted id on the same
        // edge, so a `panel.create` dispatched on this tick is attributed to
        // the workspace the user is looking at. Core owns the value; plugin
        // input never reaches it.
        if let Some(workspace) = self.focused_workspace.as_ref() {
            workspace.set(self.runtime.borrow().focused_workspace_id());
        }
        // CTX-1115: apply queued `bitty.panel.set_pinned` intents before
        // present, so the presented frame reflects the pin state.
        self.apply_plugin_pin_requests();
        // CTX-1859: materialize or close Dwindle leaves for plugin-created
        // non-terminal panels before present.
        self.apply_plugin_panel_requests();
        // CTX-1139: arm queued `bitty.fx.pulse` intents before present, so
        // the presented frame reflects the pulse.
        self.apply_plugin_fx_requests();
        // CTX-1169 (issue #1976): apply queued `bitty.theme.preview` /
        // `confirm` intents before present, so the presented frame reflects
        // the colorscheme. Previews live-apply with no durable write;
        // confirms commit through the persist backend first.
        self.apply_plugin_theme_requests();
        // CTX-1239 (issue #2101): write queued `bitty.terminal.submit`
        // frames through the single input router before present, so a
        // granted submit lands in the focused PTY on this tick.
        self.apply_plugin_submit_requests();
        // CTX-2254 (bitty#2254): authorize and submit queued
        // `bitty.component.request` submissions to the existing component
        // broker and deliver its responses back to the requesting plugin.
        // Cold tick only: the Lua side never waits on a component, so this
        // path does bounded bookkeeping (one broker poll per tick) and no VM
        // work on the input hot path.
        self.pump_component_requests();
        self.watchdog_phase(Phase::PluginTimers);
        // CTX-1244 (issue #2107): fire due one-shot plugin timers before
        // present, so a timer callback's `bitty.ui.update` lands in
        // `update_chrome_bands` on this same tick and presents while idle.
        // Cold-tick only, never the input hot path (P0-AC-015); no-op
        // without a plugin runtime or armed timers.
        self.pump_plugin_timers();
        // bitty#2388 (CTX-1929): deliver the runtime's queued
        // `panel.content.released` / `panel.content.input-available`
        // observations on the same cold path, right after the timer pump
        // that may have produced them, so a subscriber sees a close-triggered
        // release and an input nudge on this tick instead of never. The pump
        // runs no plugin code before the payload exists, and the release
        // observation itself was already recorded by the runtime.
        self.pump_panel_content_events();
        // CTX-1332 (issue #2213, P0-AC-015): input-triggered band commands are
        // NOT delivered from this render/terminal tick. The cold delivery
        // pump runs only from the `AboutToWait` arm, before this tick runs
        // (see `pump_cold_commands`), so redraw, PTY-readable, resize, and
        // appearance arms never enter an owning plugin VM.
        self.watchdog_phase(Phase::ChromeBands);
        // CTX-0911 (issue #1570): read mounted UiBlocks from plugin runtime,
        // convert to ChromeBands, and push into Runtime before present so
        // bands render on this frame.
        self.update_chrome_bands();
        self.refresh_watchdog_context();
        self.watchdog_phase(Phase::PluginNotifications);
        // CTX-1033 (issue #1827): drain grant-gated plugin notifications
        // into the bounded banner surface before present, so a
        // `bitty.notify.show` from this tick's window paints on this frame.
        self.drain_plugin_notifications();
        self.watchdog_phase(Phase::Overlays);
        // CTX-0943 (W-28 follow-up): enforce the 30s transient timeout, then
        // sync the overlay surface to the (possibly revoked) owner before
        // present so a timed-out session clears on this frame. Both are
        // no-ops without a plugin runtime or an active capture.
        self.expire_overlay_captures();
        // CTX-0941 (accepted W-01): deliver pending `overlay.released`
        // observations on the cold tick path so session end is observable
        // without polling.
        self.deliver_overlay_released();
        // CTX-1431 (`bitty` #2406): deliver queued presentation-overlay
        // dismissal observations on the same cold path. The `Esc` press that
        // dismissed the surface already routed onward; this tick only reports
        // `{ owner, handle, reason }` to subscribers.
        self.deliver_overlay_dismissed();
        // CTX-1170 (issue #1972): deliver the `overlay.input.available`
        // pump nudge on the same cold path when a live capture owner has
        // undrained queued input, so buffer arrival repaints the modal
        // without polling. Ordered after `overlay.released`: a session end
        // is always observable before any new-session data nudge, and a
        // release clears its queue, so the nudge can never name a dead
        // session.
        self.deliver_overlay_input_available();
        self.update_plugin_overlay();
        // Issue #2253: sync the active targeting session's bounded annotation
        // batch into the scene before present. `None` clears the layer.
        self.update_target_annotations();
        // CTX-0943 + #1759/#1760: while a focusable overlay capture holds,
        // suppress underlying hyperlink hover affordances (the modal owns
        // input and obscures the grid). The runtime clears hovers on
        // revalidate and skips hover paints while suppressed.
        self.runtime
            .borrow_mut()
            .set_hover_suppressed_by_overlay(self.overlay_capture_active());
        self.watchdog_phase(Phase::ColdEvents);
        // CTX-0382: drain cold-path events on every tick — including
        // deferred (synchronized update) and idle ticks — because a title
        // change produces no grid damage and would otherwise sit in the
        // bounded queue until unrelated output arrived. Title application
        // is sanitized and change-gated; the other events stay telemetry.
        self.apply_cold_events();
        // Ensure replies that were queued before tick are flushed before present:
        // the runtime's tick consumes snapshot+damage and composites. Issue
        // #2483 deliberately leaves this whole call under one phase: a stall
        // inside compose/present reports as `runtime-tick`, the ANR shape.
        //
        // bitty#3116: `pre_present_notify()` is invoked inside `Surface::present*`
        // immediately before `frame.present()` commits the buffer, rather than
        // before `self.runtime.tick()` — arming `wl_surface.frame` on ticks that
        // defer or skip presenting leaves winit in `FrameCallbackState::Requested`
        // without a commit and starves `RedrawRequested`.
        self.watchdog_phase(Phase::RuntimeTick);
        let stats = self.runtime.borrow_mut().tick();
        // bitty#2859: opt-in idle-RSS attribution. Off by default; when armed
        // this is one `Instant` compare, and the report itself only runs on a
        // due interval, after the tick committed.
        self.maybe_write_memory_report();
        // Issue #3122: while `DECSET 2026` synchronized output holds the frame
        // (`stats.is_none() && synchronized_update_active()`), skip publishing
        // intermediate half-written grid/scrollback snapshots (`/proc/<pid>/cwd`
        // reads + zone scans) and transcript samples until the atomic batch
        // either completes or commits at its timeout. IME/cursor and plugin
        // event delivery below still run, so a deferred tick never strands a
        // queued `process.exited` or config reload.
        let hold_snapshot = stats.is_none() && self.runtime.borrow().synchronized_update_active();
        if !hold_snapshot {
            self.watchdog_phase(Phase::SnapshotPublish);
            // CTX-0481 (#762): after the tick commits, publish the live plugin
            // snapshot so plugins observe the committed generation instead of a
            // frozen generation-1 view. Monotonic: a regression is refused by
            // the source itself.
            if let Some(snapshot) = self.live_snapshot.as_ref() {
                snapshot.publish(&self.runtime.borrow());
            }
            self.watchdog_phase(Phase::HistoryCapture);
            // CTX-1352: sample newly completed scrollback lines into the bounded,
            // already-redacted transcript ring. Sampling is idempotent per line id
            // and opt-in gated inside the provider.
            if let Some(history) = self.live_history.as_ref() {
                crate::plugin_runtime::capture_history(&self.runtime.borrow(), history);
            }
            // bitty#1768: refresh the accessibility projection from the frame
            // this tick just committed. Default off: `is_active()` is one
            // boolean check, and a disabled session builds no snapshot, owns no
            // adapter, and runs no ingest. When active this is the single
            // production call site of `A11ySnapshotBridge::refresh`, ordered
            // with the other post-commit publications and inside the same
            // `!hold_snapshot` gate so a synchronized update never exposes a
            // half-written grid.
            if self.a11y.is_active() {
                let snapshot = self.runtime.borrow().snapshot();
                if let Err(err) = self.a11y.refresh(&snapshot) {
                    self.report_a11y_refresh_failure(&err);
                }
            }
        }
        self.watchdog_phase(Phase::CursorSync);
        // CTX-0367: the presented frame refreshed the focused caret; forward
        // it to the platform so the OS IME preedit/candidate window tracks
        // the terminal cursor (DPI-correct physical pixels, change-gated).
        self.sync_ime_cursor_area();
        // Issues #1759/#1762: hover-vs-`OSC 22` precedence syncs on every tick
        // (change-gated), so hover `Pointer` wins, else PTY-driven sets, focus
        // moves, pane exits, and RIS resets all converge on the OS pointer
        // without extra plumbing.
        self.sync_cursor_icon();
        // CTX-1942 (bitty#3331): change-gated native titlebar color sync so
        // dynamic OSC 10/11 overrides, resets, and reload rollbacks also
        // converge across all open windows with zero steady-frame churn.
        self.sync_window_titlebar_colors();
        if let Some(present) = stats {
            self.note_presented(&present);
        }
        // bitty#1765 (slice 2): a secondary window whose surface refused this
        // frame was released by the runtime; report it once, here, where the
        // app already accounts the presented frame.
        self.report_window_surface_drops();
        self.watchdog_phase(Phase::RuntimeEvents);
        // CTX-0892: deliver coalesced runtime events to plugin VMs last, after
        // present, IME sync, and the PTY reply flush, so a slow Lua handler
        // never delays terminal replies or the frame. Re-sync chrome bands
        // immediately afterward so `ui.update` / mount / RC-1 recovery changes
        // emitted during event delivery schedule a frame instead of sitting
        // unseen until an unrelated tick.
        self.deliver_runtime_events();
        if self.update_chrome_bands() && self.runtime.borrow().is_surface_visible() {
            if let Some(win) = self.window.handle.as_ref() {
                win.request_redraw();
            }
        }
        stats
    }

    /// Accounts one presented frame: counters, the opt-in startup marker, the
    /// `bitty tick` line, and the bounded reply flush.
    ///
    /// Split out of [`Self::drive_tick`] (CTX-1788, PR #3109 round-2 F3) so
    /// the two present sources share one consumer: the tick's own frame and a
    /// frame committed by an off-tick presenter-ack drain, which
    /// [`bitty_runtime::Runtime::tick`] now reports on the next tick instead
    /// of dropping. Callers pass at most one stats value per tick, so
    /// `presented_frames` stays a count of presented frames rather than of
    /// present reports.
    pub(crate) fn note_presented(&mut self, present: &bitty_runtime::PresentStats) {
        self.presented_frames += 1;
        self.watchdog_presented();
        // CTX-0592: emit the real-window first-frame marker exactly once
        // when the opt-in perf harness asked for it. The harness starts
        // its timer before spawning this process and reads the elapsed
        // time to this line as PB-1 launch-to-first-frame. Gated on the
        // env flag so normal sessions and CI emit nothing, and on
        // `!present.headless` so the headless fallback path (no window or
        // no GPU) never fabricates a real-window first frame.
        if self.presented_frames == 1
            && !present.headless
            && std::env::var_os("BITTY_PERF_STARTUP_MARKER").is_some()
        {
            println!("bitty perf: first-frame");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
        if let Some(line) = self.maybe_format_tick(present) {
            eprintln!("{line}");
        }
        if self.runtime.borrow().replies_overflowed() {
            crate::logging::warn(|| {
                String::from("warning: terminal reply queue overflowed (bounded cap)")
            });
        }
        self.watchdog_phase(Phase::ReplyFlush);
        // Bounded reply loop: flush replies generated before this tick (if any) via PtyWriter.
        // When no writer is present (headless), replies stay queued for `take_replies` observation.
        let written = self.runtime.borrow_mut().write_replies();
        if written > 0 && self.tick_logging_enabled() {
            eprintln!("bitty: {written} reply bytes written to PTY master (post-tick)");
        }
        // CTX-0230: same post-tick flush for every pane session, so a
        // split shell's query answers never wait for the next pump.
        // Bounded per pane (reply cap, fail-closed); no-op when quiet.
        // CTX-1929: materialize the ids first so the borrow guard is
        // released before each `write_pane_replies` call re-borrows.
        let mut pane_written = 0usize;
        let pane_ids = self.runtime.borrow().pane_view_ids();
        for id in pane_ids {
            pane_written += self.runtime.borrow_mut().write_pane_replies(id);
        }
        if pane_written > 0 && self.tick_logging_enabled() {
            eprintln!("bitty: {pane_written} pane reply bytes written to PTY masters (post-tick)");
        }
        // bitty#2830 (review): both reply queues just drained. Republish
        // the gauges so an idle park's `pending=replies` names only bytes
        // that are genuinely still held, instead of the pre-flush count.
        self.runtime.borrow().refresh_hang_gauges();
    }

    /// Drains cold-path events and applies the ones the app owns (CTX-0382).
    ///
    /// Bounded: one pass over at most the runtime's cold-queue capacity.
    /// Only `TitleChanged` has an app-side effect; the rest stays plugin
    /// telemetry (already bridged by the runtime).
    pub(crate) fn apply_cold_events(&mut self) {
        // Drain host observations unconditionally so `plugin_host.side_queue()`
        // does not stay saturated and count drops on subsequent pushes.
        let _observations = self.runtime.borrow_mut().drain_plugin_observations();
        let events = self.runtime.borrow_mut().drain_cold_events();
        if events.is_empty() {
            return;
        }
        if self.tick_logging_enabled() {
            eprintln!("bitty cold-queue: drained {} events", events.len());
        }
        for event in events {
            if let bitty_runtime::ColdEvent::TitleChanged(raw) = event {
                self.apply_window_title(&raw);
            }
        }
    }

    /// Delivers runtime state-change events to plugin VMs (CTX-0892).
    ///
    /// Runs once per tick at the end of [`Self::drive_tick`]. Coalesced per kind
    /// (see [`EventTracker::take_changes`]); handler failures are contained
    /// by the plugin runtime and never reach the app. No-op without plugins.
    ///
    /// Issue #1828: covers the remaining devtools-declared observation
    /// kinds. State diffs (`terminal.opened` / `terminal.closed` /
    /// `terminal.cwd-changed` / `terminal.bell` / `selection.changed`) join
    /// the existing `workspace.*` / `terminal.title-changed` /
    /// `focus.changed` diff here; queued edges (`process.exited` from
    /// [`Self::reap_exited_shells`], `config.reloaded` from `drive_tick`)
    /// drain on the same cold path. Every emission runs after present, so a
    /// slow Lua handler never delays terminal replies or the frame. The
    /// declared-kinds precondition is honored inside
    /// `PluginRuntime::deliver_event` (the trace hub records only declared
    /// kinds), so delivery here is unconditional.
    fn deliver_runtime_events(&mut self) {
        // Edge queues always advance, even without a plugin runtime, so a
        // trace started later never observes a stale exit or reload.
        let exits: Vec<PendingExit> = self.pending_exits.drain(..).collect();
        let config = self.pending_config.take();
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        plugin_runtime.set_window_focused(self.runtime.borrow().is_window_focused());
        // CTX-0889: one bounded summary pass serves both the live workspace
        // source and the event diff.
        let workspaces = self.runtime.borrow().workspace_summaries();
        if let Some(live) = self.live_workspaces.as_ref() {
            live.publish(&workspaces);
        }
        // Issue #2253: publish the live target/anchor snapshot on the same
        // cold path, so a targeting session started by a handler on this tick
        // sees the geometry this tick presented.
        if let Some(targets) = self.live_targets.as_ref() {
            targets.publish(&self.runtime.borrow().target_anchor_summaries());
        }
        // Issue #2253 review: reconcile the active targeting session against
        // the rows just published, so a panel closed mid-session loses its
        // label and dispatch binding before the next input is handled.
        let _ = plugin_runtime.reconcile_target_session();
        // CTX-1115: publish the pin-target snapshot alongside the workspace
        // source, so handlers running on this tick validate against the
        // state this tick applied.
        if let Some(pin_state) = self.live_pin_state.as_ref() {
            let mut live_leaves = self.runtime.borrow().layout().leaf_ids();
            for id in self.runtime.borrow().floated_views() {
                if !live_leaves.contains(&id) {
                    live_leaves.push(id);
                }
            }
            pin_state.publish(&live_leaves, &self.runtime.borrow().pinned_views());
        }
        // One bounded snapshot pass serves the whole state diff (issue
        // #1828): terminals, per-terminal cwds, the observed-`BEL` counter,
        // and the selection owner/presence. All cold-tick reads, never the
        // PTY hot path.
        let terminals = self.runtime.borrow().live_terminal_ids();
        let cwds = self.runtime.borrow().terminal_cwds();
        let bell_observed = self.runtime.borrow().bell_observed();
        let selection_owner = self.runtime.borrow().selection_owner().map(|view| view.0);
        let has_selection = self.runtime.borrow().has_selection();
        let events = self.event_tracker.take_changes(TrackerSnapshot {
            title: self.runtime.borrow().state().title(),
            window_focused: self.runtime.borrow().is_window_focused(),
            workspaces: &workspaces,
            terminals: &terminals,
            cwds: &cwds,
            bell_observed,
            selection_owner,
            has_selection,
        });
        for (kind, payload) in &events {
            let _delivered = plugin_runtime.deliver_event(kind, payload);
        }
        for exit in &exits {
            let payload = LuaValue::table([
                ("terminal_id", terminal_id_value(exit.terminal_id)),
                ("exit_code", LuaValue::Integer(i64::from(exit.exit_code))),
            ]);
            let _delivered = plugin_runtime.deliver_event("process.exited", &payload);
        }
        if let Some(reload) = config {
            // A config reload legitimately earns an immediate retry: the new
            // generation may not fail the way the old one did. Clear only the
            // throttle window, never the attempt budget, so a reload loop
            // cannot donate unlimited attempts. The single throttled pass at the
            // tail of this function then spends exactly one attempt and re-arms
            // the window (CTX-1855 review HIGH: an unthrottled pass here plus
            // the throttled tail spent two slots on one tick).
            plugin_runtime.clear_wall_recovery_throttle();
            let payload = LuaValue::table([
                ("path", LuaValue::String(reload.path)),
                ("kind", LuaValue::String(reload.kind)),
            ]);
            let _delivered = plugin_runtime.deliver_event("config.reloaded", &payload);
        }
        let _ = plugin_runtime.recover_wall_failed_plugins_throttled(std::time::Instant::now());
    }

    /// Queues one `process.exited` edge (issue #1828).
    ///
    /// Bounded ([`MAX_PENDING_EXITS`], drop-oldest): the `terminal.closed`
    /// diff on the same tick still reports the teardown when an exit code is
    /// dropped. Cold reap path only, never the PTY hot path.
    fn push_pending_exit(&mut self, terminal_id: u64, exit_code: u32) {
        if self.pending_exits.len() >= MAX_PENDING_EXITS {
            self.pending_exits.pop_front();
        }
        self.pending_exits.push_back(PendingExit {
            terminal_id,
            exit_code,
        });
    }

    /// Drains grant-gated plugin notifications into the bounded banner
    /// surface (CTX-1033, issue #1827).
    ///
    /// Runs once per tick from [`Self::drive_tick`], before present, so a
    /// `bitty.notify.show` queued by any plugin command or event handler
    /// (for example `devtools:plugins`) paints on this frame through the
    /// same one-banner-at-a-time surface the terminal notifications use.
    /// Bounded: the plugin queue holds at most
    /// [`NOTIFICATION_QUEUE_CAPACITY`](bitty_runtime::plugin_runtime::NOTIFICATION_QUEUE_CAPACITY)
    /// entries, so one pass touches at most 64 cheap admissions — no VM
    /// calls, no blocking I/O — and never delays tick/present. Overflow is
    /// counted, never silent: admission refusals (rate/queue) land in
    /// [`Runtime::plugin_notifications_dropped`](bitty_runtime::Runtime::plugin_notifications_dropped),
    /// and plugin-side queue drops since the last tick are reported loudly
    /// (one line per tick while the counter grows). No-op without plugins.
    fn drain_plugin_notifications(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let queued = plugin_runtime.drain_notifications();
        let now = std::time::Instant::now();
        let mut refused = 0u64;
        for notice in &queued {
            let title = if notice.title.is_empty() {
                notice.plugin_id.as_str()
            } else {
                notice.title.as_str()
            };
            if !self
                .runtime
                .borrow_mut()
                .admit_plugin_notification(title, &notice.body, now)
            {
                refused = refused.saturating_add(1);
            }
        }
        let queue_dropped = plugin_runtime.notifications_dropped();
        let queue_grew = queue_dropped.saturating_sub(self.last_plugin_queue_dropped);
        self.last_plugin_queue_dropped = queue_dropped;
        if queue_grew > 0 || refused > 0 {
            crate::logging::warn(|| {
                format!(
                    "bitty: plugin notifications dropped (queue overflow +{queue_grew}, \
                     banner refused +{refused}; totals queue={queue_dropped} \
                     banner={})",
                    self.runtime.borrow().plugin_notifications_dropped(),
                )
            });
        }
    }

    /// Surfaces one successful `dispatch_command` result on the bounded
    /// banner surface (CTX-1033, issue #1827).
    ///
    /// Dispatch call sites (band clicks, composer verbs) previously dropped
    /// the `Ok` value, so a command that returned its full text (for
    /// example `devtools:plugins`) showed nothing on a real host. The
    /// result renders through [`lua_result_summary`] (bounded, single line)
    /// under a `plugin:command` title; failures keep their existing loud
    /// diagnostic at the call site and never reach the banner. `pub(crate)`
    /// for the keybinding dispatch arm (CTX-1125), which surfaces like the
    /// band-click and composer-verb call sites.
    ///
    /// Issue #2336: routine command use is in-grid only. The banner paints
    /// on the terminal, but the host never hands the result to the OS;
    /// only an explicit `bitty.notify.show` (drained through
    /// [`Self::drain_plugin_notifications`]) may raise a desktop
    /// notification.
    pub(crate) fn surface_dispatch_result(
        &mut self,
        plugin_id: &str,
        command: &str,
        result: &bitty_runtime::plugin_runtime::LuaValue,
    ) {
        // Presentation commands commonly return a boolean to report whether
        // an action changed state. That acknowledgement is not user-facing
        // content, so do not turn it into a notification banner.
        if matches!(result, LuaValue::Bool(_)) {
            return;
        }
        let summary = lua_result_summary(result);
        let title = format!("{plugin_id}:{command}");
        let now = std::time::Instant::now();
        let _ = self
            .runtime
            .borrow_mut()
            .admit_plugin_banner_notification(&title, &summary, now);
    }

    /// Reads mounted UiBlocks from plugin runtime and updates Runtime chrome
    /// bands (CTX-0911, issue #1570).
    ///
    /// Syncs mounted plugin UI blocks into `Runtime` chrome bands (CTX-0911).
    ///
    /// Called before `Runtime::tick()` and re-checked after
    /// `deliver_runtime_events()` so event-triggered updates schedule a redraw.
    /// Converts `PluginRuntime::ui_blocks()` into plain `ChromeBands` struct
    /// following the LiveSnapshot pattern: bitty-runtime must not depend on
    /// plugin_runtime types directly. Returns `true` when the synced bands
    /// changed relative to `Runtime`'s current `chrome_bands`.
    fn update_chrome_bands(&mut self) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_ref() else {
            return false;
        };
        // CTX-1332 C-D4: project the live mount registry with generation-owned
        // handles so Runtime can capture an origin per painted band. The
        // public `ui_blocks` shape and `ChromeBands::from_mounts` stay
        // unchanged.
        let blocks = plugin_runtime.ui_blocks_with_handles();
        let mounts = blocks
            .iter()
            .map(
                |(id, slot, _node, version, generation, handle)| bitty_runtime::BandMount {
                    plugin_id: id.to_string(),
                    slot: *slot,
                    version: *version,
                    generation: *generation,
                    handle: *handle,
                },
            )
            .collect();
        // CTX-0923: slot routing and stacking live in one place
        // (`bitty_runtime::ui_slot_placement` via `ChromeBands::from_mounts`),
        // the same policy the `ui.mount` gate uses: `bottom` mounts join the
        // bottom band, `tabline`/`terminal` mounts are rejected at mount time
        // with `E_UI_UNAVAILABLE`, and the focusable `overlay` slot (CTX-0941)
        // is hosted by the overlay surface rather than this band renderer.
        let (bands, unplaced) = bitty_runtime::ChromeBands::from_mounts(blocks.into_iter().map(
            |(plugin_id, slot, node, version, _generation, _handle)| {
                (plugin_id.to_string(), slot, node, version)
            },
        ));
        if unplaced > 0
            && !UNPLACED_UI_BLOCK_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            // Unreachable while the mount gate holds; keep it observable but
            // bounded (one diagnostic per process, not one per tick).
            crate::logging::warn(|| {
                format!("bitty: {unplaced} mounted UI block(s) in an unhosted slot were not placed")
            });
        }
        // CTX-1332 C-D4/C-D5: set bands and the live origin projection
        // atomically; this also eagerly cancels queued/armed admissions whose
        // origin is no longer live without clearing the release swallow.
        let changed = self.runtime.borrow().chrome_bands() != &bands;
        self.runtime
            .borrow_mut()
            .set_chrome_bands_with_mounts(bands, mounts);
        changed
    }

    /// Focusable-overlay transient input-capture application wiring (CTX-0943,
    /// W-28 follow-up; lifecycle/timeout/release per the accepted W-01
    /// `overlay-input-capture-contract.md`).
    ///
    /// The mechanism (`push_overlay_input`, `expire_overlay_captures`,
    /// `revoke_overlay_capture` on `PluginRuntime`) landed in CTX-0941; this
    /// is the application side only: no new Lua namespace, no new capability
    /// identifier, no Event-Bus exposure, safe-mode behavior unchanged. Every
    /// helper is a no-op without a plugin runtime or an active capture, so
    /// frames and input without a capture are byte-identical to before.
    pub(crate) fn overlay_capture_active(&self) -> bool {
        self.plugin_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.overlay_capture().borrow().is_active())
    }

    /// Enqueue one captured input event for the active overlay capture.
    ///
    /// Core input-path entry: appends to the bounded queue, never invokes
    /// plugin code (`P0-AC-015`). Returns `false` with no capture active, so
    /// the caller falls through to normal routing.
    pub(crate) fn push_overlay_input(&mut self, kind: &str, text: &str) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        plugin_runtime.push_overlay_input(kind, text)
    }

    /// Enqueue one captured `key` event with its chord identity (issue #2098).
    ///
    /// The flat key event carries only produced text, so a `ctrl+enter` submit
    /// reaches the queue identically to a bare `enter`; `chord` (the shared
    /// keymap spelling plus modifier bits from
    /// [`crate::chrome_keys::overlay_key_chord`] over the live modifier mirror)
    /// is the channel that keeps the default chord reachable for the capture
    /// owner. `None` queues an unmodified key. Returns `false` with no capture
    /// active.
    pub(crate) fn push_overlay_key(&mut self, text: &str, chord: Option<OverlayKeyChord>) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        plugin_runtime.push_overlay_key(text, chord)
    }

    /// Enqueue a pointer-motion event with trailing-motion coalescing, so a
    /// mouse wiggle cannot evict queued key/text entries (CodeRabbit PR #1643).
    pub(crate) fn push_overlay_move(&mut self, text: &str) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        plugin_runtime.push_overlay_move(text)
    }

    /// Enqueue a wheel event as the first-class `wheel` kind with
    /// trailing-tick coalescing, so a wheel burst cannot evict queued
    /// key/text entries (CTX-1190, issue #2008).
    pub(crate) fn push_overlay_wheel(&mut self, text: &str) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        plugin_runtime.push_overlay_wheel(text)
    }

    /// Absolute monotonic deadline of the active overlay capture, if any.
    pub(crate) fn overlay_capture_deadline(&self) -> Option<std::time::Instant> {
        self.plugin_runtime
            .as_ref()
            .and_then(|runtime| runtime.overlay_capture_deadline())
    }

    /// Earliest pending plugin timer deadline, if any (CTX-1244).
    ///
    /// Joins the `AboutToWait` wake-min so armed timers fire while idle;
    /// `None` when no timers are armed, so unarmed idle stays on
    /// `set_wait` (zero-submit preserved).
    pub(crate) fn plugin_timer_deadline(&self) -> Option<std::time::Instant> {
        self.plugin_runtime.as_ref().and_then(|runtime| {
            [runtime.timer_deadline(), runtime.wall_recovery_deadline()]
                .into_iter()
                .flatten()
                .min()
        })
    }

    /// Bounded cold-tick wake while a command is parked at the RC-1 wall
    /// budget (bitty #2314, #2833).
    ///
    /// A park must continue on a later `AboutToWait`; under `ControlFlow::Wait`
    /// no further event may arrive, so joining the wake-min makes the next loop
    /// iteration deliver the resume window. The delay backs off exponentially
    /// from 2 ms to 16 ms while the same command stays parked, so a long park
    /// does not wake the loop at a fixed 500 Hz. `None` when nothing is parked,
    /// so idle wakeups are unchanged.
    fn parked_command_deadline(&mut self) -> Option<std::time::Instant> {
        let parked = self
            .plugin_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.parked_command_count() > 0);
        self.parked_command_backoff
            .wake(std::time::Instant::now(), parked)
    }

    /// Fire due one-shot plugin timers (CTX-1244).
    ///
    /// Cold-tick pump only (called from `drive_tick` before present, never
    /// on the input hot path). Returns the number of callbacks that ran.
    /// No-op without a plugin runtime or due timers.
    fn pump_plugin_timers(&mut self) -> usize {
        #[cfg(test)]
        let test_now = self.test_now;
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return 0;
        };
        plugin_runtime.set_window_focused(self.runtime.borrow().is_window_focused());
        #[cfg(test)]
        if let Some(now) = test_now {
            let fired = plugin_runtime.pump_due_timers_at(now);
            let _ = plugin_runtime.recover_wall_failed_plugins();
            return fired;
        }
        let fired = plugin_runtime.pump_due_timers();
        let _ = plugin_runtime.recover_wall_failed_plugins_throttled(std::time::Instant::now());
        fired
    }

    /// Deliver the runtime's queued `panel.content.*` observations to their
    /// subscribers (bitty#2388 D8, CTX-1929).
    ///
    /// Thin app-side twin of the timer pump above: the runtime already
    /// recorded the bounded observations (a release with its reason, a
    /// level-triggered input-availability nudge), and
    /// [`PluginRuntime::pump_panel_content_events`] names the closed kind and
    /// fans the payload out to every active subscriber. Called from
    /// [`Self::drive_tick`] on the cold path only — never the input path —
    /// and a handler can only observe what already happened. No plugin
    /// runtime or no backend answers `0`; the verb keeps failing closed
    /// with `E_UI_UNAVAILABLE` without one.
    fn pump_panel_content_events(&mut self) -> usize {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return 0;
        };
        plugin_runtime.pump_panel_content_events()
    }

    /// Revoke the active overlay capture unconditionally (user focus-switch
    /// or cancel path). Idempotent no-op `false` with no active capture.
    /// Records the `focus_switched` reason for the owner's next poll.
    pub(crate) fn revoke_overlay_capture(&mut self) -> bool {
        self.revoke_overlay_capture_with_reason(
            bitty_runtime::plugin_runtime::FOCUS_SWITCHED_RELEASE_REASON,
        )
    }
    /// Revoke the active overlay capture with an explicit terminal reason
    /// (accepted W-01 vocabulary). The `cancelled` disposition is used for
    /// user cancel (bare `Esc`); focus moves use the default above.
    pub(crate) fn revoke_overlay_capture_with_reason(&mut self, reason: &str) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        plugin_runtime.revoke_overlay_capture_with_reason(reason)
    }

    /// Whether a presentation-only overlay is currently shown (CTX-1431).
    ///
    /// True while the live session has a retained `overlay` slot block; the
    /// surface is paint-only and never claims input capture.
    pub(crate) fn presentation_overlay_active(&self) -> bool {
        self.plugin_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.presentation_overlay().borrow().is_active())
    }

    /// Dismiss the presentation-only overlay because Core routed `Esc`
    /// (CTX-1431, `bitty` #2406).
    ///
    /// Hides the surface without consuming the press and queues exactly one
    /// `overlay.dismissed` observation for the cold tick. The caller keeps
    /// routing the same press, so a confirmation gate (paste, workspace
    /// close, view/window close) still owns its consume and both drop
    /// together; with no gate the `Esc` reaches the focused PTY. Never called
    /// while a focusable capture session is active: that session owns `Esc`
    /// until it ends.
    pub(crate) fn dismiss_presentation_overlay(&mut self) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        let dismissed = plugin_runtime.dismiss_presentation_overlay();
        if dismissed {
            // Clear before present so a dismissal outside the tick cadence
            // never paints one extra stale frame.
            self.runtime.borrow_mut().set_presentation_overlay(None);
        }
        dismissed
    }

    /// Deliver pending `overlay.released` bus observations (CTX-0941).
    ///
    /// Called on the application tick after expiry handling: each ended
    /// session is observable without polling through one observation-only
    /// event with payload `{ owner, reason }`. Delivery runs on the cold
    /// tick path, never on the input hot path. No-op without a plugin
    /// runtime or with no ended sessions.
    fn deliver_overlay_released(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let ended = plugin_runtime.drain_overlay_released();
        for event in ended {
            let payload = LuaValue::table([
                ("owner", LuaValue::String(event.owner)),
                ("reason", LuaValue::String(event.reason)),
            ]);
            plugin_runtime.deliver_event("overlay.released", &payload);
        }
    }

    /// Deliver queued presentation-overlay dismissal observations
    /// (CTX-1431, `bitty` #2406).
    ///
    /// Called on the application tick immediately after
    /// [`Self::deliver_overlay_released`]: an `Esc` that dismissed a
    /// presentation-only overlay already routed onward (the press is never
    /// consumed for the overlay), and this cold-path delivery reports exactly
    /// one `overlay.dismissed` event with `{ owner, handle, reason }`. No VM
    /// runs on the input path. No-op without a plugin runtime or with no
    /// queued dismissals.
    fn deliver_overlay_dismissed(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let dismissed = plugin_runtime.drain_overlay_dismissed();
        for event in dismissed {
            let payload = LuaValue::table([
                ("owner", LuaValue::String(event.owner)),
                ("handle", LuaValue::Integer(event.handle)),
                ("reason", LuaValue::String(event.reason)),
            ]);
            plugin_runtime.deliver_event("overlay.dismissed", &payload);
        }
    }

    /// Deliver the `overlay.input.available` pump nudge (CTX-1170, #1972).    ///
    /// Called on the application tick right after
    /// [`Self::deliver_overlay_released`]: when a live capture owner has
    /// undrained queued input, one observation-only event with payload
    /// `{ owner, queued }` tells the owner to drain through
    /// `ui.overlay.poll` and repaint. Level-triggered and bounded: at most
    /// one event per tick no matter how deep the queue is, on the cold tick
    /// path only — never on the input hot path (`P0-AC-015`). The snapshot
    /// borrow is released before delivery, so an owner handler that
    /// re-enters through `poll` cannot alias it. No-op without a plugin
    /// runtime, with no live owner, or with an empty queue.
    fn deliver_overlay_input_available(&mut self) {
        let pending = self
            .plugin_runtime
            .as_ref()
            .and_then(|runtime| runtime.overlay_capture().borrow().input_available());
        let Some((owner, queued)) = pending else {
            return;
        };
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let payload = LuaValue::table([
            ("owner", LuaValue::String(owner)),
            (
                "queued",
                LuaValue::Integer(i64::try_from(queued).unwrap_or(i64::MAX)),
            ),
        ]);
        plugin_runtime.deliver_event("overlay.input.available", &payload);
    }

    /// Enforce the 30s transient timeout (contract idle timeout). No-op
    /// without a plugin runtime or with no expired capture.
    fn expire_overlay_captures(&mut self) -> bool {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return false;
        };
        plugin_runtime.expire_overlay_captures()
    }

    /// Whether a chrome action moves focus (CTX-0943).
    ///
    /// Pane/view/workspace focus moves end the transient capture per the
    /// contract focus-switch release (`focus_switched`); layout mutations
    /// (splits, closes, zoom, search, composer, palette) stay swallowed
    /// while the modal holds so no state mutates behind it. A broader
    /// taxonomy (panel focus, overlay-to-overlay) stays parked with its
    /// owner; this predicate covers the user focus chords that exist today.
    pub(crate) fn is_overlay_focus_switch(action: bitty_config::ChromeAction) -> bool {
        use bitty_config::ChromeAction as A;
        matches!(
            action,
            A::GotoSplit(_)
                | A::FocusNext
                | A::FocusPrev
                | A::FocusId(_)
                | A::WorkspacePrev
                | A::WorkspaceNext
                | A::WorkspaceLast
                | A::WorkspaceNextOccupied
                | A::WorkspacePrevOccupied
                | A::WorkspaceFocus(_)
                | A::WorkspaceMove(_)
                | A::ScratchpadToggle(_)
                | A::ScratchpadMove(_)
                | A::ScratchpadToTiled(_)
        )
    }

    /// Sync the Core-hosted overlay surfaces to their owners (CTX-0943).
    ///
    /// Reads the retained `overlay`-slot blocks, keeps the single global
    /// capture owner's first block in discovery order as the modal surface
    /// (one session per plugin; the acquire gate already required the handle
    /// to be such a block), and clears the surface otherwise — capture end
    /// removes the surface per the contract. CTX-1431 adds the independent
    /// presentation-only session: its owner's retained block is painted
    /// below the modal (if any) and disappears when the session ends or the
    /// generation unloads. The [`Runtime`] setters
    /// only mark redraw on actual change, so overlay-less ticks stay idle.
    fn update_plugin_overlay(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_ref() else {
            if self.runtime.borrow().plugin_overlay().is_some() {
                self.runtime.borrow_mut().set_plugin_overlay(None);
            }
            if self.runtime.borrow().presentation_overlay().is_some() {
                self.runtime.borrow_mut().set_presentation_overlay(None);
            }
            return;
        };
        // Issue #2849 focus-follow: bind the presentation surface to the
        // focused view, re-bind on a focus switch, and drop it with one
        // `view-closed` observation when the view it was drawn over closes.
        // Cold tick path only: no plugin runs here, and the observation is
        // queued for `deliver_overlay_dismissed`.
        let focused = self.runtime.borrow().focused_view();
        plugin_runtime
            .observe_presentation_focus(focused, |view| self.runtime.borrow().is_live_view(view));
        // CTX-1431 (`bitty` #2406): the presentation-only session is
        // independent of the capture/tooltip surface. Resolve it from the
        // live mount registry so a `ui.update` refreshes the panel contents
        // here; the capture modal, when it also exists, still paints above
        // it. The session check is O(1) and no block is copied without a
        // live session.
        let presentation = plugin_runtime.presentation_overlay_block().map(
            |(id, slot, root, version, _handle)| bitty_runtime::BandContent {
                plugin_id: id.to_string(),
                slot,
                root,
                version,
            },
        );
        self.runtime
            .borrow_mut()
            .set_presentation_overlay(presentation);
        let capture_owner = plugin_runtime
            .overlay_capture()
            .borrow()
            .owner_plugin()
            .map(str::to_string);
        let hover_region = self.runtime.borrow().hovered_band_region();
        // Issue #2411: with no capture owner, the plugin that owns the live
        // hovered band region may present its `overlay`-slot block as a
        // non-modal tooltip. It paints only: no capture, no input routing,
        // no modal state, and the surface disappears as soon as the hover
        // leaves the region.
        let (owner, tooltip) = match (capture_owner, hover_region.as_ref()) {
            (Some(owner), _) => (Some(owner), false),
            (None, Some(region)) => (Some(region.plugin_id.clone()), true),
            (None, None) => (None, false),
        };
        let Some(owner) = owner else {
            if self.runtime.borrow().plugin_overlay().is_some() {
                self.runtime.borrow_mut().set_plugin_overlay(None);
            }
            return;
        };
        let surface = plugin_runtime
            .ui_blocks()
            .into_iter()
            .filter(|(id, slot, _, _)| {
                id.as_str() == owner
                    && bitty_runtime::ui_slot_placement(*slot)
                        == bitty_runtime::UiSlotPlacement::Overlay
            })
            .map(|(id, slot, node, version)| bitty_runtime::BandContent {
                plugin_id: id.to_string(),
                slot,
                root: node,
                version,
            })
            .next();
        // Issue #2411: a tooltip anchors to the live hovered band region when
        // the surface belongs to the same plugin that owns that band; every
        // other overlay keeps the centered modal placement. The anchor names
        // the region Core is painting, so a reflow re-resolves the row.
        let anchor = if tooltip {
            surface.as_ref().and_then(|surface| {
                hover_region
                    .as_ref()
                    .filter(|region| region.plugin_id == surface.plugin_id)
                    .map(bitty_runtime::BandOverlayAnchor::from_region)
            })
        } else {
            None
        };
        self.runtime.borrow_mut().set_plugin_overlay(surface);
        self.runtime.borrow_mut().set_plugin_overlay_anchor(anchor);
    }

    /// Sync the plugin targeting session's present-time annotation batch
    /// (issue #2253).
    ///
    /// Called once per tick after [`Self::update_plugin_overlay`] and before
    /// present. `Runtime::set_target_annotations` is change-gated, so an
    /// unchanged session stays idle. No-op without a plugin runtime; a
    /// plugin-less run clears any stale layer.
    fn update_target_annotations(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_ref() else {
            if self.runtime.borrow().target_annotations().is_some() {
                self.runtime.borrow_mut().set_target_annotations(None);
            }
            return;
        };
        self.runtime
            .borrow_mut()
            .set_target_annotations(plugin_runtime.target_annotations());
    }

    /// Dispatches one Core-routed plugin band click (CTX-0946 C1).
    ///
    /// The click carries the band owner's declared command verb plus its
    /// declared args as one named table (`run({id = 3})`) and the origin
    /// captured when the gesture was armed. Production callers only reach the
    /// origin-validated path; a request without an origin is legacy/test-only
    /// and is refused outside unit tests, so it can never mint an executable
    /// action (CTX-1332 C-D4).
    #[cfg(test)]
    pub(crate) fn dispatch_band_click(&mut self, click: bitty_runtime::BandClickRequest) -> bool {
        let Some(origin) = click.origin.clone() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band click '{}:{}' dropped (no presented origin)",
                    click.plugin_id, click.command
                )
            });
            return self.dispatch_band_click_legacy(click);
        };
        self.dispatch_band_click_with_origin(click, &origin)
    }

    /// Dispatches one origin-validated band click through the Active-only UI
    /// entry (CTX-1332 C-D5/C-D6).
    fn dispatch_band_click_with_origin(
        &mut self,
        click: bitty_runtime::BandClickRequest,
        origin: &bitty_runtime::BandOrigin,
    ) -> bool {
        let id = match bitty_plugin_host::manifest::PluginId::new(&click.plugin_id) {
            Ok(id) => id,
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band click from '{}' dropped (invalid plugin id: {error})",
                        click.plugin_id
                    )
                });
                return false;
            }
        };
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band click '{}:{}' dropped (plugin runtime is gone)",
                    click.plugin_id, click.command
                )
            });
            return false;
        };
        let args =
            bitty_runtime::band_click_args_table(&click.args, click.region.as_ref(), click.button);
        // Issue #2248: one cold-phase info line per dispatched band gesture
        // so headed evidence and operator traces name the resolved item and
        // button. User-paced, never a hot loop; the region id is declared
        // presentation metadata, never pointer coordinates.
        crate::logging::info(|| {
            format!(
                "bitty: band click '{}:{}' region={} button={}",
                click.plugin_id,
                click.command,
                click
                    .region
                    .as_ref()
                    .map_or("<none>", |region| region.id.as_str()),
                click.button.as_str()
            )
        });
        let outcome = plugin_runtime.dispatch_ui_command(&id, &click.command, &[args], origin);
        match outcome {
            Ok(result) => {
                self.surface_dispatch_result(&click.plugin_id, &click.command, &result);
            }
            // bitty #2314: parked work is accepted; the cold pump resumes it
            // and surfaces the result exactly once.
            Err(error) if error.is_parked() => {}
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band click '{}:{}' refused ({error})",
                        click.plugin_id, click.command
                    )
                });
            }
        }
        true
    }

    /// Legacy unfenced click dispatch for unit fixtures that predate the
    /// presentation fence (CTX-1327 result-surfacing coverage). Never built
    /// into production: `dispatch_band_click` reaches it only under
    /// `cfg(test)`.
    #[cfg(test)]
    fn dispatch_band_click_legacy(&mut self, click: bitty_runtime::BandClickRequest) -> bool {
        let id = match bitty_plugin_host::manifest::PluginId::new(&click.plugin_id) {
            Ok(id) => id,
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band click from '{}' dropped (invalid plugin id: {error})",
                        click.plugin_id
                    )
                });
                return false;
            }
        };
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band click '{}:{}' dropped (plugin runtime is gone)",
                    click.plugin_id, click.command
                )
            });
            return false;
        };
        let args =
            bitty_runtime::band_click_args_table(&click.args, click.region.as_ref(), click.button);
        let outcome = plugin_runtime.dispatch_command(&id, &click.command, &[args]);
        match outcome {
            Ok(result) => {
                self.surface_dispatch_result(&click.plugin_id, &click.command, &result);
            }
            Err(error) if error.is_parked() => {}
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band click '{}:{}' refused ({error})",
                        click.plugin_id, click.command
                    )
                });
            }
        }
        true
    }

    /// Dispatches one Core-routed band hover transition (issue #2411).
    ///
    /// Hover is presentation-only: it carries the stable region id plus an
    /// `enter`/`leave` phase, never pointer coordinates, and it neither takes
    /// the overlay capture nor sets `modal_active`. An `enter` uses the same
    /// presented-frame origin fence as clicks
    /// (`bitty_runtime::PluginRuntime::dispatch_ui_command`), so a band that
    /// was replaced, moved, or reflowed after the transition was queued is
    /// refused instead of retargeted. A `leave` is deliberately unfenced: it
    /// only hides/cleans up, so the plugin still hears about the transition
    /// after a band version bump or removal. Registration, capability, and
    /// args-schema gates are unchanged.
    ///
    /// Results are not surfaced as banners: hover is high-frequency
    /// presentation, and the plugin's tooltip goes through the overlay
    /// surface instead.
    fn dispatch_band_hover(
        &mut self,
        hover: bitty_runtime::BandHoverRequest,
        origin: Option<&bitty_runtime::BandOrigin>,
    ) -> bool {
        let id = match bitty_plugin_host::manifest::PluginId::new(&hover.plugin_id) {
            Ok(id) => id,
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band hover from '{}' dropped (invalid plugin id: {error})",
                        hover.plugin_id
                    )
                });
                return false;
            }
        };
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band hover '{}:{}' dropped (plugin runtime is gone)",
                    hover.plugin_id, hover.command
                )
            });
            return false;
        };
        let args = bitty_runtime::band_hover_args_table(&hover.args, &hover.region, hover.phase);
        let outcome = match origin {
            // `enter` keeps the presented-frame fence (same as clicks and
            // scrolls): a replaced, moved, or reflowed band is refused.
            Some(origin) => {
                plugin_runtime.dispatch_ui_command(&id, &hover.command, &[args], origin)
            }
            // `leave` is cleanup only; it must arrive even when the band that
            // produced the enter is gone (issue #2411 review B1).
            None => plugin_runtime.dispatch_command(&id, &hover.command, &[args]),
        };
        let delivered = match outcome {
            Ok(_) => true,
            Err(error) if error.is_parked() => true,
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band hover '{}:{}' refused ({error})",
                        hover.plugin_id, hover.command
                    )
                });
                if hover.phase == bitty_runtime::BandHoverPhase::Enter {
                    // The plugin never saw the enter, so no leave is owed and
                    // the tooltip must not anchor. Abandoning the state also
                    // prevents a retry every cold phase; the next motion
                    // starts a fresh hover against the live frame.
                    self.runtime.borrow_mut().abandon_band_hover();
                }
                false
            }
        };
        if delivered && hover.phase == bitty_runtime::BandHoverPhase::Enter {
            // Stops revalidation from re-firing on later content updates and
            // lets the overlay host anchor the tooltip for this item.
            self.runtime.borrow_mut().confirm_band_hover(&hover.region);
        }
        delivered
    }

    /// Dispatches one Core-routed plugin band scroll (CTX-1190, issue #2008).
    ///
    /// The scroll carries the band owner's declared command verb plus its
    /// declared args merged with the host-computed `delta` step as one named
    /// table (`run({id = 3, delta = 1})`; see
    /// [`bitty_runtime::band_scroll_args_table`]). A request without a
    /// presented origin is legacy/test-only and refused outside unit tests
    /// (CTX-1332 C-D4).
    #[cfg(test)]
    pub(crate) fn dispatch_band_scroll(
        &mut self,
        scroll: bitty_runtime::BandScrollRequest,
    ) -> bool {
        let Some(origin) = scroll.origin.clone() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band scroll '{}:{}' dropped (no presented origin)",
                    scroll.plugin_id, scroll.command
                )
            });
            return self.dispatch_band_scroll_legacy(scroll);
        };
        self.dispatch_band_scroll_with_origin(scroll, &origin)
    }

    /// Dispatches one origin-validated band scroll through the Active-only UI
    /// entry (CTX-1332 C-D5/C-D6).
    fn dispatch_band_scroll_with_origin(
        &mut self,
        scroll: bitty_runtime::BandScrollRequest,
        origin: &bitty_runtime::BandOrigin,
    ) -> bool {
        let id = match bitty_plugin_host::manifest::PluginId::new(&scroll.plugin_id) {
            Ok(id) => id,
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band scroll from '{}' dropped (invalid plugin id: {error})",
                        scroll.plugin_id
                    )
                });
                return false;
            }
        };
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band scroll '{}:{}' dropped (plugin runtime is gone)",
                    scroll.plugin_id, scroll.command
                )
            });
            return false;
        };
        let args = bitty_runtime::band_scroll_args_table(
            &scroll.args,
            scroll.delta,
            scroll.region.as_ref(),
        );
        crate::logging::info(|| {
            format!(
                "bitty: band scroll '{}:{}' region={} delta={}",
                scroll.plugin_id,
                scroll.command,
                scroll
                    .region
                    .as_ref()
                    .map_or("<none>", |region| region.id.as_str()),
                scroll.delta
            )
        });
        let outcome = plugin_runtime.dispatch_ui_command(&id, &scroll.command, &[args], origin);
        match outcome {
            Ok(result) => {
                self.surface_dispatch_result(&scroll.plugin_id, &scroll.command, &result);
            }
            Err(error) if error.is_parked() => {}
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band scroll '{}:{}' refused ({error})",
                        scroll.plugin_id, scroll.command
                    )
                });
            }
        }
        true
    }

    /// Legacy unfenced scroll dispatch for unit fixtures that predate the
    /// presentation fence. Never built into production.
    #[cfg(test)]
    fn dispatch_band_scroll_legacy(&mut self, scroll: bitty_runtime::BandScrollRequest) -> bool {
        let id = match bitty_plugin_host::manifest::PluginId::new(&scroll.plugin_id) {
            Ok(id) => id,
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band scroll from '{}' dropped (invalid plugin id: {error})",
                        scroll.plugin_id
                    )
                });
                return false;
            }
        };
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            crate::logging::warn(|| {
                format!(
                    "bitty: band scroll '{}:{}' dropped (plugin runtime is gone)",
                    scroll.plugin_id, scroll.command
                )
            });
            return false;
        };
        let args = bitty_runtime::band_scroll_args_table(
            &scroll.args,
            scroll.delta,
            scroll.region.as_ref(),
        );
        let outcome = plugin_runtime.dispatch_command(&id, &scroll.command, &[args]);
        match outcome {
            Ok(result) => {
                self.surface_dispatch_result(&scroll.plugin_id, &scroll.command, &result);
            }
            Err(error) if error.is_parked() => {}
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "bitty: band scroll '{}:{}' refused ({error})",
                        scroll.plugin_id, scroll.command
                    )
                });
            }
        }
        true
    }

    /// Queues one input-originated plugin-reaching chrome action for the cold
    /// phase (CTX-1324, P0-AC-015).
    ///
    /// Called only from [`crate::chrome_keys`]'s input intercept. Enforces the
    /// payload bound on `command:<owner:command>` targets and
    /// [`INPUT_COMMAND_QUEUE_CAPACITY`] on the queue; overflow and oversize
    /// targets drop the newest request with one attributed diagnostic and a
    /// counter, never a silent drop. Returns `true` only when this exact
    /// action was queued, so a caller that latches state for the queued work
    /// (issue #3205 scratchpad adoption) arms it on acceptance instead of
    /// comparing the queue tail. The queued action is re-run by
    /// [`Self::pump_cold_commands`], so no authority is captured here.
    pub(crate) fn enqueue_input_command(&mut self, action: bitty_config::ChromeAction) -> bool {
        if let bitty_config::ChromeAction::InvokeCommand(invocation) = &action {
            if invocation.target().len() > bitty_config::keymap::MAX_INVOKE_COMMAND_LEN {
                self.pending_input_commands_dropped =
                    self.pending_input_commands_dropped.saturating_add(1);
                crate::logging::warn(|| {
                    format!(
                        "bitty: input command '{}' dropped (target exceeds {} bytes)",
                        invocation.target(),
                        bitty_config::keymap::MAX_INVOKE_COMMAND_LEN
                    )
                });
                return false;
            }
        }
        if self.pending_input_commands.len() >= INPUT_COMMAND_QUEUE_CAPACITY {
            self.pending_input_commands_dropped =
                self.pending_input_commands_dropped.saturating_add(1);
            crate::logging::warn(|| {
                format!(
                    "bitty: input command '{}' dropped (cold-delivery queue full at {}; total drops={})",
                    action.canonical(),
                    INPUT_COMMAND_QUEUE_CAPACITY,
                    self.pending_input_commands_dropped
                )
            });
            return false;
        }
        self.pending_input_commands.push_back(action);
        true
    }

    /// Resumes commands parked at the RC-1 wall budget on the cold phase
    /// (bitty #2314).
    ///
    /// Results and terminal failures are surfaced exactly once through the
    /// same banner path as an immediate dispatch. Returns the number of
    /// completed parked invocations that reached the surface.
    fn pump_parked_plugin_commands(&mut self) -> usize {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return 0;
        };
        let completions = plugin_runtime.pump_parked_commands();
        let completed = completions.len();
        for completion in completions {
            match completion.outcome {
                Ok(result) => {
                    self.surface_dispatch_result(
                        completion.plugin.as_str(),
                        &completion.command,
                        &result,
                    );
                }
                Err(error) => {
                    crate::logging::warn(|| {
                        format!(
                            "bitty: parked command '{}:{}' refused ({error})",
                            completion.plugin.as_str(),
                            completion.command
                        )
                    });
                }
            }
        }
        completed
    }

    /// Runs the exclusive cold delivery phase (CTX-1332, C-D1/C-D4/C-D5).
    ///
    /// Called exactly once per `AboutToWait` pass, and only from that arm —
    /// BEFORE [`Self::drive_tick`], so a command admitted against the frame
    /// the user just saw is dispatched before plugin timers can bump the band
    /// tree version (bitty#3108). The present, IME sync, reply flush, and
    /// runtime events that `drive_tick` commits are observed by the *next*
    /// pass's pump, which is the same bound the pre-tick pump gives every
    /// other cold source (CTX-1788 removed a second, post-`drive_tick` call
    /// that re-entered the owning VM twice per tick for no extra admission
    /// window). Never from redraw, PTY-readable, resize/DPI, headless
    /// `Resumed`, appearance, input, timers, overlays, runtime events, config
    /// watcher, or global IPC. Input only enqueues; the owning VM is entered
    /// here, on the cold phase.
    ///
    /// Selection is bounded by [`bitty_runtime::COLD_ADMISSION_SELECTION_MAX`]
    /// (the literal 16 = 8 + 8 from the existing band queue caps), enforced
    /// over the combined click/scroll/invalid-retry work; the unselected tail
    /// stays queued. Each selected request is re-validated against the live
    /// presented origin before the VM borrow. Static keybinding command
    /// invocations queued by the input intercept (CTX-1324) drain on the same
    /// phase, bounded by [`INPUT_COMMAND_QUEUE_CAPACITY`]. Commands parked at
    /// the RC-1 wall budget are resumed once per cold tick (bitty #2314);
    /// still-parked work counts as an attempt, while a completed resume counts
    /// as one delivered result. Returns attempts plus completed resumed parks.
    pub(crate) fn pump_cold_commands(&mut self) -> usize {
        if let Some(plugin_runtime) = self.plugin_runtime.as_ref() {
            plugin_runtime.set_window_focused(self.runtime.borrow().is_window_focused());
        }
        // Issue #2407 (review B3): surface plugin-suggestion chord
        // collisions once, on the cold path, before other plugin work.
        self.log_keymap_suggestion_conflicts();
        // bitty #2314: resume commands parked by the previous cold tick
        // before admitting new work. A resume advances at most one RC-1 wall
        // window per plugin; a command that still needs work stays parked for
        // the next tick. New parks created below wait until the next tick.
        let mut attempted = self.pump_parked_plugin_commands();
        // Issue #2411: hover transitions drain on the same cold phase, ahead
        // of clicks (the pointer entered before it pressed). The queue is
        // capped by `BAND_HOVER_QUEUE_MAX`, so this loop is bounded per tick.
        // Issue #2411: a focusable overlay capture owns the cold phase; hover
        // transitions stay queued (bounded) instead of entering a plugin VM
        // under a modal, and dispatch when the capture ends. Core never paints
        // a hover tooltip while capture holds.
        if !self.overlay_capture_active() {
            // Issue #2411: re-derive a deferred/stale hover first, so an item
            // whose band was newer than the last presented frame enters as
            // soon as that frame is published (no extra pointer motion).
            self.runtime.borrow_mut().revalidate_band_hover();
            // CTX-1929: materialize the drained batch before the loop so the
            // guard is released before the body dispatches `&mut self` work.
            let band_hovers = self.runtime.borrow_mut().drain_band_hovers();
            for hover in band_hovers {
                if hover.phase == bitty_runtime::BandHoverPhase::Enter {
                    let Some(origin) = hover.origin.clone() else {
                        // Unreachable: the queue defers origin-less enters.
                        crate::logging::warn(|| {
                            format!(
                                "bitty: band hover '{}:{}' dropped (no presented origin)",
                                hover.plugin_id, hover.command
                            )
                        });
                        self.runtime.borrow_mut().abandon_band_hover();
                        continue;
                    };
                    if !self.runtime.borrow().band_origin_is_current(&origin) {
                        crate::logging::warn(|| {
                            format!(
                                "bitty: band hover '{}:{}' dropped (origin is stale)",
                                hover.plugin_id, hover.command
                            )
                        });
                        // Third review: a stale enter must not leave the
                        // hover state silently unannounced (revalidation would
                        // see a current origin and do nothing). Abandon it so
                        // the next motion/revalidation starts a fresh hover.
                        self.runtime.borrow_mut().abandon_band_hover();
                        continue;
                    }
                    if self.dispatch_band_hover(hover, Some(&origin)) {
                        attempted = attempted.saturating_add(1);
                    }
                } else if self.dispatch_band_hover(hover, None) {
                    // `leave` is never origin-fenced: it hides/cleans up and
                    // grants no authority, so a version bump or a removed band
                    // still delivers exactly one leave.
                    attempted = attempted.saturating_add(1);
                }
            }
        }
        let admissions = self
            .runtime
            .borrow_mut()
            .drain_band_admissions(bitty_runtime::COLD_ADMISSION_SELECTION_MAX);
        // Defense-in-depth: every `drive_tick` calls
        // `set_chrome_bands_with_mounts`, which eagerly retains only live
        // origins, so a surviving admission normally passes this check. It
        // remains for any state combination where pending/published diverge;
        // `dispatch_ui_command` then re-queries the live mount registry
        // immediately before the VM borrow.
        for admission in admissions {
            match admission {
                bitty_runtime::BandAdmission::Click(click) => {
                    let Some(origin) = click.origin.clone() else {
                        crate::logging::warn(|| {
                            format!(
                                "bitty: cold click '{}:{}' dropped (no presented origin)",
                                click.plugin_id, click.command
                            )
                        });
                        continue;
                    };
                    if !self.runtime.borrow().band_origin_is_current(&origin) {
                        crate::logging::warn(|| {
                            format!(
                                "bitty: cold click '{}:{}' dropped (origin is stale)",
                                click.plugin_id, click.command
                            )
                        });
                        continue;
                    }
                    if self.dispatch_band_click_with_origin(click, &origin) {
                        attempted = attempted.saturating_add(1);
                    }
                }
                bitty_runtime::BandAdmission::Scroll(scroll) => {
                    let Some(origin) = scroll.origin.clone() else {
                        crate::logging::warn(|| {
                            format!(
                                "bitty: cold scroll '{}:{}' dropped (no presented origin)",
                                scroll.plugin_id, scroll.command
                            )
                        });
                        continue;
                    };
                    if !self.runtime.borrow().band_origin_is_current(&origin) {
                        crate::logging::warn(|| {
                            format!(
                                "bitty: cold scroll '{}:{}' dropped (origin is stale)",
                                scroll.plugin_id, scroll.command
                            )
                        });
                        continue;
                    }
                    if self.dispatch_band_scroll_with_origin(scroll, &origin) {
                        attempted = attempted.saturating_add(1);
                    }
                }
            }
        }
        // CTX-1324: static keybinding command invocations queued by the input
        // intercept run on the same exclusive cold phase. Re-running the
        // original chrome action (rather than a captured call) re-evaluates
        // the live composer ownership, lifecycle, registration, schema, and
        // host-capability gates immediately before the VM borrow.
        while let Some(action) = self.pending_input_commands.pop_front() {
            if self.apply_chrome_action(action) {
                self.chrome_close_exit_requested = true;
            }
            attempted = attempted.saturating_add(1);
        }
        attempted
    }

    /// Drain and log pending plugin-suggestion chord conflicts (issue #2407
    /// review B3; LUA-OQ-5 conflict diagnostics).
    ///
    /// Publication keeps its deterministic tiebreak (lexicographically first
    /// owner, first registered suggestion) but never hides the loser: the
    /// runtime records one bounded row per colliding chord, and this cold-path
    /// drain logs each row once as a warning. The input path only reads the
    /// directory and never touches this buffer.
    fn log_keymap_suggestion_conflicts(&mut self) {
        let Some(runtime) = self.plugin_runtime.as_ref() else {
            return;
        };
        let directory = runtime.suggested_bindings();
        let (conflicts, dropped) = {
            let mut directory = directory.borrow_mut();
            (directory.drain_conflicts(), directory.conflicts_dropped())
        };
        if conflicts.is_empty() {
            return;
        }
        for conflict in &conflicts {
            crate::logging::warn(|| {
                format!(
                    "bitty: plugin keybinding conflict: {} is claimed by {}; {} is shadowed",
                    conflict.chord.canonical(),
                    conflict.winner,
                    conflict.loser
                )
            });
        }
        if dropped > 0 {
            crate::logging::warn(|| {
                format!(
                    "bitty: plugin keybinding conflicts: {dropped} additional row(s) dropped \
                     (bounded diagnostic buffer)"
                )
            });
        }
    }

    /// Empty args value for argument-free host-mediated invocations
    /// (CTX-1035).
    ///
    /// The empty table validates as the empty object `{}` against an object
    /// args schema (see the runtime's args-document canonicalization), so
    /// keybindings — which carry no arguments — invoke empty-args commands
    /// such as `bitty-featured.devtools:plugins` directly.
    pub(crate) fn empty_command_args() -> LuaValue {
        LuaValue::Table(Vec::new())
    }

    /// Materialize a binding's args payload for one invocation (issue #2965).
    ///
    /// `args_json` is the raw document a `command:<owner:command> -- '<json>'`
    /// binding carries; `bitty-config` validated it structurally at parse time
    /// ([`bitty_config::validate_json_args_blob`]), so this conversion is the
    /// only place it becomes a typed Lua value. `None` keeps the pre-args
    /// behavior: the empty object `{}`, which every argument-free command's
    /// schema accepts.
    ///
    /// # Errors
    ///
    /// Fails closed with a diagnostic instead of dispatching a partially
    /// understood document: an unparsable blob (only reachable from a
    /// hand-built `ChromeAction`, since configuration rejects one at parse) or
    /// a document the runtime's JSON parser refuses. No plugin code runs.
    pub(crate) fn command_args(args_json: Option<&str>) -> Result<LuaValue, String> {
        let Some(args_json) = args_json else {
            return Ok(Self::empty_command_args());
        };
        bitty_runtime::plugin_runtime::store::parse_json(args_json)
            .map_err(|reason| format!("invalid command args JSON ({reason})"))
    }

    /// Invoke one registered plugin command by qualified name
    /// (`owner:command`, CTX-1035 #1829).
    ///
    /// The generic host-mediated invocation path behind palette selection
    /// and the keybinding `command:<qualified>` action: parses the
    /// qualified name and routes it through the plugin runtime's
    /// deny-by-default dispatch (undeclared and foreign-qualified names
    /// refused, args validated against the callee schema, failures
    /// contained with codes). Fail-closed with a diagnostic string when
    /// the runtime is gone or the invocation is refused; terminal state is
    /// untouched either way.
    pub(crate) fn invoke_plugin_command(
        &mut self,
        qualified: &str,
        args: &LuaValue,
    ) -> Result<LuaValue, String> {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return Err(String::from("plugin runtime is gone"));
        };
        match plugin_runtime.invoke_command(qualified, args) {
            Ok(value) => Ok(value),
            // bitty #2314: parked work is accepted, not refused. The cold pump
            // resumes it and surfaces the eventual result; the boolean
            // acknowledgement keeps the immediate banner path quiet so an
            // empty nil result cannot surface before the command finishes.
            Err(error) if error.is_parked() => Ok(LuaValue::Bool(false)),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Route post-intercept fall-through input into the capture queue
    /// (CTX-0943). Called by [`Self::handle_event`] after
    /// [`Self::intercept_chrome_key`](crate::chrome_keys::ChromeState)
    /// returns fall-through and before `Runtime::handle_platform_event`.
    ///
    /// Returns `true` when the event was captured (the caller must not route
    /// it further: no PTY bytes, no selection, no mouse capture). Releases,
    /// synthetic, and modifier-only keys keep routing so modifier mirrors
    /// and press-to-release ownership never desync; window focus loss
    /// revokes and still routes so `Runtime` records the unfocused state.
    /// `false` with no capture active (zero behavior change) or for event
    /// kinds without capture semantics. Paste-derived delivery stays parked
    /// to the paste path owner (needs the Core inspection decision).
    pub(crate) fn capture_fallthrough_input(&mut self, kind: &WindowEventKind) -> bool {
        if !self.overlay_capture_active() {
            return false;
        }
        match kind {
            WindowEventKind::KeyboardInput(key) => {
                if key.state != PressState::Pressed
                    || key.is_synthetic
                    || crate::chrome_keys::is_modifier_key(key)
                {
                    return false;
                }
                let text = key.text.clone().unwrap_or_else(|| overlay_key_text(key));
                // Issue #2098: keep the chord channel on the flat key event so
                // a `ctrl+enter` submit is distinguishable from a bare `enter`
                // at the capture owner.
                let chord = crate::chrome_keys::overlay_key_chord(key, &self.chrome.app_mods);
                self.push_overlay_key(&text, chord)
            }
            WindowEventKind::Ime(bitty_platform::ImeEvent::Commit(text)) => {
                self.push_overlay_input("text", text)
            }
            // Preedit is uncommitted composition (presentation only) and
            // Enabled/Disabled carry no input bytes.
            WindowEventKind::Ime(_) => false,
            WindowEventKind::MouseInput(mouse) => {
                // Route releases so press-to-release ownership never desyncs:
                // only button presses enter the capture queue. A captured
                // release would leave Runtime drag/selection state armed with
                // no matching press ever arriving (CodeRabbit PR #1643).
                if mouse.state != PressState::Pressed {
                    return false;
                }
                let text = format!("{:?}:{:?}", mouse.button, mouse.state);
                self.push_overlay_input("pointer", &text)
            }
            WindowEventKind::CursorMoved(pos) => {
                let text = format!("move:{},{}", pos.x, pos.y);
                self.push_overlay_move(&text)
            }
            WindowEventKind::MouseWheel(delta) => {
                let text = format!("wheel:{delta:?}");
                self.push_overlay_wheel(&text)
            }
            WindowEventKind::Focused(false) => {
                self.revoke_overlay_capture();
                false
            }
            _ => false,
        }
    }

    /// Applies queued `bitty.workspace.*` requests (CTX-0889, ADR-0014).
    ///
    /// Bounded by the plugin runtime's request queue capacity. Each request
    /// runs through the exact handler its keybinding uses
    /// ([`Self::apply_chrome_action`]: capacity limit, never-empty last
    /// workspace, zoom restore before a move, kill-confirm arm), so plugin
    /// and keyboard behaviour cannot drift. Fail-closed rules:
    /// - while a capturing modal is up (workspace/view close confirm or a
    ///   panel overlay) every request is dropped, exactly like bound chords;
    /// - a plugin close only ever *arms* the kill confirm for a live
    ///   workspace; confirming stays a user gesture (repeat chord), so a
    ///   plugin can never kill live shells on its own;
    /// - a stable id that no longer exists drops the request.
    pub(crate) fn apply_plugin_workspace_requests(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let requests = plugin_runtime.drain_workspace_requests();
        for queued in requests {
            if self.workspace_requests_blocked() {
                crate::logging::warn(|| {
                    format!(
                        "bitty: plugin '{}' workspace request dropped (confirmation pending)",
                        queued.plugin_id
                    )
                });
                continue;
            }
            if !self.apply_workspace_request(&queued.request) {
                crate::logging::warn(|| {
                    format!(
                        "bitty: plugin '{}' workspace request refused (unknown workspace id)",
                        queued.plugin_id
                    )
                });
            }
        }
    }

    /// Whether a capturing modal blocks workspace mutation (CTX-0889):
    /// the same set that swallows bound chords in `resolve_priority_for`.
    fn workspace_requests_blocked(&self) -> bool {
        self.runtime.borrow().has_pending_ws_close()
            || self.runtime.borrow().has_pending_close_confirm()
            || self.runtime.borrow().overlay_modal_active()
    }

    /// Applies one validated request; `false` when its target id is gone.
    fn apply_workspace_request(&mut self, request: &WorkspaceRequest) -> bool {
        use bitty_config::ChromeAction as A;
        let one_based = |index: usize| u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        match request {
            WorkspaceRequest::FocusId(seq) => {
                let Some(index) = self.runtime.borrow().workspace_index_by_seq(*seq) else {
                    return false;
                };
                let _ = self.apply_chrome_action(A::WorkspaceFocus(one_based(index)));
            }
            WorkspaceRequest::FocusIndex(position) => {
                let _ = self.apply_chrome_action(A::WorkspaceFocus(*position));
            }
            WorkspaceRequest::New => {
                let _ = self.apply_chrome_action(A::WorkspaceNew);
            }
            WorkspaceRequest::Next => {
                let _ = self.apply_chrome_action(A::WorkspaceNext);
            }
            WorkspaceRequest::Close(target) => {
                let index = match target {
                    None => self.runtime.borrow().active_workspace_index(),
                    Some(seq) => {
                        // CTX-1929: hoisted out of the inner match scrutinee
                        // (guard release before the arm returns).
                        let scrutinee = self.runtime.borrow().workspace_index_by_seq(*seq);
                        match scrutinee {
                            Some(index) => index,
                            None => return false,
                        }
                    }
                };
                if index == self.runtime.borrow().active_workspace_index() {
                    let _ = self.apply_chrome_action(A::WorkspaceClose);
                } else {
                    let _ = self.runtime.borrow_mut().workspace_close_request_at(index);
                }
            }
            WorkspaceRequest::Rename { id: seq, name } => {
                let Some(index) = self.runtime.borrow().workspace_index_by_seq(*seq) else {
                    return false;
                };
                // Same Core handler as `bitty ctl workspace rename`.
                let scrutinee = self.runtime.borrow_mut().workspace_rename(index, name);
                if let Err(err) = scrutinee {
                    crate::logging::warn(|| {
                        format!("bitty: plugin workspace rename refused ({err})")
                    });
                }
            }
            WorkspaceRequest::MovePanel(seq) => {
                let Some(index) = self.runtime.borrow().workspace_index_by_seq(*seq) else {
                    return false;
                };
                let _ = self.apply_chrome_action(A::WorkspaceMove(one_based(index)));
            }
        }
        true
    }

    /// Applies queued `bitty.panel.set_pinned` intents (CTX-1115, DEC-0107).
    ///
    /// Bounded by the plugin runtime's pin queue capacity. Each intent runs
    /// through the same `pin_floating`/`unpin_floating` runtime path the
    /// `toggle_pinned` keymap action uses, so plugin and keyboard behaviour
    /// cannot drift. Zoom restores before a mutation lands (same guard as
    /// the keymap arm: skipped only while the backup holds a single leaf,
    /// where a restore would consume the backup behind a refused pin).
    /// Fail-closed rules:
    /// - an already-pinned pin, or an unpin of a live leaf, holds without
    ///   touching state;
    /// - an intent whose target vanished between enqueue and drain drops
    ///   with a warning and state untouched.
    pub(crate) fn apply_plugin_pin_requests(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let requests = plugin_runtime.drain_panel_pin_requests();
        for queued in requests {
            let id = ViewId::new(queued.panel_id);
            if queued.pinned {
                if self.runtime.borrow().pinned_views().contains(&id) {
                    continue;
                }
                if self.runtime.borrow().floated_views().contains(&id)
                    || self
                        .chrome
                        .zoom
                        .borrow()
                        .backup_leaf_count(&self.runtime.borrow())
                        != Some(1)
                {
                    self.restore_zoom();
                }
                let scrutinee = self.runtime.borrow_mut().pin_floating(id);
                if let Err(error) = scrutinee {
                    crate::logging::warn(|| {
                        format!(
                            "bitty: plugin pin request for panel {} refused ({error})",
                            queued.panel_id
                        )
                    });
                }
            } else if self.runtime.borrow().pinned_views().contains(&id) {
                self.restore_zoom();
                let scrutinee = self.runtime.borrow_mut().unpin_floating(id);
                if let Err(error) = scrutinee {
                    crate::logging::warn(|| {
                        format!(
                            "bitty: plugin unpin request for panel {} refused ({error})",
                            queued.panel_id
                        )
                    });
                }
            } else if !self.runtime.borrow().layout().leaf_ids().contains(&id)
                && !self.runtime.borrow().floated_views().contains(&id)
            {
                crate::logging::warn(|| {
                    format!(
                        "bitty: plugin pin request dropped (unknown panel id {})",
                        queued.panel_id
                    )
                });
            }
        }
    }

    /// Applies queued Dwindle layout create/close operations for plugin-created
    /// non-terminal panels (CTX-1859).
    pub(crate) fn apply_plugin_panel_requests(&mut self) {
        let Some(queue) = self.panel_layout_ops.as_ref().map(std::rc::Rc::clone) else {
            return;
        };
        let ops: Vec<crate::plugin_runtime::PluginPanelLayoutOp> = {
            let mut q = queue.borrow_mut();
            if q.is_empty() {
                return;
            }
            std::mem::take(&mut *q)
        };
        for op in ops {
            match op {
                crate::plugin_runtime::PluginPanelLayoutOp::Create {
                    panel_id,
                    generation,
                } => {
                    self.materialize_plugin_panel_leaf(panel_id, generation);
                }
                crate::plugin_runtime::PluginPanelLayoutOp::Close { panel_id, view_id } => {
                    self.close_plugin_panel_leaf(panel_id, view_id);
                }
                crate::plugin_runtime::PluginPanelLayoutOp::ObservePresentation {
                    panel_id,
                    view_id,
                } => {
                    self.record_plugin_panel_presentation(panel_id, view_id);
                }
                crate::plugin_runtime::PluginPanelLayoutOp::RestorePresentation {
                    panel_id,
                    restored,
                } => {
                    self.restore_released_panel_presentation(panel_id, &restored);
                }
            }
        }
    }

    /// Returns a leaf to the presentation mode a released content layer
    /// displaced (bitty#2388, CTX-1902).
    ///
    /// The release itself ran at the generation edge, inside the plugin runtime,
    /// which owns the panel host but no layout — so it carried the typed
    /// `RestoredPanelContent` here rather than dropping it. This is the layer
    /// that owns the leaf, so it applies the record through
    /// `Runtime::restore_released_panel_presentation`, the same restore the token
    /// release runs, guards included: a leaf somebody else moved is left where
    /// it is, and a leaf the edge already closed restores nothing. Runs in the
    /// pre-present drain, so the first frame after the edge already shows the
    /// returned placement.
    fn restore_released_panel_presentation(
        &mut self,
        panel_id: bitty_runtime::registry::PanelId,
        restored: &bitty_runtime::registry::RestoredPanelContent,
    ) {
        if self
            .runtime
            .borrow_mut()
            .restore_released_panel_presentation(restored)
        {
            return;
        }
        // A no-op is ordinary: the edge closed the leaf (a disposal), the layer
        // never moved the mode, or somebody else owns the placement now. Only a
        // leaf that still exists and still carries the dead layer's mode would
        // mean the restore was refused, which cannot happen for a supported
        // mode — so this is a note, not a warning.
        crate::logging::info(|| {
            format!(
                "bitty: panel {} presentation not restored at the generation edge (leaf {:?} left as it was)",
                panel_id.0, restored.view
            )
        });
    }

    /// Records the presentation mode a retained panel leaf still presents,
    /// reported by the generation bind edge (bitty#2476 AC-1, OQ-084 D.3).
    ///
    /// The bind edge moved the controller binding and left the container
    /// attached, so the leaf's mode is the fact the clause names — and this is
    /// the only layer that can read it, because the layout is this app's. The
    /// value goes to the panel host's observation table through
    /// `PanelRuntime::note_presentation_observation`, read-only evidence: this
    /// path re-stamps nothing, re-presents nothing, and moves no layout. A leaf
    /// the workspace no longer holds (a queued observation whose panel was
    /// closed first) records nothing rather than inventing a mode.
    fn record_plugin_panel_presentation(
        &mut self,
        panel_id: bitty_runtime::registry::PanelId,
        view_id: ViewId,
    ) {
        let Some(mode) = self.runtime.borrow().view_presentation(view_id) else {
            crate::logging::warn(|| {
                format!(
                    "bitty: panel {} presentation not observed (leaf {view_id} is gone)",
                    panel_id.0
                )
            });
            return;
        };
        let Some(scene_host) = self.runtime.borrow().scene_host() else {
            return;
        };
        if let Err(error) = scene_host
            .borrow_mut()
            .note_presentation_observation(panel_id, view_id, mode)
        {
            crate::logging::warn(|| {
                format!(
                    "bitty: panel {} presentation not recorded: {error}",
                    panel_id.0
                )
            });
        }
    }

    /// Routes non-global input events to the owning plugin when the focused
    /// leaf is a plugin-owned `ViewContent::Panel` (CTX-1859).
    ///
    /// Global Bitty keybindings (`intercept_chrome_key`) already ran before this
    /// method. Key, IME-commit and wheel events are consumed (returning `true`)
    /// so they never reach a leaf that owns no PTY. Pointer button events are
    /// delivered as observations but never consumed: the Core keeps
    /// click-to-focus and selection, and a plugin can only observe the press
    /// (the panel input payload carries no hit-test coordinates).
    pub(crate) fn route_focused_plugin_panel_input(&mut self, kind: &WindowEventKind) -> bool {
        let Some(focused) = self.runtime.borrow().focused_view() else {
            return false;
        };
        // Terminal leaves (pane sessions or primary view) always keep the
        // normal terminal input path.
        if self.runtime.borrow().has_pane_session(&focused)
            || self.runtime.borrow().primary_view() == Some(focused)
        {
            return false;
        }
        let Some(scene_host) = self.runtime.borrow().scene_host() else {
            return false;
        };
        let Some((panel_id, owner)) = ({
            let host = scene_host.borrow();
            host.placement_panel_of(focused).and_then(|panel_id| {
                host.panel_controller_owner(panel_id)
                    .map(|owner| (panel_id, owner))
            })
        }) else {
            return false;
        };
        let mut consume = true;
        let payload = match kind {
            WindowEventKind::KeyboardInput(key) => {
                if key.state != PressState::Pressed
                    || key.is_synthetic
                    || crate::chrome_keys::is_modifier_key(key)
                {
                    return false;
                }
                let key_name = overlay_key_text(key);
                let text = key.text.clone().unwrap_or_else(|| key_name.clone());
                bitty_runtime::plugin_runtime::LuaValue::table([
                    (
                        "panel_id",
                        bitty_runtime::plugin_runtime::LuaValue::Integer(panel_id.0 as i64),
                    ),
                    (
                        "kind",
                        bitty_runtime::plugin_runtime::LuaValue::String("key".to_string()),
                    ),
                    (
                        "key",
                        bitty_runtime::plugin_runtime::LuaValue::String(key_name),
                    ),
                    (
                        "text",
                        bitty_runtime::plugin_runtime::LuaValue::String(text),
                    ),
                    (
                        "ctrl",
                        bitty_runtime::plugin_runtime::LuaValue::Bool(self.chrome.app_mods.control),
                    ),
                    (
                        "alt",
                        bitty_runtime::plugin_runtime::LuaValue::Bool(self.chrome.app_mods.alt),
                    ),
                    (
                        "shift",
                        bitty_runtime::plugin_runtime::LuaValue::Bool(self.chrome.app_mods.shift),
                    ),
                    (
                        "super",
                        bitty_runtime::plugin_runtime::LuaValue::Bool(
                            self.chrome.app_mods.super_held,
                        ),
                    ),
                ])
            }
            WindowEventKind::Ime(bitty_platform::ImeEvent::Commit(text)) => {
                bitty_runtime::plugin_runtime::LuaValue::table([
                    (
                        "panel_id",
                        bitty_runtime::plugin_runtime::LuaValue::Integer(panel_id.0 as i64),
                    ),
                    (
                        "kind",
                        bitty_runtime::plugin_runtime::LuaValue::String("ime".to_string()),
                    ),
                    (
                        "text",
                        bitty_runtime::plugin_runtime::LuaValue::String(text.clone()),
                    ),
                ])
            }
            WindowEventKind::MouseWheel(delta) => bitty_runtime::plugin_runtime::LuaValue::table([
                (
                    "panel_id",
                    bitty_runtime::plugin_runtime::LuaValue::Integer(panel_id.0 as i64),
                ),
                (
                    "kind",
                    bitty_runtime::plugin_runtime::LuaValue::String("wheel".to_string()),
                ),
                (
                    "delta",
                    bitty_runtime::plugin_runtime::LuaValue::String(format!("{delta:?}")),
                ),
            ]),
            WindowEventKind::MouseInput(mouse) => {
                // Never consumed: click-to-focus and selection stay Core-owned.
                consume = false;
                bitty_runtime::plugin_runtime::LuaValue::table([
                    (
                        "panel_id",
                        bitty_runtime::plugin_runtime::LuaValue::Integer(panel_id.0 as i64),
                    ),
                    (
                        "kind",
                        bitty_runtime::plugin_runtime::LuaValue::String("button".to_string()),
                    ),
                    (
                        "button",
                        bitty_runtime::plugin_runtime::LuaValue::String(format!(
                            "{:?}",
                            mouse.button
                        )),
                    ),
                    (
                        "state",
                        bitty_runtime::plugin_runtime::LuaValue::String(
                            match mouse.state {
                                PressState::Pressed => "press",
                                PressState::Released => "release",
                            }
                            .to_string(),
                        ),
                    ),
                ])
            }
            _ => return false,
        };
        if let Some(plugin_runtime) = self.plugin_runtime.as_mut() {
            let _ = plugin_runtime.deliver_event_to(&owner, "panel.input", &payload);
        }
        consume
    }

    /// Arms queued `bitty.fx.pulse` intents (CTX-1139, DEC-0110).
    ///
    /// Bounded by the plugin runtime's fx queue capacity. Each intent
    /// revalidates its target against the live layout before arming the
    /// Core-owned ring pulse through `Runtime::trigger_fx_pulse`, so plugin
    /// and Core animation behaviour cannot drift. Fail-closed rules:
    /// - an intent whose target is not a live leaf drops with a warning and
    ///   state untouched (never arms a pulse no frame will paint);
    /// - an intent refused at the shared 8-surface capacity or collapsed by
    ///   an instant policy (disabled, reduced motion, safe mode) drops with
    ///   a warning; the committed ring already holds the end state.
    pub(crate) fn apply_plugin_fx_requests(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let requests = plugin_runtime.drain_fx_pulses();
        for queued in requests {
            let id = ViewId::new(queued.view);
            let is_live_view = self.runtime.borrow().layout().leaf_ids().contains(&id)
                || self.runtime.borrow().floated_views().contains(&id)
                || self.runtime.borrow().pinned_views().contains(&id);
            if !is_live_view {
                crate::logging::warn(|| {
                    format!(
                        "bitty: plugin fx request dropped (unknown view id {})",
                        queued.view
                    )
                });
                continue;
            }
            if !self
                .runtime
                .borrow_mut()
                .trigger_fx_pulse(id, std::time::Instant::now())
            {
                crate::logging::warn(|| {
                    format!(
                        "bitty: plugin fx request for view {} refused (instant or at capacity)",
                        queued.view
                    )
                });
            }
        }
    }

    /// Applies queued `bitty.theme.preview`/`confirm` intents (CTX-1169,
    /// issue #1976).
    ///
    /// Bounded by the plugin runtime's theme queue capacity. Each intent runs
    /// through `Runtime::apply_theme_request`: previews live-apply through
    /// the same `set_theme_palette` path config reload uses, with no durable
    /// write; confirms commit through the persist backend first and
    /// live-apply only on success. Fail-closed rules:
    /// - a confirm with no persist backend, or a refused commit, drops with
    ///   a warning and state untouched (never a silent rewrite, never a
    ///   screen/file divergence).
    pub(crate) fn apply_plugin_theme_requests(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let backend = plugin_runtime.theme_persist_backend();
        let requests = plugin_runtime.drain_theme_requests();
        let mut changed = false;
        for queued in requests {
            let scrutinee = self
                .runtime
                .borrow_mut()
                .apply_theme_request(&queued, &backend);
            match scrutinee {
                Ok(true) => changed = true,
                Ok(false) => {}
                Err(error) => {
                    crate::logging::warn(|| {
                        format!("bitty: plugin theme request dropped ({error})")
                    });
                }
            }
        }
        if changed {
            self.sync_window_titlebar_colors();
        }
    }

    /// Writes queued `bitty.terminal.submit` frames to the focused PTY
    /// (CTX-1239, issue #2101).
    ///
    /// Bounded by the plugin runtime's submit queue capacity. Every frame
    /// drained here was already authorized at enqueue time (grant, content
    /// cap, per-generation budget, byte-exact framing), so the drain is a
    /// mechanical write through the single input router
    /// (`Runtime::push_input_bytes`) — the same router the native
    /// `Runtime::terminal_submit` uses after its own checks. Fail-closed
    /// rules:
    /// - a frame no live PTY accepts (headless buffer, session-less leaf)
    ///   stays buffered with a warning and the budget stays charged: the
    ///   Lua call already reported `accepted` for the validated frame, so
    ///   the composer already closed its modal. Headed with a live shell
    ///   the write lands synchronously.
    /// - a frame the router's content gate drops because the focused panel
    ///   presents a GUI content layer is *not* buffered and is not reported
    ///   as buffered: the warning names the drop (bitty#3250 review).
    pub(crate) fn apply_plugin_submit_requests(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let requests = plugin_runtime.drain_submit_requests();
        for queued in requests {
            let dropped_by_content = self.runtime.borrow().input_owner_content_frozen();
            if !self.runtime.borrow_mut().push_input_bytes(&queued.frame) {
                if dropped_by_content {
                    crate::logging::warn(|| {
                        format!(
                            "bitty: plugin submit dropped by the focused panel's content layer ({} bytes, not buffered)",
                            queued.frame.len()
                        )
                    });
                } else {
                    crate::logging::warn(|| {
                        format!(
                            "bitty: plugin submit buffered (no live PTY accepted {} bytes)",
                            queued.frame.len()
                        )
                    });
                }
            }
        }
    }

    /// Authorize and submit queued `bitty.component.request` submissions and
    /// deliver broker responses back to the requesting plugin (CTX-2254,
    /// bitty#2254).
    ///
    /// Bounded by the plugin runtime's component queue and one broker poll per
    /// tick. Every submission was validated by the Lua bridge (payload,
    /// method, URL, timeout) and is re-authorized here by
    /// `Runtime::submit_component_request` (lifecycle, manifest generation,
    /// grant record) before the existing broker resolves and digest-verifies
    /// the installed component. Fail-closed rules:
    /// - a denied submission completes its ticket with the typed class
    ///   (`capability_denied`, `plugin_not_active`, `budget`, ...), so the
    ///   plugin's next `bitty.component.poll` raises it instead of hanging;
    /// - a ticket past its deadline fails `timeout` and the broker request is
    ///   cancelled, so no abandoned work keeps running.
    pub(crate) fn pump_component_requests(&mut self) {
        let Some(plugin_runtime) = self.plugin_runtime.as_mut() else {
            return;
        };
        let submitted = crate::component_bridge::pump_component_requests(
            &mut self.runtime.borrow_mut(),
            plugin_runtime,
            std::time::Instant::now(),
        );
        if submitted > 0 {
            crate::logging::info(|| {
                format!("bitty: {submitted} component request(s) submitted to the broker")
            });
        }
    }

    /// Real panel count for workspace `index`, with the app-side zoom backup
    /// substituted for a stashed zoom proxy (issue #2525 review).
    ///
    /// While a workspace is zoomed its layout is a single-leaf proxy and the
    /// real tree lives in `ChromeState::zoom` keyed by workspace sequence.
    /// An inactive zoomed workspace therefore reports one panel from
    /// [`Runtime::workspace_panel_counts`] even when a hidden live pane
    /// exists in the backup. Prune decisions must read the backup, or a
    /// screen switch followed by the zoomed pane's shell exit would close a
    /// workspace that still owns a live pane. Floats are stored per slot and
    /// are unaffected by zoom, so they are added unchanged.
    pub(crate) fn workspace_real_panel_count(&self, index: usize) -> Option<usize> {
        let (stashed_tiled, floats) = self.runtime.borrow().workspace_panel_counts(index)?;
        let tiled = self
            .runtime
            .borrow()
            .workspace_seq_at(index)
            .and_then(|seq| self.chrome.zoom.borrow().backup_leaf_ids_for_seq(seq))
            .map_or(stashed_tiled, |ids| ids.len());
        Some(tiled + floats)
    }

    /// Whether the window holds nothing left that a user can see or act on
    /// (CTX-1860, bitty#3201 review).
    ///
    /// True only for a fully empty window: no split pane session anywhere and
    /// no live leaf anywhere — the zoom-aware window total of
    /// [`Self::effective_window_leaf_count`], which counts every tiled leaf in
    /// every slot, floats, pins, the scratchpad and the active workspace's zoom
    /// backup. A live plugin panel leaf *is* one of those leaves, so a window
    /// that still paints a panel always answers `false` here; this can never
    /// end a session that has something on screen.
    ///
    /// Such a window is unrepairable from the keymap: `new_panel`/`new_split`
    /// and `close_view` all need a focused leaf (`chrome_keys.rs`), and the
    /// last leaf was removed by a plugin path that bypasses the window-close
    /// gesture. Leaving it running means a window with zero panes that only a
    /// WM `CloseRequested` or `Mod+T` can end (bitty#3201).
    fn window_has_nothing_left(&self) -> bool {
        self.runtime.borrow().pane_session_count() == 0 && self.effective_window_leaf_count() == 0
    }

    /// Checks for exited shell processes across both split pane sessions and
    /// the primary session, reaping exited children and closing their panels.
    ///
    /// When the last remaining panel in the window exits, returns [`ShellExitOutcome::AppExiting`]
    /// so the caller can save session state and signal `ctx.exit()`.
    /// CTX-1039 (#1843): "last" counts every workspace, so a shell exiting
    /// in one workspace while others hold panels closes that panel
    /// (`PaneClosed`) and the emptied workspace stays selected.
    /// CTX-1860 (bitty#3201): "last" also counts live non-terminal panel
    /// leaves. A zero-PTY leaf is not a leftover tile — since CTX-1859 it is
    /// a first-class panel (`ViewContent::Panel`) with its own scene, focus
    /// and input route — so the session ends only when no pane session and
    /// no live panel leaf remain. See
    /// [`Self::window_live_non_terminal_leaf_count`], which reads the whole
    /// window including the active workspace's zoom backup.
    ///
    /// Issue #1828: every reaped exit also queues a bounded `process.exited`
    /// edge (`terminal_id` + `exit_code`) for the next cold-tick delivery.
    /// Pane-level exits (`PaneClosed`) deliver on the next tick alongside
    /// the `terminal.closed` diff. Session-ending exits (`AppExiting`) queue
    /// the same edge but the loop shuts down without another tick, so only
    /// a surviving session observes exits. Runs on the event-loop reap path,
    /// never the PTY hot path.
    ///
    /// CTX-1860 (bitty#3201 review): this pass is also the second evaluation
    /// point of the exit condition, independent of the one-shot
    /// [`Runtime::primary_exit_status`]. A window that loses its last leaf
    /// after the primary shell already exited (a plugin closing its panel, a
    /// plugin suspend/crash releasing it) would otherwise sit at zero sessions
    /// and zero leaves forever: nothing else asks the question, and neither
    /// `new_panel`/`new_split` nor `close_view` can act without a focused
    /// leaf. See [`Self::window_has_nothing_left`].
    pub(crate) fn reap_exited_shells(&mut self) -> ShellExitOutcome {
        // 1. Split pane sessions: poll each active session's child.
        let pane_ids: Vec<bitty_runtime::ViewId> = self.runtime.borrow().pane_view_ids();
        let mut closed_any = false;

        for view in pane_ids {
            // CTX-1929: hoist the poll out of the `if let` scrutinee so the
            // guard is released before the close paths run.
            let status = self.runtime.borrow_mut().pane_try_wait(&view);
            if let Some(status) = status {
                // CTX-1039 (#1843): the session ends only when the whole
                // window is down to its last panel. A shell exiting in one
                // workspace while others still hold panels closes that
                // panel, never the app.
                // CTX-1860 (bitty#3201): a surviving live panel leaf holds
                // the window open even when it is the only leaf left, so the
                // last-leaf half of the gate is a conjunction with the panel
                // predicate.
                if self.effective_window_leaf_count() <= 1
                    && self.window_live_non_terminal_leaf_count() == 0
                {
                    crate::logging::info(|| {
                        format!(
                            "bitty: last pane shell {view:?} exited (success={} code={} signal={:?}) — closing session",
                            status.is_success(),
                            status.code(),
                            status.signal()
                        )
                    });
                    self.push_pending_exit(view.0, status.code());
                    return ShellExitOutcome::AppExiting;
                }

                crate::logging::info(|| {
                    format!(
                        "bitty: pane shell {view:?} exited (success={} code={} signal={:?}) — closing pane",
                        status.is_success(),
                        status.code(),
                        status.signal()
                    )
                });
                // Issue #2141: a detached float or pinned panel lives
                // outside the live layout, so the tiled close path below
                // would tear down its session yet leave the empty bordered
                // panel behind (unkillable). Discard the floating view
                // instead: store entry + offsets + session + focus/primary
                // fixups, never a stuck empty panel.
                if self.runtime.borrow().floated_views().contains(&view)
                    || self.runtime.borrow().pinned_views().contains(&view)
                {
                    let was_float = self.runtime.borrow().floated_views().contains(&view);
                    self.restore_zoom();
                    self.runtime.borrow_mut().discard_floating_view(view);
                    // CTX-1336 (#2221): the exited float may have been the
                    // active workspace's last live view (its tiled base
                    // already closed). Leaving the slot with no layout
                    // leaves and no floats strands a blank, dead workspace
                    // until the user switches away or closes it. Prune it
                    // exactly like the CTX-1297/close_view paths; a single
                    // remaining workspace keeps the window-close gesture
                    // handled by the effective-window-count gate above.
                    if was_float
                        && self.runtime.borrow().layout().leaf_count() == 0
                        && self.runtime.borrow().floated_views().is_empty()
                        && self.runtime.borrow().pinned_count() == 0
                        && self.runtime.borrow().workspace_count() > 1
                    {
                        let workspace = self.runtime.borrow().active_workspace_index();
                        if self
                            .runtime
                            .borrow_mut()
                            .workspace_close_at(workspace)
                            .is_ok()
                        {
                            crate::logging::info(|| {
                                format!(
                                    "bitty: pane shell {view:?} exited — empty workspace pruned"
                                )
                            });
                        } else {
                            crate::logging::warn(|| {
                                "bitty: could not prune empty workspace after float exit"
                                    .to_string()
                            });
                        }
                    }
                    self.push_pending_exit(view.0, status.code());
                    closed_any = true;
                    continue;
                }
                // Issue #2525: a shell that exits in the last panel of a
                // workspace is a panel close, exactly like the close-view
                // gesture (CTX-1297). Prune the emptied workspace and let
                // focus follow a surviving workspace instead of keeping a
                // session-less tile that silently drops input. A pinned
                // panel is window-global and keeps the workspace meaningful
                // (CTX-1337), and a detached float still owns the slot
                // (CTX-1336), so both keep the existing leaf handling.
                self.chrome
                    .zoom
                    .borrow_mut()
                    .restore_for_view_mutation(&mut self.runtime.borrow_mut(), view);
                // CTX-1929: hoist the lookup out of the `if let` scrutinee so
                // the guard is released before the branch runs.
                let workspace_of = self.runtime.borrow().workspace_index_of_view(&view);
                if let Some(workspace) = workspace_of {
                    let sole_panel = self.workspace_real_panel_count(workspace) == Some(1);
                    if sole_panel
                        && self.runtime.borrow().workspace_count() > 1
                        && self.runtime.borrow().floated_count() == 0
                        && self.runtime.borrow().pinned_count() == 0
                    {
                        if self
                            .runtime
                            .borrow_mut()
                            .workspace_close_at(workspace)
                            .is_ok()
                        {
                            crate::logging::info(|| {
                                format!(
                                    "bitty: pane shell {view:?} exited — empty workspace pruned"
                                )
                            });
                        } else {
                            crate::logging::warn(|| {
                                String::from(
                                    "bitty: could not prune empty workspace after pane exit",
                                )
                            });
                        }
                        self.push_pending_exit(view.0, status.code());
                        closed_any = true;
                        continue;
                    }
                }
                // CTX-1039 (#1843): the last leaf of the active workspace
                // with panels elsewhere. Keep the emptied workspace
                // selected and leave its tile session-less instead of
                // exiting; the layout surgery below refuses singletons.
                if self.runtime.borrow().layout().leaf_ids().contains(&view)
                    && self.runtime.borrow().leaf_count() <= 1
                {
                    // CTX-1337 (#2222) & #3074: a detached float or pinned
                    // panel survives outside the live layout, so the exited
                    // last tiled pane must not keep its session-less leaf
                    // focused. Retire the leaf and hand focus plus primary
                    // ownership to the surviving float/pin, matching close_view.
                    if self.runtime.borrow().floated_count() > 0
                        && self
                            .runtime
                            .borrow_mut()
                            .retire_sole_tiled_leaf_for_floated(view)
                            .is_some()
                    {
                        crate::logging::info(|| {
                            format!("bitty: pane shell {view:?} exited — float base leaf retired")
                        });
                    } else if self.runtime.borrow().pinned_count() > 0
                        && self
                            .runtime
                            .borrow_mut()
                            .retire_sole_tiled_leaf_for_pinned(view)
                            .is_some()
                    {
                        crate::logging::info(|| {
                            format!("bitty: pane shell {view:?} exited — pinned base leaf retired")
                        });
                    }
                    self.runtime.borrow_mut().close_pane_session(&view);
                    self.push_pending_exit(view.0, status.code());
                    closed_any = true;
                    continue;
                }
                // Issue #2167: the exited pane may live outside the live
                // layout (an inactive workspace stash, the scratchpad, or
                // stashed floats). Surgery on the active tree would refuse
                // it, and the old unconditional session teardown then
                // stranded a session-less erased tile (empty bordered
                // panel, cursor only, unusable ghost). Unzoom first: while
                // zoomed the live layout is a single-leaf proxy and the
                // exited leaf hides in the zoom backup, so removal must run
                // against the real tree. Then remove the leaf from its
                // owning container, and only tear the session down once the
                // leaf was actually released (or deliberately kept as a
                // singleton-stash tile). A leaf in no container keeps its
                // session: never strand a session-less live tile.
                self.chrome
                    .zoom
                    .borrow_mut()
                    .restore_for_view_mutation(&mut self.runtime.borrow_mut(), view);
                let mut layout = self.runtime.borrow().layout().clone();
                if crate::chrome_keys::close_focused_leaf(&mut layout, view) {
                    self.runtime.borrow_mut().set_layout_closing(layout, view);
                    self.runtime.borrow_mut().close_pane_session(&view);
                } else if self.runtime.borrow_mut().remove_stashed_view(view) {
                    self.runtime.borrow_mut().close_pane_session(&view);
                } else {
                    eprintln!(
                        "warning: pane shell {view:?} exited but its leaf is in no layout — session kept"
                    );
                }
                self.push_pending_exit(view.0, status.code());
                closed_any = true;
            }
        }

        // 2. Primary shell session.
        // CTX-1039 (#1843): the live-leaf half of this gate counts the
        // whole window, so a primary exit with panels anywhere else closes
        // the primary pane instead of the session.
        // CTX-1860 (bitty#3201): that reasoning only held while a
        // session-less leaf was inert. Since CTX-1859 a plugin panel leaf is
        // a first-class zero-PTY view with a scene, focus and input route,
        // so `pane_session_count() == 0` no longer means "nothing is left":
        // one primary shell plus one live panel would tear the window (and
        // the panel) down on `exit`. The session therefore ends only when no
        // live non-terminal leaf survives anywhere in the window.
        // `effective_window_leaf_count() <= 1` keeps its old meaning for the
        // all-terminal case (a lone primary shell closing the window) and for
        // a window whose remaining tiles are dead terminal leaves; it no
        // longer ends the session while a live panel leaf is on screen.
        // Both halves read the same population: the count substitutes the
        // active workspace's zoom backup, so a live panel behind a zoom proxy
        // is not invisible here (`zoom a pane, type exit`, bitty#3201 review).
        // CTX-1929: hoist the poll out of the `if let` scrutinee so the guard
        // is released before the close paths run.
        let status = self.runtime.borrow_mut().primary_exit_status();
        if let Some(status) = status {
            let live_panel_leaf = self.window_live_non_terminal_leaf_count();
            if live_panel_leaf == 0
                && (self.runtime.borrow().pane_session_count() == 0
                    || self.effective_window_leaf_count() <= 1)
            {
                crate::logging::info(|| {
                    format!(
                        "bitty: primary shell exited (success={} code={} signal={:?}) — closing session",
                        status.is_success(),
                        status.code(),
                        status.signal()
                    )
                });
                let terminal_id = self
                    .runtime
                    .borrow()
                    .primary_view()
                    .map(|view| view.0)
                    .unwrap_or(0);
                self.push_pending_exit(terminal_id, status.code());
                return ShellExitOutcome::AppExiting;
            }

            // Primary shell exited while split panes or a live panel leaf
            // survive: close the primary pane leaf so the rest takes over
            // (CTX-1860: a plugin panel leaf counts here exactly like a split
            // pane — it is a live leaf the window must keep painting).
            // CTX-1929: hoist the lookup out of the `if let` scrutinee so the
            // guard is released before the branch runs.
            let primary_of = self.runtime.borrow().primary_view();
            if let Some(primary_view) = primary_of {
                crate::logging::info(|| {
                    format!(
                        "bitty: primary shell {primary_view:?} exited (success={} code={} signal={:?}) with {} panes and {} live panel leaves — closing primary pane",
                        status.is_success(),
                        status.code(),
                        status.signal(),
                        self.runtime.borrow().pane_session_count(),
                        live_panel_leaf
                    )
                });
                if !self
                    .chrome
                    .zoom
                    .borrow_mut()
                    .restore_for_view_mutation(&mut self.runtime.borrow_mut(), primary_view)
                {
                    self.restore_zoom();
                }
                // Issue #2525: the primary shell exiting in the last panel
                // of a workspace is the same panel close as the close-view
                // gesture (CTX-1297). `close_focused_leaf` refuses a
                // singleton layout, so without this branch the dead primary
                // tile stays focused and drops input while other workspaces
                // keep running. Prune the emptied workspace instead; the
                // float/pin cases are handled first and keep their behavior.
                let primary_sole_workspace = self
                    .runtime
                    .borrow()
                    .workspace_index_of_view(&primary_view)
                    .filter(|workspace| {
                        self.workspace_real_panel_count(*workspace) == Some(1)
                            && self.runtime.borrow().workspace_count() > 1
                            && self.runtime.borrow().floated_count() == 0
                            && self.runtime.borrow().pinned_count() == 0
                    });
                // Issue #2141: the primary owner may sit on a detached
                // float (it keeps primary while detached). Layout surgery
                // cannot remove it, so discard the floating view instead.
                if self
                    .runtime
                    .borrow()
                    .floated_views()
                    .contains(&primary_view)
                    || self.runtime.borrow().pinned_views().contains(&primary_view)
                {
                    self.runtime
                        .borrow_mut()
                        .discard_floating_view(primary_view);
                } else if let Some(workspace) = primary_sole_workspace {
                    if self
                        .runtime
                        .borrow_mut()
                        .workspace_close_at(workspace)
                        .is_ok()
                    {
                        crate::logging::info(|| {
                            format!(
                                "bitty: primary shell {primary_view:?} exited — empty workspace pruned"
                            )
                        });
                    } else {
                        crate::logging::warn(|| {
                            String::from(
                                "bitty: could not prune empty workspace after primary exit",
                            )
                        });
                    }
                } else if self.runtime.borrow().floated_count() > 0
                    && self
                        .runtime
                        .borrow_mut()
                        .retire_sole_tiled_leaf_for_floated(primary_view)
                        .is_some()
                {
                    // Issue #3074: the last tiled primary shell exited while a
                    // detached float survives. Retire the dead leaf and leave
                    // the float as focus plus primary owner instead of a
                    // session-less ghost tile.
                    crate::logging::info(|| {
                        format!(
                            "bitty: primary shell {primary_view:?} exited — float base leaf retired"
                        )
                    });
                } else if self.runtime.borrow().pinned_count() > 0
                    && self
                        .runtime
                        .borrow_mut()
                        .retire_sole_tiled_leaf_for_pinned(primary_view)
                        .is_some()
                {
                    // CTX-1337 (#2222): the last tiled primary shell exited
                    // while a pinned panel survives. Retire the dead leaf and
                    // leave the pin as focus plus primary owner instead of a
                    // session-less ghost tile.
                    crate::logging::info(|| {
                        format!(
                            "bitty: primary shell {primary_view:?} exited — pinned base leaf retired"
                        )
                    });
                } else {
                    let mut layout = self.runtime.borrow().layout().clone();
                    if crate::chrome_keys::close_focused_leaf(&mut layout, primary_view) {
                        self.runtime
                            .borrow_mut()
                            .set_layout_closing(layout, primary_view);
                    } else if self.runtime.borrow_mut().remove_stashed_view(primary_view) {
                        // The primary owner may be in an inactive workspace's
                        // restored zoom backup. The live layout belongs to a
                        // different workspace, so remove the dead owner from
                        // the authoritative stash instead of leaving a
                        // session-less tile behind.
                        crate::logging::info(|| {
                            format!(
                                "bitty: primary shell {primary_view:?} exited — removed from stashed workspace"
                            )
                        });
                    }
                }
                self.push_pending_exit(primary_view.0, status.code());
                closed_any = true;
            }
        }

        // 3. Stranded window (CTX-1860, bitty#3201 review).
        //
        // The primary branch above only runs while `primary_exit_status()`
        // reports an exit, and that status is consumed exactly once. A window
        // that then loses its last leaf — `bitty.panel.close`, or a plugin
        // suspend/reload/crash releasing its panel through the queued
        // `PluginPanelLayoutOp::Close` — is left with zero sessions, zero
        // leaves and no focused view: `new_panel`/`new_split`/`close_view` all
        // refuse without focus and no other path asks the exit question, so
        // the window could sit there forever. Answer it here, on every reap
        // pass, from production state only — never from the one-shot status.
        // A window with any leaf, session or panel is untouched (see
        // [`Self::window_has_nothing_left`]).
        if self.window_has_nothing_left() {
            crate::logging::info(|| {
                String::from("bitty: window has no pane session and no live leaf — closing session")
            });
            return ShellExitOutcome::AppExiting;
        }

        if closed_any {
            if let Some(win) = self.window.handle.as_ref() {
                win.request_redraw();
            }
            ShellExitOutcome::PaneClosed
        } else {
            ShellExitOutcome::NoExit
        }
    }

    /// Next bounded wake deadline for a child whose PTY closed but whose
    /// exit is not reapable yet (issue #2443).
    ///
    /// The PTY forwarder wakes exactly once when its reader reaches EOF. On
    /// Linux the child closes the tty (`exit_files`) before it becomes a
    /// zombie (`exit_notify`), so the reap pass that runs on that single
    /// wake can legitimately observe `try_wait() == None`. Without another
    /// wake the loop then waits in `ControlFlow::Wait` forever and the last
    /// panel keeps painting the dead shell's final frame.
    ///
    /// While [`Runtime::has_unreaped_eof_session`] holds, this returns the
    /// next permitted reap time: the first wake lands
    /// [`SHELL_EXIT_POLL_INITIAL`] after EOF, and later attempts back off to
    /// [`SHELL_EXIT_POLL_MAX`]. The caller feeds the deadline into the
    /// event-loop wait, so resolution never depends on an unrelated input or
    /// compositor event. Returns `None` (and clears the schedule) once no
    /// session is waiting to be reaped, keeping idle windows on the
    /// zero-periodic-wakeup path.
    pub(crate) fn shell_exit_poll_deadline(&mut self) -> Option<std::time::Instant> {
        if !self.runtime.borrow().has_unreaped_eof_session() {
            self.shell_exit_poll = None;
            return None;
        }
        let now = std::time::Instant::now();
        match self.shell_exit_poll.as_mut() {
            Some(poll) if now < poll.next_at => Some(poll.next_at),
            Some(poll) => {
                poll.interval = poll.interval.saturating_mul(2).min(SHELL_EXIT_POLL_MAX);
                poll.next_at = now + poll.interval;
                Some(poll.next_at)
            }
            None => {
                let next_at = now + SHELL_EXIT_POLL_INITIAL;
                self.shell_exit_poll = Some(ShellExitPoll {
                    next_at,
                    interval: SHELL_EXIT_POLL_INITIAL,
                });
                Some(next_at)
            }
        }
    }

    /// Applies a sanitized, change-gated title to the OS window (CTX-0382,
    /// handoff seam CTX-0570).
    ///
    /// An empty sanitized title resets to the static theme title (matching
    /// xterm's reset-to-default behavior). Identical titles are dropped so
    /// the titlebar never churns per frame; `title_applies` counts real
    /// applications. The OS handoff goes through
    /// [`WindowState::os_title_sink`]: production installs the
    /// [`WindowHandle`] wrapper at window creation, so this method has one
    /// production code path that a recording test double observes exactly.
    /// Headlessly (no sink) state is still recorded but no OS call is made.
    pub(crate) fn apply_window_title(&mut self, raw: &str) {
        let sanitized = normalize_window_title(&sanitize_window_title(raw));
        let title = if sanitized.is_empty() {
            self.window.title.clone()
        } else {
            sanitized
        };
        if self.window.last_applied_title.as_deref() == Some(title.as_str()) {
            return;
        }
        self.window.last_applied_title = Some(title.clone());
        self.window.title_applies += 1;
        if let Some(sink) = self.window.os_title_sink.as_ref() {
            sink.set_os_title(&title);
        }
    }

    /// Installs a title-handoff sink, replacing any previous one (CTX-0570).
    ///
    /// Production calls this once at window creation with the live
    /// [`WindowHandle`]; tests call it with a recording double so the exact
    /// call sequence applied to the OS can be asserted without a window
    /// system. Replacing is intentional: a re-created window must not leave a
    /// stale sink behind.
    #[cfg(test)]
    pub(crate) fn set_os_title_sink(&mut self, sink: Box<dyn OsTitleSink>) {
        self.window.os_title_sink = Some(sink);
    }

    /// Applies a change-gated cursor icon to the OS window (issue #1762).
    ///
    /// Identical icons are dropped so the OS pointer never churns per frame;
    /// `cursor_applies` counts real applications. The OS handoff goes through
    /// [`WindowState::os_cursor_sink`]: production installs the
    /// [`WindowHandle`] wrapper at window creation, so this method has one
    /// production code path that a recording test double observes exactly.
    /// Headlessly (no sink) state is still recorded but no OS call is made.
    pub(crate) fn apply_cursor_icon(&mut self, icon: bitty_platform::CursorIcon) {
        if self.window.last_applied_cursor == Some(icon) {
            return;
        }
        self.window.last_applied_cursor = Some(icon);
        self.window.cursor_applies += 1;
        if let Some(sink) = self.window.os_cursor_sink.as_ref() {
            sink.set_os_cursor(icon);
        }
    }

    /// Syncs the OS pointer with the full shape precedence (issue #2480,
    /// extending #1759/#1762).
    ///
    /// Order, highest first:
    /// 1. outside the window or over an overlay (capture or modal panel):
    ///    `Default`, so a shape never sticks after leave or behind a modal;
    /// 2. a hovered hyperlink/plaintext URL: `Pointer`;
    /// 3. an explicit focused-pane `OSC 22` shape: that shape (terminal
    ///    applications keep control of their pointer);
    /// 4. selectable terminal text: `Text` (the I-beam this issue adds);
    /// 5. everything else: `Default`.
    ///
    /// Called once per tick after the IME sync and after mouse events.
    /// Change-gated through [`Self::apply_cursor_icon`], so steady hover over
    /// text costs no OS call.
    pub(crate) fn sync_cursor_icon(&mut self) {
        // CTX-0943: while a focusable overlay capture holds, the modal
        // obscures the grid — never show an underlying URL pointer. Issue
        // #2480 extends the same rule to modal panel overlays and to a
        // pointer that left the window.
        let overlay_active =
            self.overlay_capture_active() || self.runtime.borrow().overlay_modal_active();
        let inside = self.runtime.borrow().cursor_inside_window();
        let hovered = inside
            && !overlay_active
            && (self.runtime.borrow().hovered_hyperlink_span().is_some()
                || self.runtime.borrow().hovered_plaintext_span().is_some());
        // CTX-1929: the two probes below are read-only, so evaluating them
        // before the chain is behaviour-identical and keeps each borrow guard
        // out of the else-arms.
        let resize_icon_probe = self.runtime.borrow().resize_cursor_icon();
        let pointer_shape_probe = self.runtime.borrow().focused_pointer_shape();
        let icon = if !inside || overlay_active {
            bitty_platform::CursorIcon::Default
        } else if let Some(resize_icon) = resize_icon_probe {
            resize_icon
        } else if hovered {
            bitty_platform::CursorIcon::Pointer
        } else if let Some(shape) = pointer_shape_probe {
            bitty_runtime::runtime::pointer::cursor_icon_for_shape(shape)
        } else if self.runtime.borrow().pointer_over_selectable_text() {
            bitty_platform::CursorIcon::Text
        } else {
            bitty_platform::CursorIcon::Default
        };
        self.apply_cursor_icon(icon);
    }

    /// Installs a cursor-handoff sink, replacing any previous one (issue #1762).
    ///
    /// Production calls this once at window creation with the live
    /// [`WindowHandle`]; tests call it with a recording double so the exact
    /// call sequence applied to the OS can be asserted without a window
    /// system. Replacing is intentional: a re-created window must not leave a
    /// stale sink behind.
    #[cfg(test)]
    pub(crate) fn set_os_cursor_sink(&mut self, sink: Box<dyn OsCursorSink>) {
        self.window.os_cursor_sink = Some(sink);
    }

    /// Installs a test observer for [`Self::sync_window_titlebar_colors`]
    /// (`CTX-1942`).
    #[cfg(test)]
    pub(crate) fn set_os_titlebar_sink(&mut self, sink: Box<dyn OsTitlebarSink>) {
        self.window.os_titlebar_sink = Some(sink);
    }

    fn titlebar_colors_for_runtime(runtime: &Runtime) -> bitty_platform::TitlebarColors {
        let bg = runtime.active_background();
        let fg = runtime.active_foreground();
        bitty_platform::TitlebarColors::new([bg[0], bg[1], bg[2]], [fg[0], fg[1], fg[2]])
    }

    /// Active native titlebar colors derived from the runtime's live default
    /// background and foreground (`CTX-1942`, `bitty#3331`).
    ///
    /// Reads [`Runtime::active_background`] and [`Runtime::active_foreground`]
    /// so presets, custom `appearance.colors` overlays, dual light/dark swaps,
    /// plugin theme previews/confirms, and authorized `OSC 10`/`OSC 11`
    /// dynamic color overrides all share one source of truth.
    pub(crate) fn active_titlebar_colors(&self) -> bitty_platform::TitlebarColors {
        Self::titlebar_colors_for_runtime(&self.runtime.borrow())
    }

    /// Change-gated push of [`Self::active_titlebar_colors`] to the primary
    /// window handle and every registered secondary window (`CTX-1942`,
    /// `bitty#3331`).
    pub(crate) fn sync_window_titlebar_colors(&mut self) {
        let colors = self.active_titlebar_colors();
        if self.window.last_applied_titlebar_colors == Some(colors) {
            return;
        }
        self.window.last_applied_titlebar_colors = Some(colors);
        self.window.titlebar_color_applies += 1;
        let primary_id = self.window.handle.as_ref().map(|handle| {
            handle.set_titlebar_colors(colors);
            handle.id()
        });
        for id in self.windows.ids() {
            if Some(id) != primary_id {
                if let Some(row) = self.windows.get(id) {
                    row.handle.set_titlebar_colors(colors);
                }
            }
        }
        #[cfg(test)]
        if let Some(sink) = self.window.os_titlebar_sink.as_ref() {
            sink.set_os_titlebar_colors(colors);
        }
    }

    /// Live OSC 8 click-to-open consumer (CTX-0577, M1-17 / issue #1143).
    ///
    /// Called after a mouse event when the runtime has armed a hyperlink
    /// activation; consumes the single-use gesture and opens the bound URI
    /// through the runtime opener seam. No plugin interceptors exist on this
    /// path today (an empty decision list means proceed); failures are
    /// reported loudly, never silently swallowed, because a refused click is
    /// user-visible intent.
    pub(crate) fn activate_pending_hyperlink_now(&mut self) {
        let scrutinee = self
            .runtime
            .borrow_mut()
            .activate_pending_hyperlink(&[], false);
        match scrutinee {
            Ok(uri) => {
                crate::logging::info(|| format!("bitty: opened hyperlink {uri}"));
            }
            Err(err) => {
                eprintln!("bitty: hyperlink activation refused ({err})");
            }
        }
    }

    /// Inner size requested for every window the app asks the platform for.
    ///
    /// One source of truth for the startup window and every `new_window`
    /// request: `LogicalSize` validation only fails for non-finite or negative
    /// inputs, so the fallback is unreachable but keeps the helper total.
    pub(crate) fn default_window_size() -> LogicalSize {
        LogicalSize::new(800.0, 600.0).unwrap_or_else(|_| {
            LogicalSize::new(640.0, 480.0).expect("fallback size must be valid")
        })
    }

    /// Whether newly created windows start hidden until their first themed
    /// frame presents (`CTX-1945`, `bitty#3337`).
    ///
    /// Enabled on Windows only so DWM never displays an unpresented white HWND
    /// while GPU attach, shader compilation, or shell startup runs. Non-Windows
    /// targets (especially Wayland `xdg_toplevel`) keep immediate visibility so
    /// the compositor maps the surface and delivers `Resized`.
    pub(crate) const fn defer_initial_window_visibility() -> bool {
        cfg!(target_os = "windows")
    }

    /// Pure predicate backing [`Self::should_present_before_deferred_spawn`]
    /// so every guard can be tested without creating a native window.
    pub(crate) const fn should_present_before_deferred_spawn_for(
        has_window: bool,
        presented_frames: u64,
        has_pending_spawn: bool,
    ) -> bool {
        has_window && presented_frames == 0 && has_pending_spawn
    }

    /// Whether `AboutToWait` should present a first frame before running the
    /// deferred startup shell spawn (`CTX-1945`, `bitty#3337`).
    pub(crate) fn should_present_before_deferred_spawn(&self) -> bool {
        Self::should_present_before_deferred_spawn_for(
            self.window.handle.is_some(),
            self.presented_frames,
            self.pending_startup_spawn.is_some(),
        )
    }

    /// [`WindowConfig`] for a window this app asks the platform to create.
    ///
    /// The startup window and every `new_window` request build their config
    /// here, so a second window inherits the live title, opacity, blur, and
    /// active theme titlebar colors instead of platform defaults.
    pub(crate) fn window_config(&self) -> WindowConfig {
        WindowConfig::new()
            .with_title(self.window.title.clone())
            .with_inner_size(Self::default_window_size())
            .with_opacity(self.window.opacity)
            .with_blur_radius(self.window.blur_radius)
            .with_titlebar_colors(self.active_titlebar_colors())
            .with_visible(!Self::defer_initial_window_visibility())
    }

    /// Latches one `new_window` request, naming why a request is refused
    /// (bitty#1765, slice 5).
    ///
    /// The single source of truth for both request sources — the bound
    /// `new_window` chord ([`Self::request_new_window`]) and a `bitty ctl
    /// window new` request ([`crate::ctl::new_window`]) — so the ceiling check
    /// and the latch can never disagree, and there is exactly one bound on how
    /// many requests are pending.
    ///
    /// # Errors
    ///
    /// [`NewWindowReply::AtCapacity`](crate::ctl::new_window::NewWindowReply::AtCapacity)
    /// when the registry already holds [`MAX_WINDOWS`] windows; nothing is
    /// latched in that case.
    pub(crate) fn latch_new_window(
        &mut self,
    ) -> Result<(), crate::ctl::new_window::NewWindowReply> {
        if let Some(refusal) = crate::ctl::new_window::capacity_refusal(self.windows.len()) {
            crate::logging::warn(|| {
                format!(
                    "warning: new_window refused — window registry at capacity ({MAX_WINDOWS}); windows={}",
                    self.windows.len()
                )
            });
            return Err(refusal);
        }
        self.pending_new_windows = self.pending_new_windows.saturating_add(1).min(MAX_WINDOWS);
        // bitty#1765 (slice 3): record which window the command targeted. The
        // new window is a peer of the focused one, so the focus-sensitive
        // target is what the lifecycle log must name.
        let target = self.focused_window();
        crate::logging::info(|| {
            format!(
                "bitty: new_window requested -> pending={} target={target:?} windows={:?} active={:?}",
                self.pending_new_windows,
                self.windows.ids(),
                self.windows.active()
            )
        });
        Ok(())
    }

    /// Latches one `new_window` request (bitty#1765, slice 1).
    ///
    /// The single-owner input path owns no platform context, so a bound
    /// `new_window` chord never creates a window itself: it records one
    /// bounded request that [`Self::service_new_window_requests`] performs on
    /// the next turn that has an [`EventContext`]. A request at the registry
    /// ceiling is refused loudly and latches nothing.
    ///
    /// Returns whether the request was latched.
    pub(crate) fn request_new_window(&mut self) -> bool {
        self.latch_new_window().is_ok()
    }

    /// Performs every latched `new_window` request against the platform.
    ///
    /// Each request is admitted as a whole outcome
    /// ([`WindowRegistry::admit`](crate::window_registry::WindowRegistry::admit)):
    /// the platform either produces a window that becomes one registry row, or
    /// refuses and leaves the registry byte-identical. A refusal is logged with
    /// its typed reason and drops the remaining latched requests — a backend
    /// that refused one window refuses the next, so retrying would only spin.
    ///
    /// bitty#1765 (slice 5): a `bitty ctl window new` request is a second
    /// source for exactly the same latch, and this is the only turn type that
    /// owns the platform context. The waiting CLI is answered here — with the
    /// latch refusal when the registry is at its ceiling, otherwise with what
    /// the creation attempt produced — so the reply never claims a window the
    /// app did not admit.
    ///
    /// Returns how many windows were admitted.
    pub(crate) fn service_new_window_requests(&mut self, ctx: &mut EventContext<'_>) -> usize {
        use crate::ctl::new_window::NewWindowReply;

        if let Some(claim) = self.claim_new_window_lane() {
            let admitted = self.admit_pending_new_windows(ctx);
            // A latched CLI request is one of the requests this turn
            // serviced: `admitted > 0` means a window really exists,
            // otherwise the platform refused and the registry is unchanged.
            claim.complete(if admitted > 0 {
                NewWindowReply::Admitted {
                    windows: self.windows.len(),
                }
            } else {
                NewWindowReply::PlatformRefused
            });
            return admitted;
        }
        self.admit_pending_new_windows(ctx)
    }

    /// Claims a waiting `bitty ctl window new` request and latches it
    /// (bitty#1765, slice 5).
    ///
    /// Returns the open claim when one request was latched — the caller
    /// performs the creation and answers the waiting CLI — and `None` when no
    /// request was waiting or the registry is at its ceiling (in which case the
    /// refusal has already been sent).
    ///
    /// Split out of [`Self::service_new_window_requests`] so the claim/latch
    /// half is headless-testable: it needs no [`EventContext`], unlike the
    /// creation that follows it.
    pub(crate) fn claim_new_window_lane(
        &mut self,
    ) -> Option<crate::ctl::new_window::NewWindowClaim> {
        let claim = crate::ctl::new_window::claim()?;
        if let Err(refusal) = self.latch_new_window() {
            claim.complete(refusal);
            return None;
        }
        Some(claim)
    }

    /// Services a waiting `bitty ctl tab …` request (CTX-1836, bitty#3169).
    ///
    /// The tab verbs are `Runtime` state, so — unlike `window new` — they need
    /// no platform context: this claim/apply/answer step runs on any app turn.
    /// The runtime runs the verb through the validated commit path
    /// ([`bitty_runtime::Runtime::tab_apply`], which re-homes focus before
    /// committing), and the waiting CLI is answered with either the committed
    /// receipt or the typed refusal the verb produced.
    ///
    /// Returns whether one request was serviced.
    pub(crate) fn service_tab_requests(&mut self) -> bool {
        use crate::ctl::tab::TabReply;

        let Some(claim) = crate::ctl::tab::claim() else {
            return false;
        };
        let request = claim.verb().request(claim.panel());
        let reply = match self.apply_tab_request(request) {
            Ok(outcome) => TabReply::Applied {
                result: outcome.to_json(),
            },
            Err(refusal) => crate::ctl::tab::refusal(&refusal),
        };
        claim.complete(reply);
        true
    }

    /// Services a waiting `bitty ctl panel present|release` request
    /// (bitty#2388, CTX-1913).
    ///
    /// The debug pair is `Runtime` state like the tab verbs, so the
    /// claim/apply/answer step runs on any app turn. The apply is the same
    /// [`crate::ctl::apply_control`] dispatch the control-queue drain runs,
    /// so a debug verb can never disagree with the served control surface;
    /// the waiting CLI is answered with the receipt or the typed refusal the
    /// apply produced.
    ///
    /// Returns whether one request was serviced.
    pub(crate) fn service_panel_content_requests(&mut self) -> bool {
        use crate::ctl::panel_content::PanelContentReply;

        let Some(claim) = crate::ctl::panel_content::claim() else {
            return false;
        };
        // CTX-1929: hoist the apply out of the match scrutinee (guard release
        // before the reply is built).
        let scrutinee = crate::ctl::apply_control(
            &mut self.runtime.borrow_mut(),
            claim.method(),
            Some(claim.params()),
        );
        let reply = match scrutinee {
            Ok(result) => PanelContentReply::Applied { result },
            Err((category, code, message)) => PanelContentReply::Refused {
                category,
                code,
                message,
            },
        };
        claim.complete(reply);
        true
    }

    /// Creates one window per latched request, in order.
    ///
    /// Split out of [`Self::service_new_window_requests`] so the latch (with
    /// its ceiling refusal) and the platform creation stay separately
    /// observable: the first is headless-testable, the second needs an
    /// [`EventContext`].
    fn admit_pending_new_windows(&mut self, ctx: &mut EventContext<'_>) -> usize {
        let mut admitted = 0usize;
        while self.pending_new_windows > 0 {
            self.pending_new_windows -= 1;
            if !self.windows.has_capacity() {
                crate::logging::warn(|| {
                    format!(
                        "warning: new_window refused — window registry at capacity ({MAX_WINDOWS}); windows={}",
                        self.windows.len()
                    )
                });
                self.pending_new_windows = 0;
                break;
            }
            let config = self.window_config();
            self.watchdog_phase(Phase::WindowCreate);
            let outcome = ctx.create_window(config).map(|handle| {
                // The attachment point outlives the creation call: it is the
                // renderer's per-window seam and the row's surface identity.
                let surface = handle.surface_target();
                (handle, Some(surface))
            });
            match self.windows.admit(outcome) {
                Ok(id) => {
                    admitted += 1;
                    // bitty#1765 (slice 2): give the admitted window a real
                    // presentation surface through the runtime's fleet, then
                    // record what actually happened on the row. A refusal
                    // (no owned GPU context on the off-thread Wayland
                    // presenter, or a driver/compositor refusal) leaves the
                    // row `Unattached` — the window exists and is contained,
                    // it just does not paint.
                    let attached = self
                        .windows
                        .get(id)
                        .and_then(|row| row.surface.clone())
                        .map(|target| self.attach_secondary_surface(id, &target))
                        .unwrap_or(false);
                    if Self::defer_initial_window_visibility() {
                        if attached {
                            let _ = self.runtime.borrow().present_window_clear(id);
                        }
                        if let Some(row) = self.windows.get(id) {
                            row.handle.set_visible(true);
                        }
                    }
                    if let Some(row) = self.windows.get(id) {
                        // Read the admitted row back through its identity: the
                        // log names the registry key, the payload's own window
                        // identity, its surface attachment point, and its
                        // renderer state, so a mismatch is visible in a dogfood
                        // log instead of hidden behind an assumed field.
                        crate::logging::info(|| {
                            format!(
                                "bitty: window registered id={} handle={} surface={} state={} painted={} windows={:?} active={:?} window_surfaces=[{}]",
                                row.id.get(),
                                row.handle.id().get(),
                                row.surface.is_some(),
                                row.state.label(),
                                attached,
                                self.windows.ids(),
                                self.windows.active(),
                                self.runtime.borrow().window_surface_summary()
                            )
                        });
                    }
                }
                Err(error) => {
                    crate::logging::warn(|| {
                        format!(
                            "warning: new_window refused ({error}) — registry unchanged windows={}",
                            self.windows.len()
                        )
                    });
                    self.pending_new_windows = 0;
                    break;
                }
            }
        }
        admitted
    }

    /// Attributes one window event and contains it when it belongs to a
    /// registered secondary window (bitty#1765, slice 1).
    ///
    /// Returns `true` when the event was contained and the caller must stop
    /// handling it. An empty registry (a headless run) and an identity this
    /// process never admitted return `false`, so the single-window path stays
    /// byte-identical to before this slice.
    ///
    /// bitty#1765 (slice 3): the same pass moves window focus when the event
    /// *is* a focus edge. Only `Focused` events do — a key press, a resize or
    /// an occlusion edge names the window that produced it and updates event
    /// attribution instead, so a background window's traffic can never claim
    /// focus.
    fn contain_if_secondary(&mut self, id: WindowId, kind: &WindowEventKind) -> bool {
        if self.windows.is_empty() {
            return false;
        }
        self.track_window_focus(id, kind);
        match self.windows.target(id) {
            EventTarget::Primary => {
                self.windows.set_active(id);
                // bitty#1765 (slice 4): a close of the *primary* window while
                // another window survives destroys only that window. The first
                // survivor takes the primary role over in one step — its
                // surface becomes the primary surface, the app's window state
                // moves to it — and the instance keeps running. When no
                // survivor can take the surface over (the off-thread Wayland
                // presenter owns it), the close is declined loudly instead of
                // terminating an instance the user still has a window in.
                if is_window_close(kind) && self.close_registered_window(id, kind) {
                    return true;
                }
                false
            }
            EventTarget::Secondary => {
                self.windows.set_active(id);
                // Another window's traffic must never starve the primary's
                // PTY: drain before containing the event.
                self.watchdog_phase(Phase::PtyPump);
                self.poll_pty_pump();
                self.contain_secondary_window_event(id, kind);
                true
            }
            EventTarget::Untracked => false,
        }
    }

    /// Applies a close event that belongs to a registered window (bitty#1765,
    /// slice 4).
    ///
    /// Returns `true` when the close was applied to that one window (the event
    /// is consumed), `false` when the event must keep its pre-multi-window
    /// meaning: the last registered window keeps the instance exit path, and an
    /// unregistered identity was never this registry's to close.
    ///
    /// Ordering is the surface lifetime contract: the window's swap chain is
    /// released first, then the registry row is removed and its last handle
    /// dropped, which is what destroys the OS window. Closing one window never
    /// touches another window's surface — a surviving primary keeps painting,
    /// and a promoted survivor's own already-configured swap chain is *moved*
    /// into the primary role rather than re-created.
    fn close_registered_window(&mut self, id: WindowId, kind: &WindowEventKind) -> bool {
        let decision = self.windows.close_decision(id);
        if decision != CloseDecision::WindowOnly {
            crate::logging::info(|| {
                format!(
                    "bitty: window close {kind:?} id={} decision={decision:?} -> existing instance path windows={:?}",
                    id.get(),
                    self.windows.ids()
                )
            });
            return false;
        }
        if self.windows.primary() == Some(id) {
            let Some(survivor) = self
                .windows
                .ids()
                .into_iter()
                .find(|candidate| *candidate != id)
            else {
                // Two rows exist, so this is unreachable; refusing is still the
                // only safe answer (never exit with a window still open).
                return true;
            };
            if !self.promote_primary_window(survivor) {
                let remaining = self.windows.len() - 1;
                crate::logging::warn(|| {
                    format!(
                        "warning: close of window {} deferred — no survivor can take the primary surface over ({} other window(s) remain); instance stays up windows={:?}",
                        id.get(),
                        remaining,
                        self.windows.ids()
                    )
                });
                eprintln!(
                    "bitty: window {} stays open — promoting a survivor to the primary surface is refused on this backend; close the other windows first",
                    id.get()
                );
                return true;
            }
        }
        // The closed window's own swap chain (a no-op when it was the primary:
        // its surface was replaced by the promoted one).
        let released = self.runtime.borrow_mut().release_window_surface(id);
        let Some(closed) = self.windows.close(id) else {
            return true;
        };
        self.deferred_window_surfaces
            .retain(|pending| *pending != id);
        crate::logging::info(|| {
            format!(
                "bitty: window closed id={} kind={kind:?} decision={:?} surface_released={released} row_state={} promoted={:?} windows={:?} focused={:?} admitted={} removed={} window_surfaces=[{}]",
                closed.row.id.get(),
                closed.decision,
                closed.row.state.label(),
                closed.promoted,
                self.windows.ids(),
                self.windows.focused(),
                self.windows.admitted(),
                self.windows.removed(),
                self.runtime.borrow().window_surface_summary()
            )
        });
        // Dropping the row releases the last handle to that window, so the OS
        // window goes away here and nowhere else.
        drop(closed);
        true
    }

    /// Hands the primary role to a surviving window (bitty#1765, slice 4).
    ///
    /// The survivor's already-configured surface moves into the primary role
    /// ([`Runtime::promote_window_surface`]) and every piece of app state that
    /// is bound to *one* window follows it: the platform handle, the window
    /// identity, the OS title/cursor sinks, the IME opt-in, and the per-window
    /// caches that must be re-applied to the new window.
    ///
    /// Returns `false` and changes nothing when the runtime refuses: the
    /// survivor has no attached surface (its attach was refused or deferred) or
    /// the off-thread presenter owns the primary surface. A refused promotion
    /// leaves the instance exactly as it was.
    fn promote_primary_window(&mut self, survivor: WindowId) -> bool {
        let Some(handle) = self.windows.get(survivor).map(|row| row.handle.clone()) else {
            return false;
        };
        if self
            .windows
            .get(survivor)
            .is_none_or(|row| row.surface.is_none())
        {
            return false;
        }
        let scrutinee = self.runtime.borrow_mut().promote_window_surface(survivor);
        if let Err(error) = scrutinee {
            crate::logging::warn(|| {
                format!(
                    "warning: window {} cannot take the primary surface over ({error})",
                    survivor.get()
                )
            });
            return false;
        }
        // The promoted window is the one the hot path addresses from now on.
        handle.set_ime_allowed(true);
        let active_titlebar_colors = self.active_titlebar_colors();
        handle.set_titlebar_colors(active_titlebar_colors);
        self.window.handle = Some(handle.clone());
        self.window.id = Some(survivor);
        self.window.os_title_sink = Some(Box::new(handle.clone()));
        self.window.os_cursor_sink = Some(Box::new(handle));
        // Per-window caches described the window that just closed; clearing
        // them makes the next title/cursor/IME/titlebar sync update every
        // surviving window (not only the newly promoted handle).
        self.window.ime_cursor_area = None;
        self.window.last_applied_title = None;
        self.window.last_applied_cursor = None;
        self.window.last_applied_titlebar_colors = None;
        self.windows.mark_attached(survivor);
        self.deferred_window_surfaces
            .retain(|pending| *pending != survivor);
        // The survivor is on screen now: the closed window may have left the
        // process-wide visibility gate closed.
        self.set_surface_gate(true, "promoted");
        crate::logging::info(|| {
            format!(
                "bitty: window {} promoted to primary windows={:?} window_surfaces=[{}]",
                survivor.get(),
                self.windows.ids(),
                self.runtime.borrow().window_surface_summary()
            )
        });
        true
    }

    /// Releases every registered window's presentation surface and destroys the
    /// windows, in registry order (bitty#1765, slice 4).
    ///
    /// Every instance-exit path calls this before `Runtime::shutdown`, so an
    /// orderly exit drops each swap chain exactly once, in registry order, and
    /// only then the OS windows — a surface must not outlive the window it was
    /// created from. The primary surface is released the same way, through
    /// [`Runtime::detach_gpu`], while its window is still alive.
    ///
    /// Returns the number of secondary surfaces released.
    pub(crate) fn teardown_windows(&mut self) -> usize {
        let rows = self.windows.drain();
        self.deferred_window_surfaces.clear();
        if rows.is_empty() && self.window.handle.is_none() {
            return 0;
        }
        let mut released = 0usize;
        let mut ids = Vec::with_capacity(rows.len());
        for row in &rows {
            if self.runtime.borrow_mut().release_window_surface(row.id) {
                released += 1;
            }
            ids.push(row.id.get());
        }
        let primary_released = if self.runtime.borrow().has_gpu() {
            self.runtime.borrow_mut().detach_gpu();
            true
        } else {
            false
        };
        let ledger = self.runtime.borrow().window_surface_ledger();
        crate::logging::info(|| {
            format!(
                "bitty: window teardown ids={ids:?} surfaces_released={released} primary_surface_released={primary_released} admitted={} removed={} created={} released={} live={} window_surfaces=[{}]",
                self.windows.admitted(),
                self.windows.removed(),
                ledger.created(),
                ledger.released(),
                ledger.live(),
                self.runtime.borrow().window_surface_summary()
            )
        });
        // Dropping the rows destroys the secondary OS windows; clearing the
        // handle destroys the primary one.
        drop(rows);
        self.window.handle = None;
        self.window.os_title_sink = None;
        self.window.os_cursor_sink = None;
        released
    }

    /// Applies one platform event to the focused-window record (bitty#1765,
    /// slice 3).
    ///
    /// `Focused(true)` focuses that registered window; `Focused(false)` clears
    /// focus only when it names the window currently focused, so a late blur
    /// from the previously focused window can never clear a newer focus. Every
    /// other kind is attribution, not focus.
    fn track_window_focus(&mut self, id: WindowId, kind: &WindowEventKind) {
        match crate::window_registry::focus_edge(kind) {
            Some(true) => {
                // A focus edge naming an identity this process never admitted
                // changes nothing: the registry refuses it.
                if !self.windows.focus(id) {
                    return;
                }
                crate::logging::info(|| {
                    format!(
                        "bitty: window focus -> {} windows={:?}",
                        id.get(),
                        self.windows.ids()
                    )
                });
            }
            Some(false) => {
                if !self.windows.blur(id) {
                    return;
                }
                crate::logging::info(|| {
                    format!(
                        "bitty: window focus cleared by {} (no window focused)",
                        id.get()
                    )
                });
            }
            None => {}
        }
    }

    /// The window a focus-sensitive, window-scoped command targets
    /// (bitty#1765, slice 3).
    ///
    /// The focused window; when the user moved to another application (no
    /// window focused) the first registered one; with no registered window (a
    /// headless run) the startup window's identity, which is `None` until a
    /// window is created. It never returns an unregistered identity.
    pub(crate) fn focused_window(&self) -> Option<WindowId> {
        self.windows
            .focused()
            .or_else(|| self.windows.primary())
            .or(self.window.id)
    }

    /// Contains one event that belongs to a registered secondary window
    /// (bitty#1765).
    ///
    /// A close request closes exactly that window: its presentation surface is
    /// released first (the swap chain must outlive nothing but its window), then
    /// removing the row releases the last handle, so the OS window goes away
    /// without touching the primary's close gate or the process exit path.
    /// `Closed` (the platform reporting that window already gone) runs the same
    /// bookkeeping, so a destroyed window never leaves a registry row behind.
    ///
    /// A size change is the one other kind that is *acted* on rather than
    /// dropped: a secondary window owns a surface of its own, so its
    /// `Resized`/`ScaleFactorChanged` reconfigures that surface at the window's
    /// own physical size (bitty#1765, slice 2). Every remaining kind is recorded
    /// loudly and dropped — a secondary window still has no focus tree, PTY or
    /// IME session of its own, so forwarding its event would mutate the
    /// primary's state.
    fn contain_secondary_window_event(&mut self, id: WindowId, kind: &WindowEventKind) {
        if is_window_close(kind) {
            // bitty#1765 (slice 4): one close path for every registered window.
            // It releases that window's surface, removes its row, and drops the
            // last handle — never the primary's surface, never the process.
            self.close_registered_window(id, kind);
            return;
        }
        match kind {
            WindowEventKind::Resized(_) | WindowEventKind::ScaleFactorChanged(_) => {
                self.refresh_secondary_window_surface(id);
                return;
            }
            _ => {}
        }
        crate::logging::info(|| {
            format!(
                "bitty: secondary window event contained id={} kind={kind:?} (no per-window routing yet)",
                id.get()
            )
        });
    }

    /// Gives a newly admitted secondary window a real presentation surface
    /// (bitty#1765, slice 2).
    ///
    /// The runtime creates the surface through the process's own GPU context
    /// (one instance/device, one more swap chain) and configures it at the
    /// window's current physical size and the window's opacity; success flips
    /// the registry row to [`SurfaceState::Attached`], so a row never claims a
    /// surface that does not exist. Every refusal is typed, logged once, and
    /// leaves the row `Unattached` — the window keeps existing and stays
    /// contained, it just does not paint.
    ///
    /// A window that reports no size yet (created before the compositor sized
    /// it) is *deferred*, not refused: the first `Resized` with a non-zero size
    /// retries exactly once (see
    /// [`Self::refresh_secondary_window_surface`]), so the deferral cannot turn
    /// every later resize into another attach attempt.
    ///
    /// Returns whether the window now has a surface.
    fn attach_secondary_surface(&mut self, id: WindowId, target: &SurfaceTarget) -> bool {
        let inner = target.inner_size();
        if inner.width() == 0 || inner.height() == 0 {
            if !self.deferred_window_surfaces.contains(&id) {
                self.deferred_window_surfaces.push(id);
            }
            crate::logging::info(|| {
                format!(
                    "bitty: secondary window surface deferred id={} (zero-size window; retried on first resize)",
                    id.get()
                )
            });
            return false;
        }
        self.deferred_window_surfaces
            .retain(|pending| *pending != id);
        let scrutinee =
            self.runtime
                .borrow_mut()
                .attach_window_surface(id, target, inner, self.window.opacity);
        match scrutinee {
            Ok(()) => {
                self.windows.mark_attached(id);
                crate::logging::info(|| {
                    format!(
                        "bitty: secondary window surface attached id={} extent={}x{} opacity={:.3} window_surfaces=[{}]",
                        id.get(),
                        inner.width(),
                        inner.height(),
                        bitty_platform::sanitize_opacity(self.window.opacity),
                        self.runtime.borrow().window_surface_summary()
                    )
                });
                true
            }
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "warning: secondary window paints nothing id={} ({error}) — window kept, no surface",
                        id.get()
                    )
                });
                false
            }
        }
    }

    /// Re-reads a secondary window's size and either attaches its deferred
    /// surface or reconfigures the one it has (bitty#1765, slice 2).
    ///
    /// The size is re-read from the window's [`SurfaceTarget`] rather than
    /// taken from the event payload: a `ScaleFactorChanged` carries no size at
    /// all (winit 0.30 dropped the negotiation hook), and the platform's own
    /// contract is to read the current physical size instead of caching it.
    fn refresh_secondary_window_surface(&mut self, id: WindowId) {
        let Some(target) = self.windows.get(id).and_then(|row| row.surface.clone()) else {
            return;
        };
        let inner = target.inner_size();
        if self.deferred_window_surfaces.contains(&id) {
            if inner.width() > 0 && inner.height() > 0 {
                self.attach_secondary_surface(id, &target);
            }
            return;
        }
        let scrutinee = self.runtime.borrow_mut().resize_window_surface(id, inner);
        match scrutinee {
            Ok(()) => {
                crate::logging::info(|| {
                    format!(
                        "bitty: secondary window surface reconfigured id={} extent={}x{} window_surfaces=[{}]",
                        id.get(),
                        inner.width(),
                        inner.height(),
                        self.runtime.borrow().window_surface_summary()
                    )
                });
            }
            Err(error) => {
                crate::logging::warn(|| {
                    format!(
                        "warning: secondary window surface not reconfigured id={} ({error})",
                        id.get()
                    )
                });
            }
        }
    }

    /// Reports secondary-window surfaces the runtime released because they
    /// refused a frame (bitty#1765, slice 2).
    ///
    /// Called once per tick; the comparison against the last reported count
    /// keeps this silent on the steady path (no drop, no log, no formatting).
    fn report_window_surface_drops(&mut self) {
        let drops = self.runtime.borrow().window_surface_drops();
        if drops == self.window_surface_drops_logged {
            return;
        }
        let new_drops = drops.saturating_sub(self.window_surface_drops_logged);
        self.window_surface_drops_logged = drops;
        crate::logging::warn(|| {
            format!(
                "warning: {new_drops} secondary window surface(s) released after refusing a frame; remaining window_surfaces=[{}]",
                self.runtime.borrow().window_surface_summary()
            )
        });
    }

    /// Attempts to attach a real GPU surface after window creation (single-window slice).
    pub(crate) fn try_attach_gpu(&mut self, handle: &WindowHandle) {
        // Do not re-attach if already has GPU
        if self.runtime.borrow().has_gpu() {
            return;
        }
        let target = handle.surface_target();
        let inner = target.inner_size();
        // Only attempt GPU when we have a non-zero physical size
        if inner.width() == 0 || inner.height() == 0 {
            crate::logging::info(|| String::from("bitty: gpu attach skipped (zero-size surface)"));
            return;
        }
        // CTX-0142: adopt the live DPI scale at attach (the compositor may
        // have delivered fractional scale before this point while winit still
        // reported 1.0): rescale renderer font/atlas to scaled cells and
        // derive the grid from the physical inner_size — never the logical
        // size path (the suspected original sin behind #232).
        let scale = target.scale_factor().get();
        self.runtime
            .borrow_mut()
            .apply_dpi_scale(scale, Some(inner));
        let snap = self.runtime.borrow().snapshot();
        // Issue #1799: report the Windows WGL backend fallback reason before
        // touching the driver — when the guard excluded GL, `GpuContext`
        // never starts the overflow-prone `wgpu-hal` WGL init thread and
        // falls through to DX12/Vulkan instead.
        let (_backends, backend_selection) = select_instance_backends();
        if let Some(note) = backend_selection.log_note() {
            crate::logging::info(|| format!("bitty: gpu backend fallback ({note})"));
        }
        // bitty#2830: only Wayland has the explicit-sync swapchain whose
        // acquire can park the caller in `drm_syncobj_timeline_wait_ioctl`
        // until the compositor next samples the surface. Every other display
        // server (and headless attach) keeps the synchronous present path.
        let off_thread_present = target.display_server().is_wayland();
        match pollster::block_on(GpuContext::initialize_for_surface(&target)) {
            Ok(gpu) => match gpu.create_surface(&target) {
                Ok(surface) => {
                    let extent = PhysicalSize::new(inner.width(), inner.height());
                    // Configure surface with current extent (bounded, validated)
                    // and the effective window opacity (CTX-0290): the
                    // renderer scales its premultiplied output so the
                    // compositor can blend the window at `window.opacity`.
                    match surface.configure_with_opacity(&gpu, extent, self.window.opacity) {
                        Ok(()) => {
                            if self.window.opacity < 1.0 && !surface.opacity_alpha_supported() {
                                crate::logging::warn(|| {
                                    format!(
                                        "bitty: window.opacity={:.3} unsupported on this GPU surface (no premultiplied alpha mode) — staying opaque",
                                        bitty_platform::sanitize_opacity(self.window.opacity)
                                    )
                                });
                            }
                            let attached = if off_thread_present {
                                // Ownership of the surface and GPU context
                                // moves to the `bitty-present` worker.
                                let scrutinee = self.runtime.borrow_mut().attach_gpu_async(
                                    gpu,
                                    surface,
                                    target.clone(),
                                    extent,
                                    self.window.opacity,
                                );
                                match scrutinee {
                                    Ok(()) => true,
                                    Err(err) => {
                                        crate::logging::warn(|| {
                                            format!(
                                                "bitty: off-thread presenter attach failed ({err}) — staying headless"
                                            )
                                        });
                                        false
                                    }
                                }
                            } else {
                                self.runtime.borrow_mut().attach_gpu(gpu, surface);
                                true
                            };
                            if attached {
                                crate::logging::info(|| {
                                    format!(
                                        "bitty: gpu attached (extent={}x{} scale={scale} dpi={} grid={}x{} text_stack={} presentation={})",
                                        extent.width(),
                                        extent.height(),
                                        self.runtime.borrow().dpi_scale(),
                                        snap.width,
                                        snap.height,
                                        self.runtime.borrow().text_stack(),
                                        if off_thread_present {
                                            "off-thread"
                                        } else {
                                            "synchronous"
                                        }
                                    )
                                });
                            }
                        }
                        Err(err) => {
                            crate::logging::warn(|| {
                                format!(
                                    "bitty: gpu surface configure failed ({err}) — staying headless"
                                )
                            });
                        }
                    }
                }
                Err(err) => {
                    crate::logging::warn(|| {
                        format!("bitty: gpu surface creation failed ({err}) — staying headless")
                    });
                }
            },
            Err(err) => {
                crate::logging::warn(|| {
                    format!("bitty: gpu initialize failed ({err}) — staying headless (CI fallback)")
                });
            }
        }
    }
}

// Chrome-key cluster lives in `chrome_keys` (CTX-0233 pure move:
// `is_modifier_key`, `track_app_modifiers`, `clear_app_modifiers_on_focus`,
// `key_ref_from_event`, split/layout-surgery helpers).
/// Chrome actions live in [`crate::chrome_keys`] (CTX-0233 pure move).
/// Chrome intercept lives in [`crate::chrome_keys`] (CTX-0233 pure move).
impl AppHandler for TerminalApp {
    fn set_event_waker(&mut self, waker: EventWaker) {
        // Bridge the platform proxy into the runtime's bounded wakeup pump:
        // the forwarder thread owns its clone and wakes once per readability
        // signal (plus once on EOF). `Mutex` keeps the closure `Send + Sync`
        // even if the proxy is only `Send`.
        let shared = std::sync::Arc::new(std::sync::Mutex::new(waker));
        // bitty#2830: a presenter ack must wake the loop immediately so the
        // committed frame is observed (and the next frame built) without
        // waiting for an unrelated event or the bounded stuck wake.
        let shared_present = std::sync::Arc::clone(&shared);
        let present_wake: bitty_render::present::PresentWake = std::sync::Arc::new(move || {
            if let Ok(w) = shared_present.lock() {
                w.wake_pty();
            }
        });
        self.runtime
            .borrow_mut()
            .set_present_waker(Some(present_wake));
        let shared_pty = std::sync::Arc::clone(&shared);
        let pty_waker: bitty_runtime::PtyWaker = std::sync::Arc::new(move || {
            if let Ok(w) = shared_pty.lock() {
                w.wake_pty();
            }
        });
        self.runtime.borrow_mut().set_pty_waker(pty_waker);
        // CTX-0235: wake the same event loop when an IPC control action is
        // enqueued, so an idle window (`ControlFlow::Wait`, no PTY damage)
        // drains the control queue promptly instead of letting every verb
        // time out. The wakeup reuses the PTY-readability signal because
        // that arm already drains the control queue first via `drive_tick`;
        // it grants nothing — `drain_global_control_queue` re-authorizes
        // every action against the servo scopes before applying.
        if let Ok(w) = shared.lock() {
            let control_proxy = w.clone();
            let wake: bitty_ipc::ctl::ControlWaker = std::sync::Arc::new(move || {
                control_proxy.wake_pty();
            });
            // bitty#1765 (slice 5): the `bitty ctl window new` lane rides the
            // same proxy, because the app services that lane on the same
            // platform turn that drains the control queue. The lane grants
            // nothing: the servo handler authorizes `view.manage` against the
            // live connection before a request is ever offered.
            crate::ctl::new_window::set_waker(Some(std::sync::Arc::clone(&wake)));
            // CTX-1836 (bitty#3169): the `bitty ctl tab …` lane rides the same
            // proxy for the same reason — the app services it on the turn that
            // drains the control queue. The lane grants nothing: the servo
            // handler authorizes `view.manage` against the live connection.
            crate::ctl::tab::set_waker(wake.clone());
            // bitty#2388 (CTX-1913): the `bitty ctl panel present|release`
            // lane rides the same proxy too — same servicing turn, same
            // authorization shape, and it grants nothing.
            crate::ctl::panel_content::set_waker(wake.clone());
            bitty_ipc::ctl::set_control_waker(Some(wake));
        }
        crate::logging::info(|| String::from("bitty: pty wakeup armed (event-loop proxy)"));
    }

    fn handle_event(&mut self, ctx: &mut EventContext<'_>, event: PlatformEvent) {
        // Issue #2483: mark the event as active before any routing so a stall
        // in this handler names the loop, not the previous idle state.
        self.watchdog_phase(Phase::Event);
        self.handle_event_inner(ctx, event);
    }
}

/// Issue #2570 instrumented triage: the Wayland occlusion-signal deficit.
///
/// Stock winit 0.30.13 never maps the xdg `suspended` toplevel state to the
/// `Suspended` lifecycle or an `Occluded` window event, so the surface
/// visibility gate had no native signal source on the platform #2570
/// reproduces on. CTX-1605 vendors that exact release with the upstream #4710
/// backport, which adds the Wayland `Occluded` edge; the line stays because a
/// compositor that never sets the v6 `suspended` state still leaves the gate on
/// the synthetic probe. Logged once per process so a dogfood log records what
/// the gate is fed on that session.
static OCCLUSION_AWARENESS_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn log_occlusion_awareness_once() {
    if OCCLUSION_AWARENESS_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    eprintln!(
        "bitty: [issue #2570 triage] Wayland session: the vendored winit 0.30.13 carries the upstream #4710 backport, so the surface-visibility gate consumes native `Occluded` edges from the xdg-shell v6 `suspended` state (observed on Hyprland 0.56.2 during a workspace switch-away); compositors that never set `suspended` fall back to the synthetic redraw-starvation probe, which stays silent when the compositor keeps serving frame callbacks to a suspended surface; transition lines need --log-level info (or BITTY_LOG=info), and set BITTY_HANG_WATCHDOG=1 to capture the next stall with thread and surface evidence"
    );
}

impl TerminalApp {
    /// Event-handler body; the `AppHandler` wrapper owns the watchdog mark.
    fn handle_event_inner(&mut self, ctx: &mut EventContext<'_>, event: PlatformEvent) {
        // bitty#1765 (slice 1): attribute the event to the window it names and
        // contain anything that belongs to a registered *secondary* window.
        //
        // The process still owns one renderer, one focus tree, one PTY and one
        // visibility gate, so a secondary window's traffic must not reach the
        // primary's lifecycle or chrome handling: an `Occluded(true)` from the
        // blank second window would close the primary's surface gate, and a
        // chord typed there would split the primary's layout. Until per-window
        // routing lands the event is dropped after attribution — except a
        // close request, which closes that window by releasing its row.
        if let PlatformEvent::Window { window_id, kind } = &event {
            if self.contain_if_secondary(*window_id, kind) {
                return;
            }
        }
        // Issue #2570: record the last window/surface lifecycle event so a
        // crash report names what the surface was doing. One relaxed atomic
        // store per window event when crash capture is enabled.
        match &event {
            PlatformEvent::Resumed => {
                crash_report::lifecycle(crash_report::Lifecycle::Resumed);
                // Issue #2570: record the occlusion-signal deficit once on
                // the first Wayland delivery, not only when an Occluded edge
                // arrives (Hyprland never delivers one, so the old
                // report-on-edge placement stayed silent exactly where the
                // gate is blind).
                log_occlusion_awareness_once();
                // Issue #2589: a Wayland shell surface re-maps (a Hyprland
                // workspace switch-back). The reveal never presents here:
                // the runtime re-queues one full-redraw next-frame task, so
                // the buffer present (and any failure retry) runs on its own
                // later loop turn, off this transition.
                self.set_surface_gate(true, "resumed");
            }
            PlatformEvent::Suspended => {
                crash_report::lifecycle(crash_report::Lifecycle::Suspended);
                // Issue #2589 / #2570: the workspace switch-away unmaps the
                // Wayland surface; the compositor may stop releasing swap-
                // chain buffers, so presentation must not touch the surface
                // until it re-maps. Cancels the queued frame into retained
                // damage instead of acquiring.
                self.set_surface_gate(false, "suspended");
            }
            PlatformEvent::Window { kind, .. } => match kind {
                WindowEventKind::Resized(_) => {
                    crash_report::lifecycle(crash_report::Lifecycle::Resized);
                }
                WindowEventKind::ScaleFactorChanged(_) => {
                    crash_report::lifecycle(crash_report::Lifecycle::ScaleChanged);
                }
                WindowEventKind::Focused(true) => {
                    crash_report::lifecycle(crash_report::Lifecycle::Focused);
                    log_window_focus(true);
                }
                WindowEventKind::Focused(false) => {
                    crash_report::lifecycle(crash_report::Lifecycle::Unfocused);
                    log_window_focus(false);
                }
                WindowEventKind::CloseRequested => {
                    crash_report::lifecycle(crash_report::Lifecycle::CloseRequested);
                }
                WindowEventKind::Closed => {
                    crash_report::lifecycle(crash_report::Lifecycle::Closed);
                }
                WindowEventKind::Occluded(true) => {
                    // Issue #2570 follow-up: occlusion detected (the Wayland
                    // synthetic starve edge or native X11/iOS delivery).
                    log_occlusion_awareness_once();
                    crash_report::lifecycle(crash_report::Lifecycle::Occluded);
                    // Same contract as `Suspended`: presentation must not
                    // touch the surface while occluded; the cancel + retain
                    // behavior lives in `set_surface_visibility_at`.
                    self.set_surface_gate(false, "occluded");
                }
                WindowEventKind::Occluded(false) => {
                    // Issue #2570 follow-up: one re-shown surface must record
                    // one `Revealed`. A `Resized`/focus-driven synthetic
                    // reveal can run ahead of the native `Occluded(false)`
                    // winit delivers for the same transition, so the lifecycle
                    // mark follows the gate transition (the same condition
                    // `set_surface_gate` uses) instead of the edge count.
                    if !self.runtime.borrow().is_surface_visible() {
                        crash_report::lifecycle(crash_report::Lifecycle::Revealed);
                    }
                    // Same contract as `Resumed`: re-queue on full redraw
                    // off this transition; the runtime does the requeue.
                    self.set_surface_gate(true, "revealed");
                }
                _ => {}
            },
            _ => {}
        }
        // bitty#3023: a delivered input event is proof the compositor has the
        // surface mapped and focused, and on a Hyprland workspace return it is
        // the *only* proof (no `Suspended`/`Occluded(false)`/focus edge, and
        // no frame callback while the gate is closed). Reopen before the
        // intercept or the runtime consumes the event, so the from-truth frame
        // it produces is presented instead of retained. A wake (timer, PTY,
        // IPC) is deliberately not in this set: only input the compositor
        // could not deliver to a suspended surface may open the gate.
        if let PlatformEvent::Window { kind, .. } = &event {
            if is_input_visibility_proof(kind) {
                self.reveal_surface_from_input();
            }
        }
        // Bounded PTY pump: drain before handling the event so fresh bytes are
        // visible to the state machine before the tick.
        self.watchdog_phase(Phase::PtyPump);
        self.poll_pty_pump();

        // CTX-0943 (CodeRabbit PR #1643): expire captures before routing so
        // input arriving after the deadline falls through to the terminal
        // instead of being queued by a stale `is_active` check.
        self.expire_overlay_captures();

        // bitty#1765 (slice 1): a Core `new_window` command is performed here,
        // on a turn that owns the platform context — never inside the key or
        // command that asked for it. One integer compare when nothing is
        // latched.
        self.service_new_window_requests(ctx);

        // CTX-1836 (bitty#3169): a waiting `bitty ctl tab …` request runs the
        // Core tab verb through the runtime's validated commit path on this
        // turn. One atomic load when nothing is parked.
        if crate::ctl::tab::is_pending() {
            self.service_tab_requests();
        }

        // bitty#2388 (CTX-1913): a waiting `bitty ctl panel present|release`
        // request runs the debug pair through the control apply on this
        // turn. One atomic load when nothing is parked.
        if crate::ctl::panel_content::is_pending() {
            self.service_panel_content_requests();
        }

        // Issue #1356 / #1541: reap exited child processes across primary and
        // split pane sessions. When a split child exits, its pane is closed
        // and its sibling promoted. When the last child exits, the session
        // closes cleanly.
        self.watchdog_phase(Phase::Reap);
        if self.reap_exited_shells() == ShellExitOutcome::AppExiting {
            self.save_session_best_effort("shell-exit");
            self.teardown_windows();
            self.shutdown_runtime();
            crash_report::record_exit(crash_report::ExitReason::ShellExit);
            ctx.exit();
            return;
        }

        // CTX-0153 single-owner intercept with CTX-0275 explicit dispatch
        // priority (see `intercept_chrome_key` / `DispatchPriority`):
        // emergency/reserved > active overlay-modal > user-defined keymap >
        // plugin (inert, deny-by-default) > terminal encoding. A consumed
        // event never reaches `Runtime`.
        if let PlatformEvent::Window { window_id: _, kind } = &event {
            self.watchdog_phase(Phase::ChromeIntercept);
            if self.intercept_chrome_key(kind) {
                // Issue #1783: a last-pane `close_view` that confirms the
                // window-close gate requests exit here (single exit owner:
                // save + shutdown + `ctx.exit()`, like the OS close path).
                if self.take_chrome_exit_request() {
                    crate::logging::info(|| {
                        "bitty: exit requested (last-pane close_view confirmed)".to_string()
                    });
                    self.save_session_best_effort("close-view");
                    self.teardown_windows();
                    self.shutdown_runtime();
                    crash_report::record_exit(crash_report::ExitReason::CloseView);
                    ctx.exit();
                }
                return;
            }
        }

        // CTX-0943: while a transient capture holds, route key/IME/pointer
        // fall-through into the capture queue. A captured event never
        // reaches `Runtime`, so no PTY bytes and no terminal mutation occur;
        // with no capture active this is a single bool check per event.
        if let PlatformEvent::Window { window_id: _, kind } = &event {
            if self.capture_fallthrough_input(kind) {
                return;
            }
            if self.route_focused_plugin_panel_input(kind) {
                return;
            }
        }

        // Shutdown handling: PlatformEvent::Exiting or CloseRequested/Closed
        // ask the handler to exit the loop.
        //
        // CTX-0186: snapshot the paste-dialog state before routing so the
        // right/middle-click, Esc-cancel, and Enter-confirm (CTX-1372) paths
        // can report loudly afterwards (a gated paste is never silent).
        let paste_probe = match &event {
            PlatformEvent::Window { window_id: _, kind } => match kind {
                WindowEventKind::MouseInput(mouse)
                    if mouse.state == PressState::Pressed
                        && matches!(mouse.button, MouseButton::Right | MouseButton::Middle) =>
                {
                    Some((
                        "mouse",
                        self.runtime.borrow().has_pending_paste(),
                        self.runtime.borrow().pending_input_len(),
                    ))
                }
                WindowEventKind::KeyboardInput(key)
                    if key.state == PressState::Pressed
                        && matches!(
                            &key.logical_key,
                            LogicalKey::Named(NamedKey::Escape | NamedKey::Enter)
                        ) =>
                {
                    let kind = if matches!(&key.logical_key, LogicalKey::Named(NamedKey::Escape)) {
                        "esc"
                    } else {
                        "enter"
                    };
                    Some((
                        kind,
                        self.runtime.borrow().has_pending_paste(),
                        self.runtime.borrow().pending_input_len(),
                    ))
                }
                _ => None,
            },
            _ => None,
        };
        self.watchdog_phase(Phase::RouteEvent);
        let should_exit = self
            .runtime
            .borrow_mut()
            .handle_platform_event(event.clone());
        if should_exit {
            crate::logging::info(|| format!("bitty: exit requested ({event:?})"));
            self.watchdog_phase(Phase::Shutdown);
            self.save_session_best_effort("exit");
            self.teardown_windows();
            self.shutdown_runtime();
            let reason = match &event {
                PlatformEvent::Window {
                    kind: WindowEventKind::CloseRequested | WindowEventKind::Closed,
                    ..
                } => crash_report::ExitReason::WindowClose,
                _ => crash_report::ExitReason::RouteEvent,
            };
            crash_report::record_exit(reason);
            ctx.exit();
            return;
        }
        // Issue #2474: a non-captured right/middle press queues the configured
        // `mouse.right` / `mouse.middle` action in the runtime. Run it through
        // the same chrome dispatcher as a bound keymap (single action
        // vocabulary, no parallel mouse table). Defaults are inert for right
        // and primary-paste for middle; a mouse-capturing pane returned
        // protocol bytes from `handle_platform_event` and queued nothing.
        if self.dispatch_pending_mouse_action() {
            crate::logging::info(|| "bitty: exit requested (mouse chrome action)".to_string());
            self.save_session_best_effort("mouse-action");
            self.teardown_windows();
            self.shutdown_runtime();
            crash_report::record_exit(crash_report::ExitReason::MouseAction);
            ctx.exit();
            return;
        }
        // CTX-0577 (M1-17): the live hyperlink click-to-open consumer
        // (OSC 8 in #1759, plaintext in #1760 share one gesture pipeline).
        // A primary mouse release over a safe link mints a single-use
        // gesture; consume it here through the runtime opener seam so the
        // authorized URI is actually opened (not parse-only). Fail-closed:
        // anything without a gesture, or outside the scheme allowlist, is
        // refused and counted inside the runtime.
        // CTX-0943: while a focusable overlay capture holds, the modal owns
        // all input — drop (never open) a minted URL gesture so a
        // Ctrl+release over a URL beneath the modal cannot escape it.
        if self.runtime.borrow().has_pending_hyperlink_activation() {
            if self.overlay_capture_active() {
                let _ = self
                    .runtime
                    .borrow_mut()
                    .drop_pending_hyperlink_activation();
            } else {
                self.activate_pending_hyperlink_now();
            }
        }
        // Issues #1759/#1760/#1762: hover-vs-`OSC 22` precedence — either
        // hyperlink hover (OSC 8 or Ctrl-gated plaintext) wins `Pointer`,
        // else the focused pane's `OSC 22` shape, else `Default`.
        // Change-gated inside, so steady hover costs no OS call.
        self.sync_cursor_icon();
        // CTX-1332 (issue #2213, P0-AC-015): Core-routed plugin band clicks
        // (CTX-0946 C1) and scrolls (CTX-1190 / #2008) are queued by the
        // runtime here but deliberately NOT dispatched from this input
        // callback. Routing already resolved the band owner and declared
        // command into the runtime's bounded, fail-closed queues; the owning
        // plugin VM is entered only by the exclusive cold pump
        // ([`Self::pump_cold_commands`], called from the `AboutToWait` arm).
        // This keeps the input hot path free of synchronous owning-VM
        // execution: the invariant issue #2213 flags.
        // CTX-0370: a window-close request that did not exit armed a bounded
        // confirmation (or was superseded by one); report it loudly so the
        // pending gate is never silent in the log. `AboutToWait` presents the
        // overlay pill from `pending_full_redraw`.
        if matches!(
            &event,
            PlatformEvent::Window {
                window_id: _,
                kind: WindowEventKind::CloseRequested,
            }
        ) {
            let scrutinee = self.runtime.borrow().close_confirm_banner_text();
            if let Some(summary) = scrutinee {
                eprintln!("bitty: window close PENDING -> {summary}");
            }
        }
        // CTX-0186 loud paste-dialog reporting: pending shows the bounded
        // summary with confirm/cancel instructions; a cleared pending with new
        // input bytes means the repeat gesture confirmed delivery; an Esc
        // that cleared pending without new bytes means it was cancelled.
        if let Some((probe_kind, had_pending, before_len)) = paste_probe {
            let has_pending = self.runtime.borrow().has_pending_paste();
            let after_len = self.runtime.borrow().pending_input_len();
            if has_pending {
                let scrutinee = self.runtime.borrow().pending_paste_summary();
                if let Some(summary) = scrutinee {
                    eprintln!("bitty: paste -> {summary}");
                }
            } else if had_pending && after_len > before_len {
                eprintln!("bitty: paste confirmed -> delivered");
            } else if had_pending && probe_kind == "esc" {
                eprintln!("bitty: paste confirmation cancelled (Esc)");
            }
            if let Some(win) = self.window.handle.as_ref() {
                win.request_redraw();
            }
        }

        match event {
            PlatformEvent::Resumed => {
                // First delivery — intended startup window creation point.
                // Headless fallback: `ctx.create_window` returns
                // `PlatformError::WindowCreation` when no window system exists;
                // we keep running headlessly and still tick, rather than
                // aborting the process (mirrors `App::run`'s
                // `DisplayUnavailable` mapping).
                if self.window.handle.is_none() {
                    let config = self.window_config();
                    let created_titlebar_colors = config.titlebar_colors();
                    self.watchdog_phase(Phase::WindowCreate);
                    match ctx.create_window(config) {
                        Ok(handle) => {
                            let id = handle.id();
                            self.window.id = Some(id);
                            self.window.last_applied_titlebar_colors = created_titlebar_colors;
                            // CTX-0367: opt the window into platform IME
                            // events (winit defaults to IME disabled, which
                            // is exactly why fcitx5 could not compose).
                            // Wayland text-input-v3 / X11 XIM / macOS /
                            // Windows all route through this one call.
                            handle.set_ime_allowed(true);
                            // Clone handle before moving into try_attach_gpu (which borrows self mutably)
                            let handle_for_gpu = handle.clone();
                            // CTX-0570: install the title-handoff sink here
                            // (the one production site), so OSC 0/2 title
                            // application flows through the same seam tests
                            // observe with a recording double.
                            self.window.os_title_sink = Some(Box::new(handle.clone()));
                            // Issue #1762: install the cursor-handoff sink at
                            // the same production site, so OSC 22 icon
                            // application flows through the same seam tests
                            // observe with a recording double.
                            self.window.os_cursor_sink = Some(Box::new(handle.clone()));
                            self.window.handle = Some(handle);
                            // Single-window vertical slice: try real GPU attach with the
                            // host text stack's atlas (shaped default, crossfont fallback).
                            // On headless CI this fails with NoCompatibleAdapter and we stay headless
                            // (deterministic fallback, no panic). On a real display we get a wgpu surface
                            // via winit's SurfaceTarget and present via tick.
                            self.try_attach_gpu(&handle_for_gpu);
                            crash_report::lifecycle(crash_report::Lifecycle::WindowCreated);
                            if self.runtime.borrow().has_gpu() {
                                crash_report::lifecycle(crash_report::Lifecycle::GpuAttached);
                            } else {
                                crash_report::lifecycle(crash_report::Lifecycle::GpuAttachFailed);
                            }
                            // bitty#1765 (slice 1): the startup window is
                            // registered through the window registry, so every
                            // later interaction addresses it by `WindowId`
                            // instead of by a struct field. Behaviour for the
                            // single-window case is unchanged: the row holds a
                            // handle clone of the same window the hot path
                            // keeps in `WindowState`.
                            let state = if self.runtime.borrow().has_gpu() {
                                SurfaceState::Attached
                            } else {
                                SurfaceState::Unattached
                            };
                            let surface = Some(handle_for_gpu.surface_target());
                            match self
                                .windows
                                .register_primary(handle_for_gpu, surface, state)
                            {
                                Ok(registered) => {
                                    crate::logging::info(|| {
                                        format!(
                                            "bitty: window registry primary={} windows={} set=[{}]",
                                            registered.get(),
                                            self.windows.len(),
                                            self.windows.summary()
                                        )
                                    });
                                }
                                Err(err) => {
                                    crate::logging::warn(|| {
                                        format!(
                                            "bitty: window registry refused the startup window ({err}) — continuing with an untracked window"
                                        )
                                    });
                                }
                            }
                            crate::logging::info(|| {
                                format!(
                                    "bitty: window created id={} gpu={} text_stack={} focused={:?} leafs={} ime=allowed",
                                    id.get(),
                                    self.runtime.borrow().has_gpu(),
                                    self.runtime.borrow().text_stack(),
                                    self.runtime.borrow().focused_view(),
                                    self.runtime.borrow().leaf_count()
                                )
                            });
                            if Self::defer_initial_window_visibility() {
                                let presented = self.drive_tick().is_some();
                                if !presented && self.runtime.borrow().has_gpu() {
                                    let _ = self.runtime.borrow().present_initial_clear();
                                }
                                // Always reveal even if GPU attach or initial present failed so the
                                // window is never stranded invisible.
                                if let Some(win) = self.window.handle.as_ref() {
                                    win.set_visible(true);
                                }
                            }
                        }
                        Err(err) => {
                            crate::logging::warn(|| {
                                format!(
                                    "bitty: window creation failed ({err}) — continuing headless (no GPU, no display)"
                                )
                            });
                        }
                    }
                }
                // Resumed is a good point to request the first redraw.
                if let Some(win) = self.window.handle.as_ref() {
                    win.request_redraw();
                } else {
                    // Headless: still drive one tick so CI-like smoke appears
                    // even when running without a window system but not in
                    // explicit --headless mode.
                    let _ = self.drive_tick();
                    // CTX-1719: no window means no compositor size will ever
                    // arrive; release the deferred startup spawn instead of
                    // waiting forever for a resize that cannot come.
                    self.startup_grid_ready = true;
                }
            }
            PlatformEvent::Window { window_id: _, kind } => {
                // `handle_platform_event` already routed Resized /
                // ScaleFactorChanged / CloseRequested / RedrawRequested /
                // KeyboardInput (unbound keys to the PTY; bound chords were
                // consumed by the single-owner intercept above and return
                // early, so no focus matcher lives here anymore).
                // Request a tick on redraw and after resize.
                match kind {
                    WindowEventKind::Resized(_) | WindowEventKind::ScaleFactorChanged(_) => {
                        // CTX-0142: ScaleFactorChanged carries no size (winit
                        // 0.30 drops the negotiation hook), so re-read the
                        // physical inner_size here — never the logical path —
                        // and adopt before the tick renders at scaled cells.
                        // Resized needs no extra work: runtime derives from
                        // the same live scaled cells.
                        if let WindowEventKind::ScaleFactorChanged(factor) = &kind {
                            let physical = self.window.handle.as_ref().map(|win| win.inner_size());
                            self.runtime
                                .borrow_mut()
                                .apply_dpi_scale(factor.get(), physical);
                            let snap = self.runtime.borrow().snapshot();
                            crate::logging::info(|| {
                                format!(
                                    "bitty: dpi adopted scale={} dpi={} grid={}x{} physical={} surface={:?}",
                                    factor.get(),
                                    self.runtime.borrow().dpi_scale(),
                                    snap.width,
                                    snap.height,
                                    physical.map_or(String::from("none"), |p| format!(
                                        "{}x{}",
                                        p.width(),
                                        p.height()
                                    )),
                                    self.runtime.borrow().surface_extent().map(|e| format!(
                                        "{}x{}",
                                        e.width(),
                                        e.height()
                                    )),
                                )
                            });
                        }
                        if let Some(win) = self.window.handle.as_ref() {
                            win.request_redraw();
                        } else {
                            let _ = self.drive_tick();
                        }
                        // CTX-1719: the runtime applied the window's resize
                        // above (`handle_platform_event` -> `handle_resize`),
                        // so its grid is the painted one and the deferred
                        // startup spawn can run on the next `AboutToWait`.
                        if self.window.handle.is_some() {
                            self.startup_grid_ready = true;
                        }
                    }
                    WindowEventKind::RedrawRequested => {
                        // bitty#2989: a served redraw request is the
                        // compositor's frame callback. It proves the surface is
                        // being sampled, so the last committed frame reached
                        // the screen; without this the runtime would force a
                        // corrective repaint it does not need.
                        self.runtime.borrow_mut().note_present_confirmed();
                        // bitty#2830 hypothesis 2: while the gate is closed a
                        // repair probe asked for this frame. The compositor
                        // serving it proves the surface is mapped again even
                        // when the reveal edge itself never arrived.
                        //
                        // bitty#3096: on Wayland, winit dispatches a queued
                        // `RedrawRequested` in the same iteration right after
                        // `Occluded(true)` when no frame callback is pending.
                        // Do not treat `RedrawRequested` as a repair reveal
                        // while the platform occlusion probe still reports the
                        // surface as occluded.
                        let surface_occluded = self
                            .window
                            .handle
                            .as_ref()
                            .is_some_and(|win| win.occlusion_snapshot().occluded);
                        if !surface_occluded
                            && self.hidden_repair_probe_at.is_some()
                            && self.apply_hidden_repair_probe(true, std::time::Instant::now())
                        {
                            crate::logging::info(|| {
                                String::from(
                                    "bitty: hidden-surface repair probe served; reveal reconstructed",
                                )
                            });
                        }
                        // Frame-on-demand: no damage → no present, no redraw
                        // loop. Keep Wait mode (default `ControlFlow::Wait`)
                        // so idle burns ≤ 1 % CPU (PB-7 budget).
                        //
                        // bitty#2989: a present on this tick owes the
                        // compositor-confirmation round trip, so ask for the
                        // next redraw here exactly like the other present
                        // arms. A tick that presents nothing requests nothing,
                        // so the idle loop still parks.
                        if self.drive_tick().is_some() {
                            if let Some(win) = self.window.handle.as_ref() {
                                win.request_redraw();
                            }
                        }
                    }
                    _ => {}
                }
            }
            PlatformEvent::AboutToWait => {
                // Per winit docs this is a good place to do per-frame work.
                // Poll PTY pump again and drive tick; request redraw only when
                // tick produced a present (frame-on-demand).
                //
                // CTX-1719: the window's first grid is committed by now, so
                // this is the earliest point where the deferred startup PTYs
                // can be created at the size the painter shows.
                if self.should_present_before_deferred_spawn() && self.drive_tick().is_some() {
                    if let Some(win) = self.window.handle.as_ref() {
                        win.request_redraw();
                    }
                }
                self.spawn_deferred_startup_shells();
                self.watchdog_phase(Phase::PtyPump);
                self.poll_pty_pump();
                // bitty#2830 F11: the presenter exhausted its built-in
                // surface-creation budgets and its worker is gone. A fresh
                // GPU context/surface is the only remaining recovery path;
                // the runtime rate-limits this to one attempt per cooldown.
                if self.runtime.borrow_mut().needs_gpu_reattach() {
                    if let Some(handle) = self.window.handle.clone() {
                        crate::logging::info(|| {
                            String::from("bitty: presenter recovery exhausted; reattaching GPU")
                        });
                        self.try_attach_gpu(&handle);
                    }
                }
                self.watchdog_phase(Phase::Reap);
                if self.reap_exited_shells() == ShellExitOutcome::AppExiting {
                    self.save_session_best_effort("shell-exit");
                    self.teardown_windows();
                    self.shutdown_runtime();
                    crash_report::record_exit(crash_report::ExitReason::ShellExit);
                    ctx.exit();
                    return;
                }
                // bitty#2830 hypothesis 2: with the gate closed and damage
                // retained the runtime arms one bounded repair wake per
                // interval. Consuming it here re-probes the surface, so a
                // reveal edge that was lost can never park the loop with the
                // retained frame. The probe only re-requests a redraw; the
                // gate opens when (and only when) the compositor serves it.
                let repair_now = std::time::Instant::now();
                if self
                    .runtime
                    .borrow()
                    .hidden_repair_deadline()
                    .is_some_and(|deadline| deadline <= repair_now)
                {
                    self.repair_hidden_surface(repair_now);
                }
                // CTX-1332 C-D1 & bitty#3108: drain off-thread presenter acks
                // and pump cold commands queued against the currently
                // presented frame *before* `drive_tick()` runs plugin timers
                // (so a timer tick cannot bump band tree version and discard a
                // click/scroll that just completed, and so `drive_tick()`
                // immediately commits and presents the click's effects in the
                // same turn). Exactly one pump runs per tick: a second one
                // after `drive_tick()` would re-enter the owning plugin VM on
                // the same cold phase for work the next tick's pre-pump
                // already covers (CTX-1788, PR #3109 round-2 F4).
                let _ = self.runtime.borrow_mut().poll_presenter_acks();
                self.watchdog_phase(Phase::ColdCommands);
                let _delivered = self.pump_cold_commands();
                let presented = self.drive_tick().is_some();
                if presented {
                    if let Some(win) = self.window.handle.as_ref() {
                        win.request_redraw();
                    }
                }
                // CTX-0334: arm a single timed wake for a pending hover
                // dwell so a stopped pointer still activates; otherwise
                // return to energy-saving wait (frame-on-demand).
                // RFC-0002 (CTX-0341): an active panel animation also arms a
                // bounded wake at its next frame; when the last animation
                // ends the deadline is `None` and the loop returns to wait
                // (zero periodic wakeups, PB-7).
                // CTX-0577 (review PX-3067): the bounded bell flash and
                // notification banner also expire on a timer, so arm a wake
                // at their deadline too; otherwise a quiet window would keep
                // the surface until unrelated activity forced a frame.
                let hover = self.runtime.borrow().hover_activation_deadline();
                let animation = self.runtime.borrow().animation_deadline();
                let bell = self.runtime.borrow().bell_notification_deadline();
                // CTX-0943 (CodeRabbit PR #1643): arm a wake at the capture
                // deadline too, otherwise an idle window holds an expired
                // capture (and its painted overlay) until unrelated activity.
                let capture = self.overlay_capture_deadline();
                // CTX-1110 fix pass (CodeRabbit Major #2): arm a wake at the
                // earliest kitty-local worker deadline too, otherwise a
                // completed or expired read sits unapplied under
                // `ControlFlow::Wait` until unrelated activity wakes the
                // loop. `None` when no worker is in flight.
                let kitty_local = self.runtime.borrow().kitty_local_deadline();
                // CTX-1231 (#2093): arm a wake at the coalesced-present
                // deadline too, otherwise a burst followed by quiet holds
                // the deferred latest frame until unrelated activity.
                // `None` while the gate is off or nothing is deferred, so
                // frame-on-demand idling is unchanged.
                let coalesced = self.runtime.borrow().present_coalescing_deadline();
                // CTX-1244 (issue #2107): arm a wake at the earliest armed
                // plugin timer deadline too, otherwise idle never wakes and
                // armed timers never fire (3-4 mount frames then silence).
                // `None` when no timers are armed, so unarmed idle stays
                // on `set_wait` (zero-submit preserved).
                let timers = self.plugin_timer_deadline();
                // bitty #2314: a command parked at the RC-1 wall budget must
                // resume on the next cold tick; arm an immediate wake so an
                // otherwise idle window still delivers that tick.
                let parked = self.parked_command_deadline();
                // Issue #2443: a PTY that reached EOF wakes once, but the
                // child may not be reapable on that pass. Keep a bounded
                // reap wake armed so the last-panel exit never depends on an
                // unrelated event; `None` once every exit is observed.
                let shell_exit = self.shell_exit_poll_deadline();
                // Issue #2470: a pointer held at the selection edge wakes for
                // the next bounded one-line auto-scroll step; `None` when no
                // drag is at an edge, so idle unchanged.
                let selection_auto = self.runtime.borrow().selection_autoscroll_deadline();
                // Issue #2570: a failed real-GPU present retains damage and
                // arms a bounded retry; without this wake a quiet window would
                // never retry and could stay stale after a workspace switch.
                let surface_retry = self.surface_retry_wake();
                // bitty#2830 hypothesis 2: a hidden surface with retained
                // damage arms a bounded repair wake; without it a lost reveal
                // parks the loop in `ControlFlow::Wait` forever.
                let hidden_repair = self.runtime.borrow().hidden_repair_deadline();
                // bitty#2830: while a frame is with the off-thread presenter,
                // this is the stuck-present bound. The ack wake normally fires
                // first; if the worker is wedged in the compositor, this wake
                // is what notices and recovers instead of parking forever.
                let present_recovery = self.runtime.borrow().present_recovery_deadline();
                // bitty#2989: a committed frame the compositor has not
                // confirmed within the bound is the only state that leaves
                // nothing owed and no retry armed. Without this wake the loop
                // parks with the older frame on screen and nothing ever
                // re-presents; a healthy window clears it in the same frame
                // callback that ends the redraw request.
                let present_confirm = self.present_confirm_wake();
                let wake = [
                    hover,
                    animation,
                    bell,
                    capture,
                    kitty_local,
                    coalesced,
                    timers,
                    parked,
                    shell_exit,
                    selection_auto,
                    surface_retry,
                    hidden_repair,
                    present_recovery,
                    present_confirm,
                ]
                .into_iter()
                .flatten()
                .min();
                // bitty#2830: every hold above arms its own deadline, but a
                // frame can still be owed with none of them armed - a rejected
                // stale-atlas frame, a scene-store borrow conflict, or a reveal
                // edge that never arrived. Answering `set_wait()` there parks
                // the loop until unrelated input: the reported "unresponsive
                // until I click", and the deterministic CI hang where a lost
                // redraw left this arm with an empty deadline array. The nudge
                // never overrides a deadline, never re-arms at 0 ms, and clears
                // as soon as the present drains.
                let wake =
                    self.present_nudge
                        .arm(std::time::Instant::now(), self.present_owed(), wake);
                match wake {
                    Some(deadline) => ctx.set_wait_until(deadline),
                    None => ctx.set_wait(),
                }
                // Armed wait: a quiet window is expected, not a stall. The
                // next delivered event marks the loop active again.
                self.watchdog_idle();
            }
            PlatformEvent::PtyReadable => {
                // Evented PTY wakeup: the top-of-handler `poll_pty_pump`
                // already drained the bounded forwarder channel, so tick when
                // damage exists and request a redraw only on present
                // (frame-on-demand; quiet shells idle with no further wakes).
                if self.drive_tick().is_some() {
                    if let Some(win) = self.window.handle.as_ref() {
                        win.request_redraw();
                    }
                }
            }
            // CTX-0951 (NEEDS-FIX PX-4669): live OS light/dark toggle. The
            // platform glue re-dispatches winit `ThemeChanged` as this
            // app-level event (macOS/Windows natively; backends without OS
            // theme support never emit it). Resolve against the live
            // effective config (reload engine's committed `current`, so a
            // file reload and an OS toggle compose) and swap via the
            // runtime seam, which dedups, repaints once, and preserves OSC
            // overrides; single themes and the already-active half are
            // no-ops. Without an installed reload context (tests, `--safe`)
            // there is no live config to resolve against, so this stays a
            // no-op instead of guessing.
            PlatformEvent::SystemAppearanceChanged(appearance) => {
                crate::config_reload::record_system_appearance(appearance);
                let Some(effective) = crate::config_reload::current_effective() else {
                    return;
                };
                if self
                    .runtime
                    .borrow_mut()
                    .apply_system_appearance(&effective, appearance)
                {
                    let prefer_light =
                        matches!(appearance, bitty_platform::SystemAppearance::Light);
                    let active = effective.effective_theme_for(prefer_light);
                    self.refresh_theme_title(active.name);
                    self.sync_window_titlebar_colors();
                    crate::logging::info(|| {
                        format!(
                            "bitty: OS appearance -> {appearance} (theme={})",
                            active.name
                        )
                    });
                    if let Some(win) = self.window.handle.as_ref() {
                        win.request_redraw();
                    } else {
                        let _ = self.drive_tick();
                    }
                }
            }
            // P3-8 defense-in-depth: `PlatformEvent::Exiting` is already
            // saved-and-exited by the `should_exit` early return above
            // (`handle_platform_event` reports `true` for it), so this arm
            // is unreachable today. It stays as a backstop: if the router
            // ever stops reporting `Exiting`, the loop still saves (atomic,
            // idempotent) and exits instead of silently dropping the session.
            PlatformEvent::Exiting => {
                self.save_session_best_effort("loop-exiting");
                self.teardown_windows();
                self.shutdown_runtime();
                crash_report::record_exit(crash_report::ExitReason::LoopExiting);
                ctx.exit();
            }
            _ => {}
        }
    }
}

// The `bitty-pty` bounded-channel seam uses `READ_CHUNK_SIZE` and
// `CHANNEL_CAPACITY_CHUNKS` constants, but we keep the demo pump's channel
// capacity literal (16) mirroring that constant without importing the crate
// directly — `bitty-terminal` wires `bitty-runtime` + `bitty-platform` +
// `bitty-render` + `bitty-config` as the thin composition root (ADR-0003
// entry point; no business logic beyond wiring). The literal is documented
// here to avoid a hidden dependency.
#[allow(dead_code)]
fn _assert_channel_capacity_is_documented() {
    const EXPECTED: usize = 16;
    const { assert!(EXPECTED > 0) }
}

/// Maximum characters [`lua_result_summary`] renders from one dispatch
/// result (CTX-1033, issue #1827).
///
/// The banner surface re-bounds to 256 single-line characters at admission;
/// this pre-bound keeps giant tables/strings from building a large
/// intermediate on the dispatch path.
const DISPATCH_RESULT_SUMMARY_MAX_CHARS: usize = 512;

/// Maximum table entries [`lua_result_summary`] renders before collapsing
/// the remainder into a `(+N more)` tail.
const DISPATCH_RESULT_SUMMARY_MAX_ENTRIES: usize = 4;

/// Maximum nesting depth [`lua_result_summary`] descends into tables.
const DISPATCH_RESULT_SUMMARY_MAX_DEPTH: usize = 3;

/// Renders one `dispatch_command` result as bounded display text (CTX-1033,
/// issue #1827).
///
/// Scalars inline (`nil` renders empty so the banner degrades to the
/// `plugin:command` title); tables collapse to at most
/// [`DISPATCH_RESULT_SUMMARY_MAX_ENTRIES`] `key=value` pairs at
/// [`DISPATCH_RESULT_SUMMARY_MAX_DEPTH`] depth with a `(+N more)` tail;
/// the whole string truncates to [`DISPATCH_RESULT_SUMMARY_MAX_CHARS`]
/// characters. Time O(bound), space O(bound): a hostile multi-megabyte
/// return value cannot grow the dispatch path. Pure presentation: plugin
/// text stays untrusted and the banner admission sanitizes again.
pub(crate) fn lua_result_summary(value: &bitty_runtime::plugin_runtime::LuaValue) -> String {
    use bitty_runtime::plugin_runtime::LuaValue;
    use std::fmt::Write as _;

    fn render(value: &LuaValue, depth: usize, out: &mut String) {
        if out.chars().count() >= DISPATCH_RESULT_SUMMARY_MAX_CHARS {
            return;
        }
        match value {
            LuaValue::Nil => {}
            LuaValue::Bool(flag) => {
                let _ = write!(out, "{flag}");
            }
            LuaValue::Integer(index) => {
                let _ = write!(out, "{index}");
            }
            LuaValue::Number(number) => {
                let _ = write!(out, "{number}");
            }
            LuaValue::String(text) => {
                // Newlines collapse here; the banner admission sanitizes
                // again, so this is only a readability pre-pass.
                for chunk in text.split_whitespace() {
                    if out.chars().count() >= DISPATCH_RESULT_SUMMARY_MAX_CHARS {
                        break;
                    }
                    if !out.is_empty() && !out.ends_with(['{', '[', ' ', '=', ',']) {
                        out.push(' ');
                    }
                    for ch in chunk.chars() {
                        if out.chars().count() >= DISPATCH_RESULT_SUMMARY_MAX_CHARS {
                            break;
                        }
                        out.push(ch);
                    }
                }
            }
            LuaValue::Table(pairs) => {
                if depth >= DISPATCH_RESULT_SUMMARY_MAX_DEPTH {
                    out.push_str("{...}");
                    return;
                }
                out.push('{');
                for (shown, (key, item)) in pairs.iter().enumerate() {
                    if shown >= DISPATCH_RESULT_SUMMARY_MAX_ENTRIES {
                        out.push_str(", ");
                        let _ = write!(out, "+{} more", pairs.len() - shown);
                        break;
                    }
                    if shown > 0 {
                        out.push_str(", ");
                    }
                    render(key, depth, out);
                    out.push('=');
                    render(item, depth + 1, out);
                }
                out.push('}');
            }
        }
    }

    let mut out = String::new();
    render(value, 0, &mut out);
    if out.chars().count() > DISPATCH_RESULT_SUMMARY_MAX_CHARS {
        out = out
            .chars()
            .take(DISPATCH_RESULT_SUMMARY_MAX_CHARS)
            .collect();
    }
    out
}

#[cfg(test)]
mod event_tracker_tests {
    use super::*;

    fn tracker(title: &str, window_focused: bool) -> EventTracker {
        EventTracker {
            title: title.to_string(),
            window_focused,
            workspaces: Vec::new(),
            terminals: Vec::new(),
            cwds: Vec::new(),
            bell_observed: 0,
            selection_owner: None,
            has_selection: false,
        }
    }

    /// Full snapshot with defaults for the untouched trailing fields.
    fn snap<'a>(
        title: &'a str,
        focused: bool,
        workspaces: &'a [bitty_runtime::WorkspaceSummary],
    ) -> TrackerSnapshot<'a> {
        TrackerSnapshot {
            title,
            window_focused: focused,
            workspaces,
            terminals: &[],
            cwds: &[],
            bell_observed: 0,
            selection_owner: None,
            has_selection: false,
        }
    }

    /// Default trailing snapshots: no terminals, no cwds, no bell, no selection.
    fn tracked(
        t: &mut EventTracker,
        title: &str,
        focused: bool,
        workspaces: &[bitty_runtime::WorkspaceSummary],
    ) -> Vec<(&'static str, LuaValue)> {
        t.take_changes(snap(title, focused, workspaces))
    }

    /// Full snapshot overriding terminals/cwds/bell/selection.
    #[allow(clippy::too_many_arguments)]
    fn full<'a>(
        title: &'a str,
        focused: bool,
        workspaces: &'a [bitty_runtime::WorkspaceSummary],
        terminals: &'a [u64],
        cwds: &'a [(u64, String)],
        bell_observed: u64,
        selection_owner: Option<u64>,
        has_selection: bool,
    ) -> TrackerSnapshot<'a> {
        TrackerSnapshot {
            title,
            window_focused: focused,
            workspaces,
            terminals,
            cwds,
            bell_observed,
            selection_owner,
            has_selection,
        }
    }

    #[test]
    fn unchanged_state_delivers_nothing() {
        let mut t = tracker("same", true);
        assert!(tracked(&mut t, "same", true, &[]).is_empty());
    }

    #[test]
    fn title_change_coalesces_to_latest_and_updates_tracker() {
        let mut t = tracker("old", false);
        let out = tracked(&mut t, "newest", false, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "terminal.title-changed");
        assert_eq!(
            out[0].1,
            LuaValue::table([("title", LuaValue::String("newest".into()))])
        );
        assert_eq!(t.title, "newest");
        assert!(tracked(&mut t, "newest", false, &[]).is_empty());
    }

    #[test]
    fn focus_change_carries_new_value() {
        let mut t = tracker("x", false);
        let out = tracked(&mut t, "x", true, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "focus.changed");
        assert_eq!(
            out[0].1,
            LuaValue::table([("focused", LuaValue::Bool(true))])
        );
        assert!(t.window_focused);
    }

    #[test]
    fn both_changes_are_bounded_to_one_event_per_kind() {
        let mut t = tracker("a", false);
        let kinds: Vec<_> = tracked(&mut t, "b", true, &[])
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(kinds, ["terminal.title-changed", "focus.changed"]);
    }

    #[test]
    fn workspace_changes_coalesce_and_order_closed_created_renamed_changed_focused() {
        use bitty_runtime::WorkspaceSummary;
        let ws = |seq: u64, name: &str, active: bool, panels: Vec<u64>| WorkspaceSummary {
            seq,
            name: name.to_string(),
            active,
            panel_ids: panels,
            scratchpad_count: 0,
            scratchpad_occupied: false,
        };
        let mut t = tracker("t", true);
        let old = vec![ws(1, "ws1", true, vec![10]), ws(2, "ws2", false, vec![20])];
        assert!(
            tracked(&mut t, "t", true, &old).is_empty(),
            "first snapshot"
        );
        // Workspace 1 closed, 3 created, 2 renamed+changed, 2 focused.
        let new = vec![
            ws(2, "edited", true, vec![20, 21]),
            ws(3, "ws3", false, vec![30]),
        ];
        let events = tracked(&mut t, "t", true, &new);
        let kinds: Vec<_> = events.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            kinds,
            [
                "workspace.closed",
                "workspace.created",
                "workspace.renamed",
                "workspace.changed",
                "workspace.focused"
            ]
        );
        let id_of = |payload: &LuaValue| match payload {
            LuaValue::Table(pairs) => pairs
                .iter()
                .find_map(|(k, v)| match (k, v) {
                    (LuaValue::String(s), LuaValue::Integer(id)) if s == "id" => Some(*id),
                    _ => None,
                })
                .expect("id not found or not an integer"),
            _ => panic!("payload not a table"),
        };
        assert_eq!(id_of(&events[0].1), 1, "closed event carries seq 1");
        assert_eq!(id_of(&events[1].1), 3, "created event carries seq 3");
        assert_eq!(id_of(&events[2].1), 2, "renamed event carries seq 2");
        assert_eq!(id_of(&events[3].1), 2, "changed event carries seq 2");
        assert_eq!(id_of(&events[4].1), 2, "focused event carries seq 2");
        assert_eq!(t.workspaces, new, "tracker holds the committed snapshot");
    }

    #[test]
    fn workspace_events_fire_at_most_once_per_workspace_per_tick() {
        use bitty_runtime::WorkspaceSummary;
        let ws = |seq: u64, name: &str, active: bool, panels: Vec<u64>| WorkspaceSummary {
            seq,
            name: name.to_string(),
            active,
            panel_ids: panels,
            scratchpad_count: 0,
            scratchpad_occupied: false,
        };
        let mut t = tracker("t", true);
        let old = vec![ws(1, "ws1", true, vec![10]), ws(2, "ws2", false, vec![20])];
        tracked(&mut t, "t", true, &old);
        // Two workspaces closed, two created: four events bounded by workspace count.
        let new = vec![ws(3, "ws3", true, vec![30]), ws(4, "ws4", false, vec![40])];
        let events = tracked(&mut t, "t", true, &new);
        assert_eq!(
            events.len(),
            5,
            "2 closed + 2 created + 1 focused = 5 events"
        );
    }

    #[test]
    fn workspace_events_skip_unchanged_kinds() {
        use bitty_runtime::WorkspaceSummary;
        let ws = |seq: u64, name: &str, active: bool, panels: Vec<u64>| WorkspaceSummary {
            seq,
            name: name.to_string(),
            active,
            panel_ids: panels,
            scratchpad_count: 0,
            scratchpad_occupied: false,
        };
        let mut t = tracker("t", true);
        let old = vec![ws(1, "ws1", true, vec![10])];
        tracked(&mut t, "t", true, &old);
        let same = vec![ws(1, "ws1", true, vec![10])];
        assert!(
            tracked(&mut t, "t", true, &same).is_empty(),
            "identical summary fires nothing"
        );
        // Name change only: one renamed event.
        let renamed = vec![ws(1, "editor", true, vec![10])];
        let events = tracked(&mut t, "t", true, &renamed);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "workspace.renamed");
        // Panel change only: one changed event.
        let changed = vec![ws(1, "editor", true, vec![10, 11])];
        let events = tracked(&mut t, "t", true, &changed);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "workspace.changed");
    }

    #[test]
    fn workspace_changed_fires_on_scratchpad_put_and_take() {
        // CTX-0954: a scratchpad put/take flips occupancy with identical
        // panels and still fires the existing `workspace.changed` (no new
        // event family); steady occupancy fires nothing.
        use bitty_runtime::WorkspaceSummary;
        let ws = |occupied: bool| WorkspaceSummary {
            seq: 1,
            name: "ws1".to_string(),
            active: true,
            panel_ids: vec![10],
            scratchpad_count: usize::from(occupied),
            scratchpad_occupied: occupied,
        };
        let mut t = tracker("t", true);
        let empty = vec![ws(false)];
        assert!(
            tracked(&mut t, "t", true, &empty).is_empty(),
            "first snapshot"
        );
        // Put: identical panels, occupancy flipped -> one changed event.
        let events = tracked(&mut t, "t", true, &[ws(true)]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "workspace.changed");
        // Take: flips back -> one changed event.
        let events = tracked(&mut t, "t", true, &empty);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "workspace.changed");
        // Steady occupied: nothing fires.
        tracked(&mut t, "t", true, &[ws(true)]);
        assert!(tracked(&mut t, "t", true, &[ws(true)]).is_empty());
    }

    /// Issue #1828: terminal lifecycle diffs emit one event per id, in
    /// ascending order, and the snapshot advances even under the cap.
    #[test]
    fn terminal_opened_closed_diff_in_id_order() {
        let mut t = tracker("t", true);
        let events = t.take_changes(full("t", true, &[], &[1, 2], &[], 0, None, false));
        let kinds: Vec<_> = events.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, ["terminal.opened", "terminal.opened"]);
        let ids: Vec<i64> = events
            .iter()
            .map(|(_, payload)| match payload {
                LuaValue::Table(pairs) => pairs
                    .iter()
                    .find_map(|(k, v)| match (k, v) {
                        (LuaValue::String(s), LuaValue::Integer(id)) if s == "terminal_id" => {
                            Some(*id)
                        }
                        _ => None,
                    })
                    .expect("terminal_id"),
                _ => panic!("payload not a table"),
            })
            .collect();
        assert_eq!(ids, [1, 2]);
        // Steady state fires nothing.
        assert!(
            t.take_changes(full("t", true, &[], &[1, 2], &[], 0, None, false))
                .is_empty()
        );
        // One closed, one opened on the same tick.
        let events = t.take_changes(full("t", true, &[], &[2, 3], &[], 0, None, false));
        let kinds: Vec<_> = events.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, ["terminal.opened", "terminal.closed"]);
    }

    /// Issue #1828: cwd diffs fire per changed terminal, including clears.
    #[test]
    fn cwd_changed_fires_per_terminal_and_on_clear() {
        let mut t = tracker("t", true);
        let cwds = vec![(1u64, String::from("/tmp/a"))];
        let events = t.take_changes(full("t", true, &[], &[1], &cwds, 0, None, false));
        // New terminal without a prior report: opened + cwd-changed.
        let kinds: Vec<_> = events.iter().map(|(k, _)| *k).collect();
        assert!(kinds.contains(&"terminal.opened"), "{kinds:?}");
        assert!(kinds.contains(&"terminal.cwd-changed"), "{kinds:?}");
        // Same cwd fires nothing.
        assert!(
            t.take_changes(full("t", true, &[], &[1], &cwds, 0, None, false))
                .is_empty()
        );
        // Changed cwd fires once with the new value.
        let next = vec![(1u64, String::from("/tmp/b"))];
        let events = t.take_changes(full("t", true, &[], &[1], &next, 0, None, false));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "terminal.cwd-changed");
        // Cleared report fires once with an empty `cwd`.
        let events = t.take_changes(full("t", true, &[], &[1], &[], 0, None, false));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "terminal.cwd-changed");
    }

    /// Issue #1828: any `BEL` advance coalesces to exactly one `terminal.bell`.
    #[test]
    fn bell_coalesces_bursts_to_one_event() {
        let mut t = tracker("t", true);
        assert!(
            t.take_changes(full("t", true, &[], &[], &[], 0, None, false))
                .is_empty()
        );
        let events = t.take_changes(full("t", true, &[], &[], &[], 7, None, false));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "terminal.bell");
        // Same counter fires nothing; a further advance fires once more.
        assert!(
            t.take_changes(full("t", true, &[], &[], &[], 7, None, false))
                .is_empty()
        );
        let events = t.take_changes(full("t", true, &[], &[], &[], 8, None, false));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "terminal.bell");
    }

    /// Issue #1828: selection diffs carry `selected` + `view_id`, never text.
    #[test]
    fn selection_changed_carries_owner_without_text() {
        let mut t = tracker("t", true);
        let events = t.take_changes(full("t", true, &[], &[], &[], 0, Some(9), true));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "selection.changed");
        match &events[0].1 {
            LuaValue::Table(pairs) => {
                assert!(pairs.iter().any(|(k, v)| {
                    matches!(
                        (k, v),
                        (LuaValue::String(s), LuaValue::Bool(true)) if s == "selected"
                    )
                }));
                assert!(pairs.iter().any(|(k, v)| {
                    matches!(
                        (k, v),
                        (LuaValue::String(s), LuaValue::Integer(9)) if s == "view_id"
                    )
                }));
                assert!(!format!("{pairs:?}").contains("hunter2"));
            }
            _ => panic!("payload not a table"),
        }
        // Clearing fires once with `selected = false`.
        let events = t.take_changes(full("t", true, &[], &[], &[], 0, None, false));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "selection.changed");
        assert!(
            t.take_changes(full("t", true, &[], &[], &[], 0, None, false))
                .is_empty()
        );
    }

    /// Issue #1828: the terminal lifecycle cap drops events, never state.
    #[test]
    fn terminal_event_cap_adopts_state() {
        let mut t = tracker("t", true);
        let many: Vec<u64> =
            (1..=u64::try_from(MAX_TERMINAL_EVENTS_PER_TICK).unwrap_or(32) + 5).collect();
        let events = t.take_changes(full("t", true, &[], &many, &[], 0, None, false));
        let opened = events
            .iter()
            .filter(|(k, _)| *k == "terminal.opened")
            .count();
        assert_eq!(opened, MAX_TERMINAL_EVENTS_PER_TICK);
        assert_eq!(t.terminals, many, "snapshot advances past the cap");
        assert!(
            t.take_changes(full("t", true, &[], &many, &[], 0, None, false))
                .is_empty(),
            "next tick diffs clean state"
        );
    }

    /// Issue #1828: `truncate_to_bytes` respects char boundaries.
    #[test]
    fn truncate_keeps_char_boundary() {
        assert_eq!(truncate_to_bytes("abc", 10), "abc");
        // `é` is two bytes: a 3-byte cut keeps one full char.
        assert_eq!(truncate_to_bytes("aé", 3), "aé");
        assert_eq!(truncate_to_bytes("aé", 2), "a");
    }
}

/// Issue #1828 end to end on a real host bridge (no kernel PTY).
///
/// A headless app wired to a tracer plugin declaring the nine devtools
/// kinds: synthetic PTY bytes drive the `title`/`bell` state diffs, `select_all`
/// drives `selection.changed`, and directly staged edges stand in for the
/// reap/config producers (covered by their own tests). One `drive_tick`
/// delivers everything on the cold path and the trace records it, proving
/// the declared-kinds precondition lets the seven missing kinds through.
/// `terminal.opened` / `terminal.closed` / `terminal.cwd-changed` need a live
/// PTY and are covered by the `#[cfg(unix)]` live session in `tests.rs`.
#[cfg(test)]
mod trace_kinds_1828_tests {
    use super::*;
    use bitty_runtime::plugin_runtime::{
        EmptySettings, PluginRuntime, PluginRuntimeConfig, SnapshotSource,
    };

    struct NoSnapshot;

    impl SnapshotSource for NoSnapshot {
        fn snapshot(&self, _scope: &str) -> Result<LuaValue, bitty_lua::BridgeError> {
            Err(bitty_lua::BridgeError::capability_denied(
                "terminal.semantic-read",
            ))
        }
    }

    const TRACER_ID: &str = "bitty-featured.trace-1828-test";

    const TRACER_LUA: &str = r#"
local handle = nil
bitty.commands.register({
  id = "start",
  title = "Start trace",
  run = function()
    handle = bitty.debug.trace(nil)
    return tostring(handle)
  end,
})
bitty.commands.register({
  id = "drain",
  title = "Drain trace",
  run = function()
    local result = bitty.debug.trace_get(handle)
    if result == nil then return "NIL" end
    local out = {}
    for _, record in ipairs(result.records) do out[#out + 1] = record.topic end
    return table.concat(out, ",")
  end,
})
"#;

    fn tracer_app() -> (TerminalApp, String, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tag = format!("trace1828-{}-{counter}", std::process::id());
        let root = std::env::temp_dir().join(format!("bitty-{tag}-root"));
        let data = std::env::temp_dir().join(format!("bitty-{tag}-data"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
        let plugin_dir = root.join(TRACER_ID);
        std::fs::create_dir_all(plugin_dir.join("lua")).expect("dirs");
        std::fs::write(
            plugin_dir.join("bitty-plugin.toml"),
            format!(
                concat!(
                    "[plugin]\n",
                    "id = \"{id}\"\n",
                    "name = \"Trace 1828\"\n",
                    "version = \"0.1.0\"\n",
                    "description = \"trace test\"\n",
                    "\n",
                    "[compat]\n",
                    "plugin-api = \"^1.0\"\n",
                    "\n",
                    "[capabilities]\n",
                    "debug.trace = true\n",
                    "\n",
                    "[lazy]\n",
                    "commands = [\"{id}:start\", \"{id}:drain\"]\n",
                    "events = [\"terminal.opened\", \"terminal.closed\", ",
                    "\"terminal.title-changed\", \"terminal.cwd-changed\", \"terminal.bell\", ",
                    "\"focus.changed\", \"selection.changed\", \"process.exited\", ",
                    "\"config.reloaded\"]\n",
                ),
                id = TRACER_ID,
            ),
        )
        .expect("manifest");
        std::fs::write(plugin_dir.join("lua/init.lua"), TRACER_LUA).expect("init");
        let mut plugin_runtime = PluginRuntime::new(PluginRuntimeConfig {
            safe_mode: false,
            data_dir: Some(data),
            store_root: None,
            bundled_roots: Vec::new(),
            third_party_roots: vec![root.clone()],
            settings: std::rc::Rc::new(EmptySettings),
            snapshot: std::rc::Rc::new(NoSnapshot),
        });
        plugin_runtime.set_store_backend(Some(std::sync::Arc::new(
            crate::storage_backends::StorageKvBackend::new(),
        )));
        plugin_runtime.discover();
        let pid = bitty_plugin_host::manifest::PluginId::new(TRACER_ID).expect("valid id");
        plugin_runtime.activate(&pid).expect("activate");
        let maps = bitty_config::resolve_keymaps(&bitty_config::EffectiveConfig::default())
            .expect("defaults");
        let rt = Runtime::with_defaults().expect("must build");
        let mut app = TerminalApp::with_theme(
            rt,
            bitty_config::theme::DEFAULT_THEME_NAME,
            "default",
            maps,
            SpawnSpec::default(),
        );
        app = app.with_plugin_runtime(Some(plugin_runtime));
        (app, TRACER_ID.to_string(), root)
    }

    fn dispatch(app: &mut TerminalApp, id: &str, command: &str) -> String {
        // bitty #2409: settle an RC-1 park on the cold ticks instead of
        // treating a resumable dispatch as a hard failure.
        crate::test_support::settle_dispatch(
            app.plugin_runtime.as_mut().expect("plugin runtime"),
            id,
            command,
            &[],
        )
        .into_string(command)
    }

    #[test]
    fn pending_exit_queue_drops_oldest_at_cap() {
        let (mut app, _, root) = tracer_app();
        for id in 0..=u64::try_from(MAX_PENDING_EXITS).unwrap_or(16) {
            app.push_pending_exit(id, 1);
        }
        assert_eq!(app.pending_exits.len(), MAX_PENDING_EXITS);
        assert_eq!(
            app.pending_exits.front().map(|exit| exit.terminal_id),
            Some(1)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn headless_state_and_staged_edges_record_in_trace() {
        let (mut app, id, root) = tracer_app();
        assert_eq!(dispatch(&mut app, &id, "start"), "1");
        // Baseline tick establishes the tracker snapshot; nothing fires.
        let _ = app.drive_tick();
        assert_eq!(dispatch(&mut app, &id, "drain"), "");
        // State diffs through the real Runtime: OSC title, BEL, selection.
        app.runtime
            .borrow_mut()
            .handle_pty_bytes(b"\x1b]0;trace-title\x07");
        app.runtime.borrow_mut().handle_pty_bytes(b"\x07");
        app.runtime.borrow_mut().select_all();
        // Edges staged as the reap/config producers would stage them.
        app.push_pending_exit(7, 3);
        app.pending_config = Some(PendingConfigReload {
            path: String::from("bitty.toml"),
            kind: String::from("applied"),
        });
        let _ = app.drive_tick();
        let drained = dispatch(&mut app, &id, "drain");
        for kind in [
            "terminal.title-changed",
            "terminal.bell",
            "selection.changed",
            "process.exited",
            "config.reloaded",
        ] {
            assert!(
                drained.split(',').any(|topic| topic == kind),
                "trace must record {kind}; drained: {drained}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detached_float_and_pinned_views_publish_to_pin_state_and_accept_fx_pulse() {
        use bitty_runtime::runtime::fx::QueuedFxPulse;
        use bitty_runtime::{LayoutNode, SplitAxis, View};

        let (mut app, _, root) = tracer_app();
        let pin_state = std::rc::Rc::new(crate::plugin_runtime::LivePinState::default());
        app = app.with_live_pin_state(Some(std::rc::Rc::clone(&pin_state)));

        let tree = LayoutNode::split(
            SplitAxis::Vertical,
            0.5,
            LayoutNode::leaf(View::new(ViewId::new(1), 40, 24)),
            LayoutNode::split(
                SplitAxis::Horizontal,
                0.5,
                LayoutNode::leaf(View::new(ViewId::new(2), 40, 12)),
                LayoutNode::leaf(View::new(ViewId::new(3), 40, 12)),
            ),
        );
        app.runtime.borrow_mut().set_layout(tree);
        app.runtime
            .borrow_mut()
            .float_detach(ViewId::new(1))
            .expect("detach view 1 must succeed");
        app.runtime
            .borrow_mut()
            .float_detach(ViewId::new(2))
            .expect("detach view 2 must succeed");
        app.runtime
            .borrow_mut()
            .pin_floating(ViewId::new(2))
            .expect("pinning detached float view 2 must succeed");

        let _ = app.drive_tick();
        assert!(
            pin_state.is_live_leaf(ViewId::new(1)),
            "detached floating panel must remain published as a live leaf in pin_state"
        );
        assert!(
            pin_state.is_pinned(ViewId::new(2)),
            "pinned panel must be published in pin_state"
        );

        {
            let pr = app.plugin_runtime.as_ref().expect("plugin runtime");
            let mut q = pr.fx_queue().borrow_mut();
            assert!(q.push(QueuedFxPulse { view: 1 }));
            assert!(q.push(QueuedFxPulse { view: 2 }));
        }
        app.apply_plugin_fx_requests();
        let now = std::time::Instant::now();
        assert!(
            app.runtime
                .borrow()
                .fx_progress(ViewId::new(1), now)
                .is_some(),
            "apply_plugin_fx_requests must arm fx pulse on detached floating view"
        );
        assert!(
            app.runtime
                .borrow()
                .fx_progress(ViewId::new(2), now)
                .is_some(),
            "apply_plugin_fx_requests must arm fx pulse on pinned view"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod lifecycle_log_budget_tests {
    use super::*;

    #[test]
    fn budget_admits_n_lines_then_suppresses_and_stays_bounded() {
        const LIMIT: u32 = 5;
        let budget = LifecycleLogBudget::new(LIMIT);
        let mut results = Vec::new();
        for _ in 0..LIMIT {
            results.push(budget.admit());
        }
        assert_eq!(
            results
                .iter()
                .filter(|result| **result != LifecycleLogAdmission::Suppressed)
                .count(),
            LIMIT as usize,
            "every line inside the budget must be admitted"
        );
        assert_eq!(
            results.last(),
            Some(&LifecycleLogAdmission::Last),
            "the last admitted line must name the suppression"
        );
        assert_eq!(
            budget.admit(),
            LifecycleLogAdmission::Suppressed,
            "the budget must stay silent past its limit"
        );

        // The production limit admits exactly 512 lines (the last one names
        // the suppression) and never grows past it, however many transitions
        // a long dogfood session produces. The literal is pinned so a budget
        // change must be deliberate rather than silently resizing the trace.
        assert_eq!(
            LIFECYCLE_LOG_BUDGET, 512,
            "budget change requires a deliberate test update"
        );
        let production = LifecycleLogBudget::new(LIFECYCLE_LOG_BUDGET);
        let mut emitted = 0usize;
        let mut last = LifecycleLogAdmission::Suppressed;
        for _ in 0..=LIFECYCLE_LOG_BUDGET + 32 {
            let admission = production.admit();
            if admission != LifecycleLogAdmission::Suppressed {
                emitted += 1;
                last = admission;
            }
        }
        assert_eq!(emitted, LIFECYCLE_LOG_BUDGET as usize);
        assert!(emitted <= LIFECYCLE_LOG_BUDGET as usize);
        assert_eq!(last, LifecycleLogAdmission::Last);
        assert_eq!(
            production.admit(),
            LifecycleLogAdmission::Suppressed,
            "the production budget must not admit past its bound"
        );
    }
}

// ---------------------------------------------------------------------------
// Accessibility projection wiring (bitty#1768)
// ---------------------------------------------------------------------------

/// The composition root owns the accessibility projection's lifecycle.
///
/// These tests pin the two properties the wiring must keep: a default session
/// never builds or feeds the projection (one boolean check per tick, no
/// snapshot, no ingest), and an enabled session ingests the tree the tick just
/// committed and releases it on the exit path.
#[cfg(test)]
mod a11y_bridge_1768_tests {
    use super::*;

    /// A headless app on a real `Runtime` with default policy (default off).
    fn test_app() -> TerminalApp {
        let maps = bitty_config::resolve_keymaps(&bitty_config::EffectiveConfig::default())
            .expect("default keymaps");
        TerminalApp::with_theme(
            Runtime::with_defaults().expect("runtime"),
            bitty_config::theme::DEFAULT_THEME_NAME,
            "default",
            maps,
            SpawnSpec::default(),
        )
    }

    /// The same app with the accessibility opt-in applied.
    fn enabled_app() -> TerminalApp {
        test_app().with_a11y_settings(A11ySettings::new().with_screen_reader(true))
    }

    /// Writes PTY bytes through the real runtime and drives one cold tick.
    fn write_and_tick(app: &mut TerminalApp) {
        app.runtime
            .borrow_mut()
            .handle_pty_bytes(b"hello world\r\nsecond row");
        let _ = app.drive_tick();
    }

    #[test]
    fn default_session_never_builds_the_projection() {
        let mut app = test_app();
        assert!(!app.a11y_is_active(), "the projection is default off");
        for tick in 0..3 {
            write_and_tick(&mut app);
            assert_eq!(
                app.a11y_ingest_count(),
                0,
                "tick {tick}: a disabled session must not ingest"
            );
        }
        assert_eq!(app.a11y_node_count(), 0);
        assert_eq!(app.a11y_terminal_row_count(), 0);
    }

    #[test]
    fn settings_round_trip_through_the_builder() {
        let disabled = test_app().with_a11y_settings(A11ySettings::new());
        assert!(!disabled.a11y_is_active());
        let enabled = enabled_app();
        assert!(enabled.a11y_is_active());
    }

    #[test]
    fn enabled_session_ingests_the_committed_terminal_tree() {
        let mut app = enabled_app();
        assert_eq!(
            app.a11y_ingest_count(),
            0,
            "nothing is ingested before the first tick"
        );
        write_and_tick(&mut app);
        assert!(
            app.a11y_ingest_count() >= 1,
            "the present path refreshes the projection"
        );
        // Root group plus the terminal leaf at least.
        assert!(app.a11y_node_count() >= 2, "{}", app.a11y_node_count());
        assert!(
            app.a11y_terminal_row_count() >= 1,
            "the committed grid must reach the tree: {}",
            app.a11y_terminal_row_count()
        );
        let first = app.a11y_ingest_count();
        write_and_tick(&mut app);
        assert!(
            app.a11y_ingest_count() > first,
            "a second committed frame refreshes again"
        );
    }

    #[test]
    fn exit_path_releases_the_projection() {
        let mut app = enabled_app();
        write_and_tick(&mut app);
        assert!(app.a11y_is_active());
        app.shutdown_runtime();
        assert!(!app.a11y_is_active(), "the exit path drops the adapter");
        assert_eq!(app.a11y_node_count(), 0, "no tree stays exposed");
    }
}

/// CTX-1855 review round: the host wiring for `RC-1 wall` recovery.
///
/// Two invariants live only at this layer. The config-reload branch of
/// [`TerminalApp::deliver_runtime_events`] must spend exactly one recovery
/// attempt per tick — the runtime contract for one intent is proven in
/// `bitty-runtime/tests/rc1_wall_recovery.rs`, the wiring is proven here, where
/// the pre-fix code called the unthrottled pass *and* the throttled tail on the
/// same tick and killed a wall-failed plugin after two reloads. And
/// [`TerminalApp::plugin_timer_deadline`] must fold
/// [`PluginRuntime::wall_recovery_deadline`] into the idle wake-min, or a
/// wall-failed plugin is never retried while the event loop is idle.
///
/// The fault is deterministic: `fault()` expires the fault generation's RC-1
/// wall slice through a harness seam before the delivery, so the
/// slice-boundary wall check kills the next event-handler run regardless of
/// host speed or scheduler stalls (bitty#3296). A manifest-tightened wall
/// (bitty#3294) raced the RC-1 fuel slice on a fast host (bitty#3290) and
/// the scheduler on a loaded one; the seam keeps the verdict real — the
/// handler still dies on the enforcement path, and a wall-enforcement
/// regression leaves the generation `Active` and this suite red.
#[cfg(test)]
mod wall_recovery_wiring_1855_tests {
    use super::*;
    use bitty_runtime::plugin_runtime::{
        EmptySettings, LifecycleState, PluginRuntime, PluginRuntimeConfig, SnapshotSource,
    };

    const FAULT_ID: &str = "bitty-featured.wall-window-1855";
    const CLOCK_ID: &str = "bitty-featured.wall-clock-1855";

    const FAULT_LUA: &str = r#"
bitty.events.subscribe("terminal.opened", function(_event)
  local n = 0
  while true do n = n + 1 end
end)
"#;

    /// No capability is granted: the handler must not need one.
    struct NoSnapshot;

    impl SnapshotSource for NoSnapshot {
        fn snapshot(&self, _scope: &str) -> Result<LuaValue, bitty_lua::BridgeError> {
            Err(bitty_lua::BridgeError::capability_denied(
                "terminal.semantic-read",
            ))
        }
    }

    fn write_plugin(root: &std::path::Path, id: &str, body: &str, extra: &str) {
        let plugin_dir = root.join(id);
        std::fs::create_dir_all(plugin_dir.join("lua")).expect("dirs");
        std::fs::write(
            plugin_dir.join("bitty-plugin.toml"),
            format!(
                "[plugin]\nid = \"{id}\"\nname = \"Wall wiring 1855\"\nversion = \"0.1.0\"\n\
                 description = \"CTX-1855 recovery wiring\"\n\n[compat]\nplugin-api = \"^1.0\"\n\n\
                 [capabilities]\n\n[lazy]\ncommands = []\nevents = [\"terminal.opened\"{extra}]\n"
            ),
        )
        .expect("manifest");
        std::fs::write(plugin_dir.join("lua/init.lua"), body).expect("init");
    }

    /// A headless app whose `FAULT_ID` plugin dies on a real `RC-1 wall` verdict,
    /// plus (optionally) a healthy plugin holding a timer `timer_ms` out.
    fn wall_app(
        tag: &str,
        timer_ms: Option<u64>,
    ) -> (TerminalApp, std::path::PathBuf, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("bitty-wall1855-{tag}-{counter}-root"));
        let data = std::env::temp_dir().join(format!("bitty-wall1855-{tag}-{counter}-data"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
        write_plugin(&root, FAULT_ID, FAULT_LUA, ", \"config.reloaded\"");
        if let Some(timer_ms) = timer_ms {
            write_plugin(
                &root,
                CLOCK_ID,
                &format!("bitty.timers.create({timer_ms}, function() return true end)\n"),
                "",
            );
        }
        let mut plugin_runtime = PluginRuntime::new(PluginRuntimeConfig {
            safe_mode: false,
            data_dir: Some(data.clone()),
            store_root: None,
            bundled_roots: Vec::new(),
            third_party_roots: vec![root.clone()],
            settings: std::rc::Rc::new(EmptySettings),
            snapshot: std::rc::Rc::new(NoSnapshot),
        });
        plugin_runtime.set_store_backend(Some(std::sync::Arc::new(
            crate::storage_backends::StorageKvBackend::new(),
        )));
        plugin_runtime.discover();
        for id in [Some(FAULT_ID), timer_ms.map(|_| CLOCK_ID)] {
            let Some(id) = id else { continue };
            let pid = bitty_plugin_host::manifest::PluginId::new(id).expect("valid id");
            plugin_runtime.activate(&pid).expect("activate");
        }
        let maps = bitty_config::resolve_keymaps(&bitty_config::EffectiveConfig::default())
            .expect("defaults");
        let rt = Runtime::with_defaults().expect("must build");
        let app = TerminalApp::with_theme(
            rt,
            bitty_config::theme::DEFAULT_THEME_NAME,
            "default",
            maps,
            SpawnSpec::default(),
        )
        .with_plugin_runtime(Some(plugin_runtime));
        (app, root, data)
    }

    fn fault_id() -> bitty_plugin_host::manifest::PluginId {
        bitty_plugin_host::manifest::PluginId::new(FAULT_ID).expect("valid id")
    }

    fn runtime(app: &mut TerminalApp) -> &mut PluginRuntime {
        app.plugin_runtime.as_mut().expect("plugin runtime")
    }

    fn state(app: &TerminalApp) -> Option<LifecycleState> {
        app.plugin_runtime
            .as_ref()
            .expect("plugin runtime")
            .state(&fault_id())
            .cloned()
    }

    /// Kill the fixture generation with a real `RC-1 wall` verdict.
    ///
    /// The wall slice is expired through the harness seam first
    /// ([`PluginRuntime::expire_wall_slice`], bitty#3296): the
    /// manifest-tightened 2 ms wall from bitty#3294 raced both directions —
    /// a host fast enough to burn the 10^7-instruction fuel slice inside
    /// the wall only earns a plain refuel and the generation stays
    /// `Active` (bitty#3290), and a scheduler stall past the tightened
    /// slice fails the trivial `init.lua` activation with a wall-slice
    /// timeout instead of the handler. With the slice expired, the next
    /// delivery fires the real slice-boundary wall check on its first
    /// boundary (`charged >= 0`), before a single instruction of the spin
    /// runs: the verdict is host-speed-independent, and a genuine
    /// wall-enforcement regression leaves the generation `Active` on the
    /// fuel verdict and turns this red.
    fn fault(app: &mut TerminalApp) {
        assert!(
            runtime(app).expire_wall_slice(&fault_id()),
            "the harness seam must reach the fault plugin's live VM"
        );
        let payload = LuaValue::table([("terminal_id", LuaValue::Integer(1))]);
        assert_eq!(
            runtime(app).deliver_event("terminal.opened", &payload),
            0,
            "a handler that died counts no completed delivery"
        );
        assert!(
            matches!(state(app), Some(LifecycleState::Failed(_))),
            "the wall verdict must fail the generation: {:?}",
            state(app)
        );
    }

    /// Arm the recovery window the way a failed attempt does: the module root
    /// is gone, so the throttled pass spends one attempt and recovers nothing.
    fn arm_window(app: &mut TerminalApp, init: &std::path::Path) -> std::time::Instant {
        std::fs::remove_file(init).expect("the module root goes away");
        let t0 = std::time::Instant::now();
        assert_eq!(
            runtime(app).recover_wall_failed_plugins_throttled(t0),
            0,
            "an unresolvable module root recovers nothing"
        );
        runtime(app)
            .wall_recovery_deadline()
            .expect("the attempt must arm the recovery window")
    }

    fn stage_config_reload(app: &mut TerminalApp) {
        app.pending_config = Some(PendingConfigReload {
            path: String::from("bitty.toml"),
            kind: String::from("applied"),
        });
    }

    #[test]
    fn a_config_reload_tick_spends_one_recovery_attempt() {
        // Two config reloads over a plugin that still cannot resolve used to
        // spend the whole three-attempt budget (one unthrottled pass plus the
        // throttled tail per tick), so the plugin stayed wall-failed for good
        // once it became loadable again. One tick is one attempt, and the retry
        // that follows the second reload must still land.
        let (mut app, root, data) = wall_app("config", None);
        let init = root.join(FAULT_ID).join("lua/init.lua");
        fault(&mut app);
        std::fs::rename(&init, root.join("init.lua.parked")).expect("park the module root");
        for tick in 0..2 {
            stage_config_reload(&mut app);
            app.deliver_runtime_events();
            assert!(
                matches!(state(&app), Some(LifecycleState::Failed(_))),
                "reload tick {tick}: the unresolvable plugin stays failed"
            );
            assert!(
                app.plugin_runtime
                    .as_ref()
                    .expect("plugin runtime")
                    .wall_recovery_deadline()
                    .is_some(),
                "reload tick {tick}: the single attempt must arm the backoff window"
            );
        }

        std::fs::rename(root.join("init.lua.parked"), &init).expect("restore the module root");
        stage_config_reload(&mut app);
        app.deliver_runtime_events();
        assert_eq!(
            state(&app),
            Some(LifecycleState::Active),
            "two config reloads must leave the budget to recover on the third"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn plugin_timer_deadline_arms_the_idle_wake_for_a_pending_recovery() {
        // No timers are armed, so the only reason to wake is the recovery
        // deadline. Without the fold the app sleeps on a plain `Wait`, no cold
        // tick runs, and the throttled pass never retries.
        let (mut app, root, data) = wall_app("fold-none", None);
        let init = root.join(FAULT_ID).join("lua/init.lua");
        fault(&mut app);
        let recovery = arm_window(&mut app, &init);
        assert_eq!(
            app.plugin_runtime
                .as_ref()
                .expect("plugin runtime")
                .timer_deadline(),
            None,
            "the fixture arms no plugin timer"
        );
        assert_eq!(
            app.plugin_timer_deadline(),
            Some(recovery),
            "the recovery deadline must arm the idle wake on its own"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn plugin_timer_deadline_keeps_the_earlier_of_recovery_and_timer() {
        // A far timer must not mask the pending recovery deadline.
        let (mut app, root, data) = wall_app("fold-far", Some(120_000));
        let init = root.join(FAULT_ID).join("lua/init.lua");
        fault(&mut app);
        let recovery = arm_window(&mut app, &init);
        let timer = app
            .plugin_runtime
            .as_ref()
            .expect("plugin runtime")
            .timer_deadline()
            .expect("the clock plugin arms a timer");
        assert!(
            timer > recovery,
            "the fixture timer must be the later wake: {timer:?} vs {recovery:?}"
        );
        assert_eq!(
            app.plugin_timer_deadline(),
            Some(recovery),
            "the recovery deadline wins the wake-min against a far timer"
        );

        // And a near timer wins it against the recovery deadline.
        let (mut app, root2, data2) = wall_app("fold-near", Some(800));
        let init = root2.join(FAULT_ID).join("lua/init.lua");
        fault(&mut app);
        let recovery = arm_window(&mut app, &init);
        let timer = app
            .plugin_runtime
            .as_ref()
            .expect("plugin runtime")
            .timer_deadline()
            .expect("the clock plugin arms a timer");
        assert!(
            timer < recovery,
            "the fixture timer must be the earlier wake: {timer:?} vs {recovery:?}"
        );
        assert_eq!(
            app.plugin_timer_deadline(),
            Some(timer),
            "an armed timer wins the wake-min against the recovery deadline"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&root2);
        let _ = std::fs::remove_dir_all(&data2);
    }
}

/// CTX-1935 (bitty#2191 slice): the process `--safe` latch paints the flat
/// scene posture end-to-end through the shipped present path.
///
/// A styled scene mounted on the focused leaf composes into the presented
/// frame; latched, every geometry primitive flattens so the frame is
/// pixel-identical to the unwrapped child's, while the default process
/// keeps the declared ring and inset. The composition is the shipped
/// `main.rs` builder order (host install, then `with_safe_mode`), and the
/// reverse order is pinned too: the install edge stamps the latch the
/// builder already latched.
#[cfg(test)]
mod safe_latch_scene_paint_tests {
    use super::*;
    use bitty_rich::scene::{
        BlockAnchor, BlockId, ContentToken, RichBlock, Scene, SceneNode, SceneNodeStyle,
        ScrollBehavior, StyledSpan,
    };
    use bitty_runtime::registry::{PanelRegistryConfig, PanelRuntime, PanelType};
    use bitty_runtime::{Runtime, RuntimeConfig};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// One block with the wrapped text; `styled` wraps it in a Styled node
    /// declaring 2 cells of padding, a 6 px radius, and a 1 px accent border.
    fn latch_scene(styled: bool) -> Scene {
        let plain = SceneNode::Text(StyledSpan {
            text: "ready".to_string(),
            bold: false,
            italic: false,
        });
        let content = if styled {
            SceneNode::Styled {
                style: SceneNodeStyle::new(2, 6, 1, ContentToken::Accent),
                child: Box::new(plain),
            }
        } else {
            plain
        };
        let mut scene = Scene::new();
        let block = RichBlock::new(
            BlockId(1),
            BlockAnchor::Zone(1),
            content,
            ScrollBehavior::Inline,
            1,
            1,
            1,
        )
        .expect("fixture fits SCN-1..5 and style caps");
        scene.insert(block).expect("fixture fits scene caps");
        scene
    }

    /// The shared panel host carrying one Rich panel mounted on the focused
    /// leaf with the given scene attached.
    fn host_with_scene(rt: &Runtime, scene: Scene) -> Rc<RefCell<PanelRuntime>> {
        let view = rt.focused_view().expect("a focused leaf exists");
        let mut host = PanelRuntime::new(PanelRegistryConfig::default()).expect("host builds");
        let handle = host
            .create_panel(PanelType::Rich, Some(WorkspaceId::new(1)))
            .expect("rich panel allocates");
        host.mount_panel(handle.id, handle.generation, view)
            .expect("panel mounts on the focused leaf");
        host.attach_panel_scene(handle, scene)
            .expect("scene attaches");
        Rc::new(RefCell::new(host))
    }

    /// An app composed in the shipped `main.rs` builder order: the scene
    /// host install first, then the `--safe` latch.
    fn scene_app(safe: bool, scene: Scene) -> (TerminalApp, Rc<RefCell<PanelRuntime>>) {
        let rt = Runtime::with_deterministic_rasterizer(RuntimeConfig::default())
            .expect("deterministic runtime builds");
        let shared = host_with_scene(&rt, scene);
        let maps = bitty_config::resolve_keymaps(&bitty_config::EffectiveConfig::default())
            .expect("default keymaps resolve");
        let app = TerminalApp::with_theme(
            rt,
            bitty_config::theme::DEFAULT_THEME_NAME,
            "default",
            maps,
            SpawnSpec::default(),
        )
        .with_panel_scene_host(Some(Rc::clone(&shared)))
        .with_safe_mode(safe);
        (app, shared)
    }

    /// Presents one frame and returns the scene report.
    fn present_frame(app: &mut TerminalApp) -> bitty_runtime::runtime::SceneFrameReport {
        app.drive_tick().expect("the frame presents");
        app.runtime.borrow().scene_frame().clone()
    }

    #[test]
    fn safe_latch_paints_the_flat_posture_on_the_present_path() {
        let _control_queue_guard = crate::ctl::test_control_queue_lock();

        // Latched: the styled scene presents flat — one text op, the text at
        // the unwrapped child's origin, no ring op, and pixels identical to
        // the unwrapped child's frame.
        let (mut safe_app, safe_host) = scene_app(true, latch_scene(true));
        assert!(
            safe_host.borrow().safe_scene_paint(),
            "with_safe_mode latches the installed host (the shipped order)"
        );
        let report = present_frame(&mut safe_app);
        assert_eq!(report.views, 1, "the panel leaf paints its scene");
        assert_eq!(report.refusals, 0, "the styled scene must not refuse");
        assert_eq!(report.ops, 1, "a flat styled scene paints only its text");
        assert_eq!(
            report.a11y[0].lines,
            vec![(0, "ready".to_string())],
            "the safe posture paints the text at the unwrapped origin"
        );

        let (mut plain_app, _) = scene_app(false, latch_scene(false));
        let plain_report = present_frame(&mut plain_app);
        assert_eq!(plain_report.ops, 1);
        assert_eq!(plain_report.a11y[0].lines, vec![(0, "ready".to_string())]);
        assert_eq!(
            safe_app.runtime.borrow().headless_rgba(),
            plain_app.runtime.borrow().headless_rgba(),
            "a latched styled scene presents exactly the unwrapped child's pixels"
        );

        // Unlatched: the same styled declaration keeps its ring and inset,
        // so the latch — not the declaration — is what flattened the frame.
        let (mut styled_app, styled_host) = scene_app(false, latch_scene(true));
        assert!(!styled_host.borrow().safe_scene_paint());
        let styled_report = present_frame(&mut styled_app);
        assert_eq!(styled_report.views, 1);
        assert_eq!(styled_report.refusals, 0);
        assert_eq!(
            styled_report.ops, 2,
            "the declared posture paints the ring and the text"
        );
        assert_eq!(
            styled_report.a11y[0].lines,
            vec![(2, "ready".to_string())],
            "the declared padding insets the text two cells"
        );
        assert_ne!(
            styled_app.runtime.borrow().headless_rgba(),
            safe_app.runtime.borrow().headless_rgba(),
            "the default process must keep today's declared pixels"
        );
    }

    #[test]
    fn safe_latch_stamp_survives_the_reverse_builder_order() {
        // `with_safe_mode` before the host install: the install edge stamps
        // the already-latched value onto the incoming host.
        let _control_queue_guard = crate::ctl::test_control_queue_lock();
        let rt = Runtime::with_deterministic_rasterizer(RuntimeConfig::default())
            .expect("deterministic runtime builds");
        let shared = host_with_scene(&rt, latch_scene(true));
        let maps = bitty_config::resolve_keymaps(&bitty_config::EffectiveConfig::default())
            .expect("default keymaps resolve");
        let mut app = TerminalApp::with_theme(
            rt,
            bitty_config::theme::DEFAULT_THEME_NAME,
            "default",
            maps,
            SpawnSpec::default(),
        )
        .with_safe_mode(true)
        .with_panel_scene_host(Some(Rc::clone(&shared)));
        assert!(shared.borrow().safe_scene_paint());
        let report = present_frame(&mut app);
        assert_eq!(report.views, 1);
        assert_eq!(report.ops, 1, "the reverse order still paints flat");
        assert_eq!(report.a11y[0].lines, vec![(0, "ready".to_string())]);
    }
}
